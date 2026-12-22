//! The per-connection session state machine.
//!
//! ```text
//! AwaitHello ──Hello/HelloAck──▶ AwaitAuth ──AuthOk──▶ Active
//! ```
//!
//! Before authentication only Hello, Register, auth requests, and Ping are
//! honored. Once active, the session joins presence, receives the Welcome
//! push, and pumps bus events out as pushes while serving requests.
//! Requests may be pipelined; pushes are routed by type, never by request
//! id. Wave 2 handlers (personas, directory, blobs, admin) live in
//! [`crate::handlers2`].

use std::sync::Arc;
use std::time::Instant;

use rabbithole_net::Connection;
use rabbithole_proto::{chat as pchat, presence as ppres, radio as pradio, session as psess};
use rabbithole_proto::{directory as pdir, persona as ppers};
use rabbithole_proto::{ErrorCode, Frame, FrameKind, ProtocolVersion, PROTOCOL_VERSION};
use rabbithole_proto::{Hello, HelloAck};
use rabbithole_server_core::ratelimit::{class as rl, Scope};
use rabbithole_server_core::{
    AuthError, AuthedUser, Caps, PresenceEntry, Role, ServerEvent, Subject,
};

use crate::Shared;
use rabbithole_store_server::repo::AccountsRepo;

/// Mutable per-session state shared by all request handlers.
pub struct SessionCtx {
    /// A bounded, ephemeral watch; never restored from a session token.
    pub radio_requests_watch: Option<String>,
    pub session_id: u64,
    pub account_id: i64,
    pub login: String,
    pub role: Role,
    pub class_id: Option<i64>,
    pub grant_mask: u64,
    pub revoke_mask: u64,
    pub persona_id: i64,
    pub screen_name: String,
    pub agreed: bool,
    /// The blake3 of the agreement this session was shown, when it was
    /// shown one.
    pub shown: Option<[u8; 32]>,
    pub is_guest: bool,
    /// The client's portable identity public key, present only when it PROVED
    /// possession via a valid `KeyProof` over the challenge nonce. A mere claim
    /// (no/invalid proof) leaves this `None`, so presence never surfaces an
    /// unverified key.
    pub pubkey: Option<[u8; 32]>,
}

impl SessionCtx {
    /// Build the subject with the **current** class mask — the live-
    /// inheritance mechanism: a `ClassSet` applies on the next check.
    pub fn subject(&self, shared: &Shared) -> Subject {
        Subject {
            account_id: self.account_id,
            role: self.role,
            class_id: self.class_id,
            class_mask: shared.classes.mask(self.class_id),
            grant_mask: self.grant_mask,
            revoke_mask: self.revoke_mask,
        }
    }

    pub fn allows(&self, shared: &Shared, resource: &str, needed: Caps) -> bool {
        // Before the agreement is accepted, this burrow can be looked at
        // but not joined in with: everything a capability gates beyond
        // looking is refused, as the legacy surface has always done. One
        // place, so a new kind of doing is gated by being new, not by
        // somebody remembering to check.
        if !self.agreed && !only_looking(needed) {
            return false;
        }
        shared.perms.allows(&self.subject(shared), resource, needed)
    }
}

/// A watched queue is always projected for this login and re-filtered against
/// the current moderation state. It never enters the durable push log.
fn radio_requests_push(shared: &Shared, ctx: &mut SessionCtx) -> Option<Frame> {
    let station = ctx.radio_requests_watch.clone()?;
    // In particular, recover a sign-off lost when the broadcast ring lagged.
    // A disabled DJ mount can remain in the registry after it went silent.
    if shared.radio.now_playing(&station).is_none() {
        ctx.radio_requests_watch = None;
        return Frame::push(&pradio::RadioOff::new(station)).ok();
    }
    let view = shared
        .radio
        .requests(&station, &ctx.login, |t| crate::radio::is_held(shared, t))
        .unwrap_or_else(|| pradio::RadioRequests::new(station, false, false, Vec::new()));
    Frame::push(&view).ok()
}

/// Whether what is asked for is only looking: seeing a thing is there,
/// reading what is public, listing files. Anything else — saying,
/// posting, sending, uploading, downloading, sharing — is joining in.
fn only_looking(needed: Caps) -> bool {
    let looking = Caps::SEE | Caps::WHO | Caps::CHAT_READ | Caps::BOARD_READ | Caps::FILE_LIST;
    needed.0 & !looking.0 == 0
}

/// Fill `buf` from the OS CSPRNG.
pub(crate) fn fill_random(buf: &mut [u8]) {
    use rand::rand_core::{Rng, UnwrapErr};
    UnwrapErr(rand::rngs::SysRng).fill_bytes(buf);
}

/// The channel binder for key-auth on a connection: this server's TLS cert
/// fingerprint over QUIC (so a relayed proof signed for a *different* burrow's
/// cert fails verification), or the zero binder over WebSocket (which can't
/// channel-bind — possession-proven only). See `hello::key_auth_message`.
fn channel_binder(shared: &Shared, transport: rabbithole_net::TransportKind) -> [u8; 32] {
    match transport {
        rabbithole_net::TransportKind::Quic => {
            rabbithole_net::tls::CertFingerprint::from_hex(&shared.fingerprint_hex)
                .map(|fp| fp.0)
                .unwrap_or(rabbithole_proto::hello::NO_CHANNEL_BINDING)
        }
        _ => rabbithole_proto::hello::NO_CHANNEL_BINDING,
    }
}

pub async fn run_session(
    mut conn: Box<dyn Connection>,
    session_id: u64,
    shared: Arc<Shared>,
) -> anyhow::Result<()> {
    let peer = conn.peer().clone();
    let peer_ip = peer.remote_addr.ip();
    tracing::info!(session_id, remote = %peer.remote_addr, transport = %peer.transport, "connection");

    // ---- AwaitHello / AwaitAuth ----------------------------------------
    let mut negotiated: Option<ProtocolVersion> = None;
    let mut theme_updates = false;
    let mut room_updates = false;
    // The client's *claimed* portable identity key from the handshake, the
    // random challenge nonce we issued for it, and the key once it has PROVED
    // possession (a valid KeyProof signature over the nonce). Only the *verified*
    // key is ever surfaced in presence — an unproved/spoofed key stays invisible.
    let mut client_pubkey: Option<[u8; 32]> = None;
    let mut challenge_nonce: Option<[u8; 32]> = None;
    let mut verified_pubkey: Option<[u8; 32]> = None;
    let authed: AuthedUser;
    let mut replay_cursor: u64 = 0;
    let mut resumed = false;

    loop {
        let Some(frame) = conn.recv().await? else {
            return Ok(()); // peer went away before authenticating
        };
        if frame.kind != FrameKind::Request {
            continue;
        }

        if let Some(hello) = frame.decode::<Hello>() {
            let Ok(hello) = hello else {
                conn.send(Frame::error_reply(&frame, ErrorCode::BadRequest))
                    .await?;
                continue;
            };
            match ProtocolVersion::negotiate(PROTOCOL_VERSION, hello.version) {
                Some(v) => {
                    negotiated = Some(v);
                    theme_updates = hello
                        .capabilities
                        .contains(rabbithole_proto::hello::caps::SERVER_THEME_UPDATES);
                    room_updates = hello
                        .capabilities
                        .contains(rabbithole_proto::hello::caps::ROOM_UPDATES);
                    client_pubkey = hello.client_pubkey;
                    // If the client offered an identity key, challenge it to prove
                    // possession: a random nonce it must sign (see the KeyProof
                    // branch below). Reset any prior verification on re-hello.
                    verified_pubkey = None;
                    challenge_nonce = client_pubkey.map(|_| {
                        let mut n = [0u8; 32];
                        fill_random(&mut n);
                        n
                    });
                    let cfg = shared.config.read();
                    let ack = HelloAck::new(
                        v,
                        rabbithole_proto::CapabilitySet(vec![
                            rabbithole_proto::Capability::new(
                                rabbithole_proto::hello::caps::SESSION_RESUME,
                            ),
                            rabbithole_proto::Capability::new(rabbithole_proto::hello::caps::GUEST),
                            rabbithole_proto::Capability::new(
                                rabbithole_proto::hello::caps::KEY_AUTH,
                            ),
                            rabbithole_proto::Capability::new(
                                rabbithole_proto::hello::caps::SERVER_THEME_UPDATES,
                            ),
                            rabbithole_proto::Capability::new(
                                rabbithole_proto::hello::caps::ROOM_UPDATES,
                            ),
                        ]),
                        cfg.name,
                        env!("CARGO_PKG_VERSION"),
                        shared.server_key,
                    )
                    .with_challenge(challenge_nonce);
                    conn.send(Frame::reply_to(&frame, &ack)?).await?;
                }
                None => {
                    conn.send(Frame::error_reply(&frame, ErrorCode::VersionMismatch))
                        .await?;
                }
            }
            continue;
        }

        if negotiated.is_none() {
            // Auth before hello is a protocol violation.
            conn.send(Frame::error_reply(&frame, ErrorCode::BadRequest))
                .await?;
            continue;
        }

        if frame.decode::<psess::Ping>().is_some() {
            conn.send(Frame::reply_to(&frame, &psess::Pong)?).await?;
            continue;
        }

        // Proof of possession of the claimed identity key: verify the signature
        // over the challenge nonce. Only on success is the key marked verified
        // (and later surfaced in presence). A bad/absent proof is not fatal — the
        // session proceeds handle-only — so we always ack.
        if let Some(Ok(proof)) = frame.decode::<rabbithole_proto::hello::KeyProof>() {
            if let (Some(pk), Some(nonce)) = (client_pubkey, challenge_nonce) {
                if let Ok(sig) = <[u8; 64]>::try_from(proof.signature.as_slice()) {
                    // Verify over the channel-bound message: for QUIC the binder is
                    // this server's cert fingerprint (a relayed proof signed for a
                    // different burrow's cert fails); for WS there is no cert to
                    // bind, so a zero binder (possession-proven, not relay-proof —
                    // see hello::key_auth_message).
                    let binder = channel_binder(&shared, peer.transport);
                    let msg = rabbithole_proto::hello::key_auth_message(&binder, &nonce);
                    if rabbithole_identity::PublicKey(pk)
                        .verify(&msg, &rabbithole_identity::Signature(sig))
                    {
                        verified_pubkey = Some(pk);
                    }
                }
            }
            conn.send(Frame::ack(&frame)).await?;
            continue;
        }

        // A burrow fetching files another burrow granted it: no account, only
        // the key it proved above, bound to this burrow's certificate (so QUIC
        // only). From here the connection serves that grant's files and
        // nothing else.
        if let Some(Ok(req)) = frame.decode::<rabbithole_proto::hello::PullSessionOpen>() {
            let bound = peer.transport == rabbithole_net::TransportKind::Quic
                && channel_binder(&shared, peer.transport)
                    != rabbithole_proto::hello::NO_CHANNEL_BINDING;
            match crate::s2s::open_pull_session(&shared, verified_pubkey, bound, &req.grant).await {
                Ok(session) => {
                    conn.send(Frame::ack(&frame)).await?;
                    tracing::info!(session_id, remote = %peer.remote_addr, "pull session");
                    return crate::s2s::run_pull_session(conn, shared, session).await;
                }
                Err(code) => {
                    conn.send(Frame::error_reply(&frame, code)).await?;
                    if !shared.rate_allow(Scope::Ip(peer_ip), rl::AUTH) {
                        conn.close().await;
                        return Ok(());
                    }
                    continue;
                }
            }
        }

        let attempt: Option<Result<AuthedUser, AuthError>> =
            if let Some(Ok(req)) = frame.decode::<psess::AuthPassword>() {
                Some(
                    shared
                        .auth
                        .login_password(&req.login, &req.password, req.totp.as_deref())
                        .await,
                )
            } else if let Some(Ok(req)) = frame.decode::<psess::AuthGuest>() {
                let guests = shared.config.read().guest_enabled;
                Some(
                    shared
                        .auth
                        .login_guest(guests, req.desired_name.as_deref())
                        .await,
                )
            } else if let Some(Ok(req)) = frame.decode::<psess::AuthResume>() {
                replay_cursor = req.replay_cursor;
                resumed = true;
                Some(shared.auth.login_resume(&req.token).await)
            } else if let Some(Ok(req)) = frame.decode::<ppers::Register>() {
                let mode = shared.registration_mode();
                Some(
                    shared
                        .auth
                        .register(mode, &req.login, &req.password, req.invite_code.as_deref())
                        .await,
                )
            } else {
                None
            };

        match attempt {
            Some(Ok(user)) => {
                let ok = psess::AuthOk::new(
                    user.token.as_ref().map(|t| t.encode()).unwrap_or_default(),
                    user.account.id,
                    user.persona.screen_name.clone(),
                    user.account.role,
                    shared.perms.effective(&user.subject, ""),
                    resumed,
                );
                conn.send(Frame::reply_to(&frame, &ok)?).await?;
                authed = user;
                break;
            }
            Some(Err(e)) => {
                let code = match &e {
                    AuthError::GuestsDisabled | AuthError::Disabled => ErrorCode::Forbidden,
                    AuthError::SessionExpired => ErrorCode::SessionExpired,
                    AuthError::TotpRequired => ErrorCode::TotpRequired,
                    AuthError::RegistrationClosed | AuthError::BadInvite => ErrorCode::Forbidden,
                    AuthError::LoginTaken => ErrorCode::AlreadyExists,
                    _ => ErrorCode::Unauthenticated,
                };
                tracing::debug!(session_id, "auth failed: {e}");
                conn.send(Frame::error_reply(&frame, code)).await?;
                resumed = false;
                // Failed attempts drain the per-IP auth budget; once it is
                // empty the connection is closed (fresh connections then get
                // one refused attempt each until the bucket refills).
                if !shared.rate_allow(Scope::Ip(peer_ip), rl::AUTH) {
                    tracing::debug!(session_id, "auth rate limited; closing");
                    conn.close().await;
                    return Ok(());
                }
            }
            None => {
                conn.send(Frame::error_reply(&frame, ErrorCode::Unauthenticated))
                    .await?;
            }
        }
    }

    // ---- Active ---------------------------------------------------------
    let cfg = shared.config.read();
    let agreement = (!cfg.agreement.is_empty()).then(|| cfg.agreement.clone());
    // Accepting is remembered: somebody who has already agreed to this
    // wording is not asked again, at this reconnect or any other. Change
    // the wording and everyone is asked once more, which is what an
    // agreement is for. A guest has no account to remember it against.
    let wording = agreement
        .as_ref()
        .map(|text| *blake3::hash(text.as_bytes()).as_bytes());
    let agreement = match (&wording, authed.token.is_some()) {
        (Some(hash), true) => {
            let accepted = AccountsRepo(&shared.pool)
                .agreed_hash(authed.account.id)
                .await
                .ok()
                .flatten();
            if accepted.as_ref() == Some(hash) {
                None
            } else {
                agreement
            }
        }
        _ => agreement,
    };
    let mut ctx = SessionCtx {
        radio_requests_watch: None,
        session_id,
        account_id: authed.account.id,
        login: authed.account.login.clone(),
        role: Role::from_ordinal(authed.account.role),
        class_id: authed.account.class_id,
        grant_mask: authed.account.grant_mask,
        revoke_mask: authed.account.revoke_mask,
        persona_id: authed.persona.id,
        screen_name: authed.persona.screen_name.clone(),
        agreed: agreement.is_none(),
        // The wording this session was shown, so accepting records what
        // they actually read rather than whatever the config says by then.
        shown: agreement.as_ref().and(wording),
        is_guest: authed.token.is_none(),
        // Only a key that PROVED possession is surfaced — never the raw claim.
        pubkey: verified_pubkey,
    };
    let motd = cfg.motd.clone();
    drop(cfg);

    shared.presence.join(PresenceEntry {
        session_id,
        account_id: ctx.account_id,
        screen_name: ctx.screen_name.clone(),
        role: ctx.role,
        transport: peer.transport.to_string(),
        connected_at: Instant::now(),
        state: 0,
        status: None,
        pubkey: ctx.pubkey,
    });
    shared
        .chat
        .join_lobby(session_id, ctx.account_id, &ctx.screen_name);
    // Subscribe BEFORE welcome/replay so no event falls in a gap.
    let mut bus_rx = shared.bus.subscribe();

    let mut bulk_task = None;
    let result: anyhow::Result<()> = async {
        // Replay pushes missed while disconnected (token resume) BEFORE the
        // fresh Welcome — the new Welcome gets a higher sequence and must not
        // appear in its own replay.
        if resumed && replay_cursor > 0 {
            for missed in shared.pushlog.since(ctx.account_id, replay_cursor) {
                conn.send(missed).await?;
            }
        }

        let welcome = Frame::push(&psess::Welcome::new(motd, agreement))?;
        conn.send(shared.pushlog.stamp(ctx.account_id, welcome))
            .await?;

        // Offline mail call: deliver unread DMs (capped; the rest via DmThreads).
        if !ctx.is_guest {
            use rabbithole_store_server::repo3::DmsRepo;
            let unread = DmsRepo(&shared.pool).unread_for(ctx.account_id).await?;
            for row in unread.iter().take(100) {
                let push = Frame::push(&rabbithole_proto::dm::DmReceived::new(
                    crate::handlers3::dm_row_to_message(row),
                ))?;
                conn.send(shared.pushlog.stamp(ctx.account_id, push))
                    .await?;
            }
        }

        // Bulk-transfer accept loop (QUIC only): dedicated streams carry file
        // bytes off the control channel. Each accepted stream is served
        // concurrently; the task ends when the connection closes.
        bulk_task = conn.bulk().map(|bulk| {
            let shared = shared.clone();
            let account_id = ctx.account_id;
            tokio::spawn(async move {
                while let Ok((send, recv)) = bulk.accept().await {
                    tokio::spawn(crate::handlers9::serve_bulk_stream(
                        shared.clone(),
                        account_id,
                        send,
                        recv,
                    ));
                }
            })
        });

        loop {
            tokio::select! {
                incoming = conn.recv() => {
                    let Some(frame) = incoming? else { break };
                    if frame.kind != FrameKind::Request {
                        continue;
                    }
                    handle_request(&mut conn, &frame, &shared, &mut ctx).await?;
                }
                event = bus_rx.recv() => {
                    use tokio::sync::broadcast::error::RecvError;
                    match event {
                        Ok(ServerEvent::Kick { session_id: target, reason }) if target == session_id => {
                            let notice = Frame::push(&psess::ServerNotice::new(
                                format!("disconnected by operator: {reason}"),
                                "server",
                            ))?;
                            let _ = conn.send(notice).await;
                            break;
                        }
                        Ok(ev) => {
                            // Presence visibility and persona labels change room
                            // counts/rosters without changing chat membership.
                            if let ServerEvent::PresenceChanged { session_id, .. }
                                | ServerEvent::SessionChanged { session_id, .. } = &ev {
                                if room_updates && shared.chat.audience_for_session(*session_id).allows(ctx.session_id, ctx.account_id) {
                                    conn.send(Frame::push(&pchat::RoomsChanged)?).await?;
                                }
                            }
                            if let ServerEvent::RadioRequestsChanged { station } = &ev {
                                if ctx.radio_requests_watch.as_deref() == Some(station) {
                                    if let Some(push) = radio_requests_push(&shared, &mut ctx) {
                                        conn.send(push).await?;
                                    }
                                }
                                continue; // Personalized, ephemeral; never replayed.
                            }
                            if let ServerEvent::RadioOff { station } = &ev {
                                if ctx.radio_requests_watch.as_deref() == Some(station) {
                                    ctx.radio_requests_watch = None;
                                }
                            }
                            if let ServerEvent::RadioNowPlaying { station, .. } = &ev {
                                if ctx.radio_requests_watch.as_deref() == Some(station) {
                                    if let Some(push) = radio_requests_push(&shared, &mut ctx) {
                                        conn.send(push).await?;
                                    }
                                }
                            }
                            if matches!(&ev, ServerEvent::ThemeChanged { .. }) && !theme_updates {
                                continue;
                            }
                            if matches!(&ev, ServerEvent::RoomsChanged { .. }) && !room_updates {
                                continue;
                            }
                            if let Some(push) = push_for_event(&ev, &shared, ctx.role, ctx.account_id, ctx.session_id) {
                                // Progress and theme invalidations are for
                                // whoever is watching now. A reconnect fetches
                                // its current theme, so do not fill the replay
                                // log with obsolete invalidations.
                                let passing = matches!(&ev, ServerEvent::ThemeChanged { .. } | ServerEvent::RoomsChanged { .. }) || matches!(
                                    &ev,
                                    ServerEvent::PullStatus { status, .. }
                                        if status.state == rabbithole_proto::filelib::pull_state::RUNNING
                                );
                                let push = if passing {
                                    push
                                } else {
                                    shared.pushlog.stamp(ctx.account_id, push)
                                };
                                conn.send(push).await?;
                            }
                            if matches!(ev, ServerEvent::Shutdown) {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(n)) => {
                            tracing::warn!(session_id, missed = n, "session lagged behind the bus");
                            // No room payload is replayed: every viewer reads
                            // its own current visible list and keeper view.
                            if room_updates {
                                conn.send(Frame::push(&pchat::RoomsChanged)?).await?;
                            }
                            // A bounded snapshot recovers missed queue mutations.
                            if let Some(push) = radio_requests_push(&shared, &mut ctx) {
                                conn.send(push).await?;
                            }
                        }
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    if let Some(task) = bulk_task {
        task.abort();
    }
    // Retire any transfer tickets this session left open (abandoned downloads
    // or half-finished uploads) and delete their staging files.
    for path in shared.transfers.close_session(session_id) {
        let _ = tokio::fs::remove_file(path).await;
    }
    // A disconnected peer can't serve swarm bytes: drop its advertisements.
    shared.swarm.session_closed(session_id);
    shared.chat.session_closed(session_id, ctx.account_id);
    shared.presence.leave(session_id);
    conn.close().await;
    tracing::info!(session_id, "session ended");
    result
}

async fn handle_request(
    conn: &mut Box<dyn Connection>,
    frame: &Frame,
    shared: &Arc<Shared>,
    ctx: &mut SessionCtx,
) -> anyhow::Result<()> {
    // Session family -------------------------------------------------------
    if frame.decode::<psess::Ping>().is_some() {
        conn.send(Frame::reply_to(frame, &psess::Pong)?).await?;
        return Ok(());
    }
    if frame.decode::<psess::AgreementAccept>().is_some() {
        ctx.agreed = true;
        // Remembered against the account, by the wording they were shown,
        // so the next session does not ask again — and so an operator who
        // changes the wording while the sheet is open is not taken to have
        // been agreed to. A guest has no account to remember it against,
        // and is asked each time.
        if let (false, Some(hash)) = (ctx.is_guest, ctx.shown) {
            let _ = AccountsRepo(&shared.pool)
                .set_agreed(ctx.account_id, &hash)
                .await;
        }
        conn.send(Frame::ack(frame)).await?;
        return Ok(());
    }
    if frame.decode::<Hello>().is_some()
        || frame.decode::<psess::AuthPassword>().is_some()
        || frame.decode::<psess::AuthGuest>().is_some()
        || frame.decode::<psess::AuthResume>().is_some()
        || frame.decode::<ppers::Register>().is_some()
    {
        // Re-hello / re-auth on a live session is a protocol violation.
        conn.send(Frame::error_reply(frame, ErrorCode::BadRequest))
            .await?;
        return Ok(());
    }

    // Presence family --------------------------------------------------------
    if frame.decode::<ppres::Who>().is_some() {
        if !ctx.allows(shared, "", Caps::WHO) {
            conn.send(Frame::error_reply(frame, ErrorCode::Forbidden))
                .await?;
            return Ok(());
        }
        let viewer_is_mod = ctx.role >= Role::Moderator;
        let users = shared
            .presence
            .snapshot()
            .into_iter()
            .filter(|e| !e.is_invisible() || viewer_is_mod || e.session_id == ctx.session_id)
            .map(|e| {
                let state = ppres::PresenceState::from_ordinal(e.state);
                let status = e.status.clone();
                ppres::UserSummary::new(
                    e.session_id,
                    e.screen_name,
                    e.role as u8,
                    e.transport,
                    e.connected_at.elapsed().as_secs(),
                )
                .with_state(state, status)
                .with_pubkey(e.pubkey)
            })
            .collect();
        conn.send(Frame::reply_to(frame, &ppres::WhoList::new(users))?)
            .await?;
        return Ok(());
    }

    // Chat family -----------------------------------------------------------
    if let Some(req) = frame.decode::<pchat::ChatSend>() {
        let Ok(req) = req else {
            conn.send(Frame::error_reply(frame, ErrorCode::BadRequest))
                .await?;
            return Ok(());
        };
        if !ctx.agreed {
            conn.send(Frame::error_reply(frame, ErrorCode::Forbidden))
                .await?;
            return Ok(());
        }
        // Per-account send budget: refuse the line, keep the session.
        if !shared.rate_allow(Scope::Account(ctx.account_id), rl::MSG) {
            conn.send(Frame::error_reply(frame, ErrorCode::RateLimited))
                .await?;
            return Ok(());
        }
        let resource = format!("chat/{}", req.room);
        if !ctx.allows(shared, &resource, Caps::CHAT_SEND) {
            conn.send(Frame::error_reply(frame, ErrorCode::Forbidden))
                .await?;
            return Ok(());
        }
        use rabbithole_server_core::chat::{ChatError, Sender};
        let sender = Sender {
            session_id: ctx.session_id,
            account_id: ctx.account_id,
            is_moderator: ctx.allows(shared, "chat", Caps::CHAT_MODERATE),
            screen_name: &ctx.screen_name,
        };
        match shared.chat.send(
            &req.room,
            sender,
            &req.text,
            rabbithole_server_core::ratelimit::now_ms(),
        ) {
            Ok(_) => conn.send(Frame::ack(frame)).await?,
            Err(ChatError::NoSuchRoom(_)) => {
                conn.send(Frame::error_reply(frame, ErrorCode::NotFound))
                    .await?
            }
            Err(ChatError::NotMember | ChatError::Forbidden) => {
                conn.send(Frame::error_reply(frame, ErrorCode::Forbidden))
                    .await?
            }
            Err(ChatError::TooLong { .. }) => {
                conn.send(Frame::error_reply(frame, ErrorCode::TooLarge))
                    .await?
            }
            // Room moderation refusals (Wave 13) are distinct from the
            // global RateLimited budget above; slow-mode carries its
            // retry-after inside the error code.
            Err(ChatError::Muted) => {
                conn.send(Frame::error_reply(frame, ErrorCode::Muted))
                    .await?
            }
            Err(ChatError::SlowMode { retry_after_secs }) => {
                conn.send(Frame::error_reply(
                    frame,
                    ErrorCode::SlowMode { retry_after_secs },
                ))
                .await?
            }
            Err(_) => {
                conn.send(Frame::error_reply(frame, ErrorCode::BadRequest))
                    .await?
            }
        }
        return Ok(());
    }
    if let Some(Ok(req)) = frame.decode::<pchat::ChatHistoryRequest>() {
        if !ctx.allows(shared, &format!("chat/{}", req.room), Caps::CHAT_READ) {
            conn.send(Frame::error_reply(frame, ErrorCode::Forbidden))
                .await?;
            return Ok(());
        }
        match shared
            .chat
            .history(&req.room, ctx.session_id, req.limit.min(500) as usize)
        {
            Ok(lines) => {
                let messages = lines
                    .into_iter()
                    .map(|l| pchat::ChatMessage::new(l.room, l.from, l.text, l.at_unix_ms))
                    .collect();
                conn.send(Frame::reply_to(frame, &pchat::ChatHistory::new(messages))?)
                    .await?;
            }
            Err(_) => {
                conn.send(Frame::error_reply(frame, ErrorCode::NotFound))
                    .await?
            }
        }
        return Ok(());
    }

    // Wave 2 families (personas, directory, blobs, admin) -------------------
    if crate::handlers2::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 2.2 families (presence states, buddies, DMs) ----------------------
    if crate::handlers3::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 2.2b: rooms --------------------------------------------------------
    if crate::handlers4::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 2.3: welcome screen, theme, keyword nav ----------------------------
    if crate::handlers5::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 3.1: message bases -------------------------------------------------
    if crate::handlers6::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 3.2: the Wishing Well ---------------------------------------------
    if crate::handlers7::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 4.1: file libraries ------------------------------------------------
    if crate::handlers8::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 4.2: bulk transfers ------------------------------------------------
    if crate::handlers9::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 5: the swarm coordinator ---------------------------------------------
    if crate::handlers10::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 13: the moderation suite ---------------------------------------------
    if crate::handlers11::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    // Wave 8: server theme-bundle application ------------------------------------
    if crate::handlers12::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    if crate::handlers13::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    if crate::handlers14::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    if crate::handlers15::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    if crate::handlers16::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }
    if crate::s2s::handle(conn, frame, shared, ctx).await? {
        return Ok(());
    }

    // Anything else: tolerated, answered, never fatal.
    conn.send(Frame::error_reply(frame, ErrorCode::Unsupported))
        .await?;
    Ok(())
}

/// Project a bus event into a push frame for a specific viewer
/// (None = nothing to send). Viewer-aware because Cheshire mode hides
/// arrivals/changes from sub-moderators, and DMs are targeted.
pub(crate) fn push_for_event(
    event: &ServerEvent,
    shared: &Shared,
    viewer_role: Role,
    viewer_account: i64,
    viewer_session: u64,
) -> Option<Frame> {
    let viewer_is_mod = viewer_role >= Role::Moderator;
    match event {
        ServerEvent::RoomsChanged { audience } => {
            if !audience.allows(viewer_session, viewer_account) {
                return None;
            }
            Frame::push(&pchat::RoomsChanged).ok()
        }
        ServerEvent::ThemeChanged { account } => {
            // Only live authenticated sessions receive this invalidation;
            // the offline replay recorder uses session 0. Preference changes
            // must not refresh or reveal activity to other accounts.
            if viewer_session == 0 || account.is_some_and(|id| id != viewer_account) {
                return None;
            }
            Frame::push(&rabbithole_proto::welcome::ThemeChanged).ok()
        }
        ServerEvent::Chat {
            room,
            from,
            text,
            at_unix_ms,
        } => {
            // Lobby chat is for everyone (including offline-replay); other
            // rooms deliver to members only.
            if room != rabbithole_server_core::LOBBY && !shared.chat.is_member(room, viewer_session)
            {
                return None;
            }
            Frame::push(&pchat::ChatMessage::new(
                room.clone(),
                from.clone(),
                text.clone(),
                *at_unix_ms,
            ))
            .ok()
        }
        ServerEvent::SessionOpened { session_id, .. } => {
            let entry = shared.presence.get(*session_id)?;
            if entry.is_invisible() && !viewer_is_mod {
                return None;
            }
            Frame::push(&ppres::UserJoined::new(
                ppres::UserSummary::new(
                    entry.session_id,
                    entry.screen_name,
                    entry.role as u8,
                    entry.transport,
                    0,
                )
                .with_pubkey(entry.pubkey),
            ))
            .ok()
        }
        ServerEvent::SessionClosed {
            session_id,
            screen_name,
            was_invisible,
        } => {
            if *was_invisible && !viewer_is_mod {
                return None;
            }
            Frame::push(&ppres::UserLeft::new(*session_id, screen_name.clone())).ok()
        }
        ServerEvent::SessionChanged {
            session_id,
            screen_name,
        } => Frame::push(&pdir::UserChanged::new(*session_id, screen_name.clone())).ok(),
        ServerEvent::PresenceChanged {
            session_id,
            screen_name,
            state,
            status,
            was_invisible,
        } => {
            let now_invisible = *state == 3;
            if viewer_is_mod {
                let s = ppres::PresenceState::from_ordinal(*state);
                return Frame::push(
                    &pdir::UserChanged::new(*session_id, screen_name.clone())
                        .with_state(s, status.clone()),
                )
                .ok();
            }
            match (*was_invisible, now_invisible) {
                // Vanishing: sub-moderators see them leave.
                (false, true) => {
                    Frame::push(&ppres::UserLeft::new(*session_id, screen_name.clone())).ok()
                }
                // Reappearing: they "arrive".
                (true, false) => {
                    let entry = shared.presence.get(*session_id)?;
                    Frame::push(&ppres::UserJoined::new(
                        ppres::UserSummary::new(
                            entry.session_id,
                            entry.screen_name,
                            entry.role as u8,
                            entry.transport,
                            entry.connected_at.elapsed().as_secs(),
                        )
                        .with_state(ppres::PresenceState::from_ordinal(*state), status.clone())
                        .with_pubkey(entry.pubkey),
                    ))
                    .ok()
                }
                (true, true) => None,
                (false, false) => {
                    let s = ppres::PresenceState::from_ordinal(*state);
                    Frame::push(
                        &pdir::UserChanged::new(*session_id, screen_name.clone())
                            .with_state(s, status.clone()),
                    )
                    .ok()
                }
            }
        }
        ServerEvent::Dm {
            to_account,
            message,
        } => {
            if *to_account != viewer_account {
                return None;
            }
            Frame::push(&rabbithole_proto::dm::DmReceived::new(message.clone())).ok()
        }
        ServerEvent::DmRead {
            to_account,
            by,
            up_to_id,
        } => {
            if *to_account != viewer_account {
                return None;
            }
            Frame::push(&rabbithole_proto::dm::DmReadReceipt::new(
                by.clone(),
                *up_to_id,
            ))
            .ok()
        }
        ServerEvent::RoomInvited {
            to_account,
            room,
            from,
        } => {
            if *to_account != viewer_account {
                return None;
            }
            Frame::push(&pchat::RoomInvited::new(room.clone(), from.clone())).ok()
        }
        ServerEvent::RoomKicked {
            account,
            room,
            banned,
        } => {
            if *account != viewer_account {
                return None;
            }
            Frame::push(&pchat::RoomKicked::new(room.clone(), *banned)).ok()
        }
        // Mute / slow-mode changes go to room members, lobby to everyone —
        // the same scoping as chat lines (the room string is client-cased,
        // hence the case-insensitive lobby test).
        ServerEvent::RoomMuted {
            screen_name,
            room,
            muted,
            duration_secs,
            ..
        } => {
            if !room.eq_ignore_ascii_case(rabbithole_server_core::LOBBY)
                && !shared.chat.is_member(room, viewer_session)
            {
                return None;
            }
            Frame::push(&pchat::RoomMuted::new(
                room.clone(),
                screen_name.clone(),
                *muted,
                *duration_secs,
            ))
            .ok()
        }
        ServerEvent::RoomSlowModeChanged { room, seconds, by } => {
            if !room.eq_ignore_ascii_case(rabbithole_server_core::LOBBY)
                && !shared.chat.is_member(room, viewer_session)
            {
                return None;
            }
            Frame::push(&pchat::RoomSlowModeChanged::new(
                room.clone(),
                *seconds,
                by.clone(),
            ))
            .ok()
        }
        ServerEvent::BoardPost { .. } => crate::handlers6::board_push(event),
        ServerEvent::FileAdded { .. } => crate::handlers8::file_push(event),
        ServerEvent::PullStatus { to_account, status } => {
            if *to_account != viewer_account {
                return None;
            }
            // Progress is for whoever is watching now; an offline replay only
            // carries how the pull ended.
            if viewer_session == 0 && status.state == rabbithole_proto::filelib::pull_state::RUNNING
            {
                return None;
            }
            Frame::push(status).ok()
        }
        ServerEvent::WishUpdated { to_account, wish } => {
            if *to_account != viewer_account {
                return None;
            }
            Frame::push(&rabbithole_proto::wish::WishUpdated::new(wish.clone())).ok()
        }
        ServerEvent::Notice { text, from } => {
            Frame::push(&psess::ServerNotice::new(text.clone(), from.clone())).ok()
        }
        // Moderator-only notices (new report filed, …).
        ServerEvent::ModNotice { text } => {
            if !viewer_is_mod {
                return None;
            }
            Frame::push(&psess::ServerNotice::new(text.clone(), "moderation")).ok()
        }
        // Radio now-playing / sign-off ride the typed RADIO family
        // (`RadioNowPlaying` / `RadioOff`). Ephemeral status is pointless after
        // the fact, so the offline-replay recorder (viewer_session 0 — real
        // sessions start at 1) skips both.
        ServerEvent::RadioNowPlaying {
            station,
            title,
            artist,
            dj,
            listeners,
        } => {
            if viewer_session == 0 {
                return None;
            }
            let live = shared
                .presence
                .radio_status(station)
                .map(|s| s.live)
                .unwrap_or(false);
            Frame::push(&pradio::RadioNowPlaying::new(
                station.clone(),
                title.clone(),
                artist.clone(),
                dj.clone(),
                *listeners as u32,
                live,
            ))
            .ok()
        }
        ServerEvent::RadioOff { station } => {
            if viewer_session == 0 {
                return None;
            }
            Frame::push(&pradio::RadioOff::new(station.clone())).ok()
        }
        _ => None,
    }
}
