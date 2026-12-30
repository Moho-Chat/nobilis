//! The realtime socket Kick's chat rides on.
//!
//! Kick does not run a chat server of its own so much as a channel on a
//! commercial pub/sub service, which means connecting is subscribing: this
//! module owns the websocket, the subscription list, and the frame envelope
//! everything else arrives inside. The service's own protocol is in
//! `realtime`; what is said on it is the same events as ever.

use super::*;

/// Asked of the connection from elsewhere in the daemon, over a channel,
/// because the socket is owned by its own task and these arrive from RPC.
#[derive(Debug)]
pub enum Command {
    /// Add and watch a new channel by handle (from the Join panel).
    Join(String, Option<tokio::sync::oneshot::Sender<Result<(), String>>>),
    /// Connect an existing idle/failed channel on demand, reusing cached
    /// channel IDs and emotes when already known.
    Connect(String, Option<tokio::sync::oneshot::Sender<Result<(), String>>>),
    /// Disconnect an on-demand channel's chat subscriptions and return it to
    /// idle while keeping its buffer, scrollback, and cached channel IDs.
    GoIdle(String),
    /// Try a channel Kick refused for the rate limit again, counting the
    /// attempts so this cannot become a connection that asks forever.
    Rejoin(String, u8),
    /// Permanently stop watching and forget a channel.
    Part(String),
}

pub fn spawn(state: AppState, config: KickAccountConfig) {
    let account_id = config.account_id();
    let routed = state.accounts.all_kick().iter().any(|a| a.use_tor) || config.use_tor;
    crate::net::route::router().mark(super::api::SHARED_KEY, routed);
    state.runtime.begin_connection(&state, &account_id);
    let join_handle = tokio::spawn({
        let account_id = account_id.clone();
        let state = state.clone();
        async move {
            run_with_retry(&state, &config, &account_id).await;
            state.runtime.remove_task_handle(&account_id);
        }
    });
    state.runtime.insert_task_handle(&account_id, join_handle.abort_handle());
}

/// Whether Kick said this handle names no channel at all.
fn no_such_channel(e: &anyhow::Error) -> bool {
    e.downcast_ref::<api::NoSuchChannel>().is_some()
}

/// Takes a handle Kick does not know off the saved list, and says so.
///
/// A channel that does not resolve never gets a buffer, so there was nothing
/// on screen to close it with: it stayed saved, invisible, and was asked for
/// on every connect - drawing a 429 or a 404 each time - for as long as the
/// account existed.
fn forget_missing(state: &AppState, account_id: &str, slug: &str) {
    let gone = api::normalise_slug(slug);
    if let Some(cfg) = state.accounts.get_kick(account_id) {
        let before = cfg.channels.len();
        let left: Vec<String> = cfg.channels.into_iter().filter(|c| api::normalise_slug(c) != gone).collect();
        if left.len() != before {
            let _ = state.accounts.set_kick_channels(account_id, left);
        }
    }
    // Its placeholder too, put up while it was being looked up.
    let _ = state.accounts.forget_channel_flags(account_id, &gone);
    state.runtime.remove_buffer(state, &crate::model::buffer_id(account_id, &gone));
    tracing::info!("kick[{account_id}]: a saved channel is not a Kick channel any more; taken off the list");
    state.runtime.report_progress(state, account_id, &format!("{gone} is not on Kick any more - taken off your channels"));
}

/// Saves a handle, once Kick has said it is a channel.
fn remember(state: &AppState, account_id: &str, slug: &str) {
    if let Some(mut cfg) = state.accounts.get_kick(account_id) {
        if !cfg.channels.iter().any(|c| api::normalise_slug(c) == slug) {
            cfg.channels.push(slug.to_string());
            let _ = state.accounts.set_kick_channels(account_id, cfg.channels);
        }
    }
}

/// How many times a rate-limited channel is asked for again before giving up.
pub(super) const REJOIN_ATTEMPTS: u8 = 3;

/// Asks for a refused channel again, later, and further out each time.
///
/// Each attempt is its own task with its own wait, so thirty refusals do not
/// become thirty simultaneous retries - which is the burst that caused them.
pub(super) fn retry_later(state: &AppState, account_id: &str, slug: String, attempt: u8) {
    let Some(sender) = state.runtime.kick_sender(account_id) else { return };
    tokio::spawn(async move {
        // Well outside whatever window was exhausted, and staggered by the
        // channel's own name so they do not all come back at once.
        let stagger = (slug.len() % 7) as u64;
        tokio::time::sleep(Duration::from_secs(20 * attempt as u64 + stagger)).await;
        let _ = sender.send(Command::Rejoin(slug, attempt));
    });
}

/// How many channels to look up at once on a first connect.
///
/// Measured, not guessed: eight at a time drew 429s from Kick on an account
/// watching thirty channels, and the channels that were refused went missing
/// from the list entirely. Three, with every request paced behind one shared
/// wait (see `api::paced`), connects the same thirty in a few seconds.
pub(super) const CONNECT_CONCURRENCY: usize = 3;

/// How many followed channels to open on a first connect.
///
/// A cap rather than all of them, because somebody can follow hundreds and
/// each one costs a buffer, four subscriptions and its own emote table. Fifty
/// is more channels than anyone watches at once and still opens quickly; the
/// rest are a handle away in the "+" box.
pub const MAX_FOLLOWED: usize = 50;

pub(super) const RECONNECT_INITIAL_DELAY: Duration = Duration::from_secs(3);

pub(super) const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);

pub(super) async fn run_with_retry(state: &AppState, config: &KickAccountConfig, account_id: &str) {
    let mut delay = RECONNECT_INITIAL_DELAY;
    state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
    loop {
        // Re-read the account rather than reusing the one this task was
        // spawned with. Everything about it can have changed since - and one
        // thing routinely has: the channels being watched, because watching a
        // streamer is a live command that also writes itself to disk. Running
        // from the spawn-time copy meant a reconnect resubscribed to whatever
        // was configured minutes ago, so a channel joined during the session
        // survived exactly until the first blip and then went quiet for good,
        // with the buffer still sitting there looking connected.
        let current = state.accounts.get_kick(account_id);
        let config = current.as_ref().unwrap_or(config);
        let result = std::panic::AssertUnwindSafe(run(state, config, account_id)).catch_unwind().await;
        let detail = match result {
            Ok(Ok(())) => "connection ended".to_string(),
            Ok(Err(e)) => {
                tracing::warn!("kick[{account_id}]: {e:#}");
                format!("{e:#}")
            }
            Err(_) => {
                tracing::error!("kick[{account_id}]: connection task panicked");
                "internal error (see nobilis logs)".to_string()
            }
        };
        state.runtime.clear_kick_sender(account_id);
        state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
        let wait = state.runtime.next_retry_delay(account_id, &mut delay, RECONNECT_INITIAL_DELAY, RECONNECT_MAX_DELAY);
        state.runtime.report_retry(state, account_id, &detail, wait);
        tokio::time::sleep(wait).await;
    }
}

pub(super) async fn run(state: &AppState, config: &KickAccountConfig, account_id: &str) -> Result<()> {
    // The route first, then the client that uses it. Built the other way
    // round - the chat socket below being what used to start Tor - a routed
    // account's client was made before there was anywhere to send it, got
    // the address that goes nowhere, and kept it for the whole session:
    // every channel looked up through Kick's API failed at once until
    // something forced a reconnect.
    let router = crate::net::route::router();
    if router.routed(super::api::SHARED_KEY) {
        router
            .ready(|msg| state.runtime.report_progress(state, account_id, msg))
            .await
            .context("starting Tor or reaching the proxy")?;
    }
    let http = api::client()?;

    // Signed in or not is settled first, because everything downstream reads
    // differently depending: with no token this is a viewer, and the UI should
    // say so rather than failing at the moment somebody tries to talk.
    if let Some(token) = config.token.as_deref().filter(|t| !t.is_empty()) {
        match api::identity(&http, token).await {
            Ok(who) => {
                if let Some(name) = who.username {
                    state.runtime.set_own_identity(account_id, &name);
                }
            }
            // Not fatal. A rejected token still leaves a working reader, and
            // saying so beats a reconnect loop that never explains itself.
            Err(e) => state.runtime.report_progress(state, account_id, &format!("signed out: {e:#}")),
        }
    }

    // What this account already follows on Kick, the first time it connects.
    //
    // Once, and never again - the flag is persisted. A follow list re-read on
    // every connect would put back every channel the person had closed, which
    // is the one thing closing a channel is supposed to mean; after this, the
    // list is theirs.
    let mut channels = config.channels.clone();
    if let Some(token) = config.token.as_deref().filter(|t| !t.is_empty()) {
        if !config.followed_synced {
            match api::followed(&http, token).await {
                Ok(followed) => {
                    let before = channels.len();
                    for slug in followed.into_iter().take(MAX_FOLLOWED) {
                        if !channels.contains(&slug) {
                            channels.push(slug);
                        }
                    }
                    let added = channels.len() - before;
                    if added > 0 {
                        let _ = state.accounts.set_kick_channels(account_id, channels.clone());
                        state.runtime.report_progress(state, account_id, &format!("added {added} channels you follow on Kick"));
                    }
                    let _ = state.accounts.mark_kick_follows_synced(account_id);
                }
                // Not fatal, and not retried on the next connect either -
                // marking it done anyway would be worse, since a person who
                // has since closed those channels would get them all back.
                // Reported, so a failure is visible rather than silent.
                Err(e) => state.runtime.report_progress(state, account_id, &format!("could not read your Kick follows: {e:#}")),
            }
        }
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
    state.runtime.set_kick_sender(account_id, tx);

    // A second connection, for a different purpose: this one says who is
    // watching, which the chat socket above deliberately does not. Only
    // started for a signed-in account, because an anonymous reader has no
    // watch time to earn - see backend/kick/watch.rs.
    if let Some(token) = config.token.clone().filter(|t| !t.is_empty()) {
        let state = state.clone();
        let account_id = account_id.to_string();
        tokio::spawn(async move {
            let Ok(http) = api::client() else { return };
            match api::own_user_id(&http, &token).await {
                Ok(user_id) => watch::run(state, account_id, user_id.to_string(), token).await,
                Err(e) => tracing::debug!("kick[{account_id}]: cannot watch, no user id: {e:#}"),
            }
        });
    }

    // A guest of the realtime service: public chat needs nothing more, and
    // what the account signed in as is for sending, which goes by HTTP.
    let realtime_client = realtime::client_id();
    let (mut socket, token_ttl) = open_realtime(&http, &realtime_client).await?;

    // Two maps because Kick uses two numbers. A chat message names the
    // chatroom; the events on `channel.<id>` name the channel, which is a
    // different number for every streamer except the oldest few - where the
    // two happen to be equal, which is exactly the kind of coincidence that
    // makes one map look like it works.
    let mut watched = Watched::default();

    // Every saved channel gets its buffer immediately (with its stored history
    // and live dot), and starts idle unless autojoin is on, a window is already
    // showing it, or it was within its one-hour grace period across a reconnect.
    for slug in &channels {
        let name = api::normalise_slug(slug);
        if !name.is_empty() {
            state.runtime.ensure_buffer(state, account_id, &name, "channel");
            state.runtime.demand_register(state, account_id, &name);
        }
    }
    let want_connected: std::collections::HashSet<String> =
        state.runtime.demand_should_be_connected(account_id).into_iter().collect();

    // Initial live-status baseline for ALL channels (idle or connected) so
    // live dots appear immediately and already-live channels do not notify.
    let live_token = config.token.clone().filter(|t| !t.is_empty());
    {
        let (state, http, account_id, token) = (state.clone(), http.clone(), account_id.to_string(), live_token.clone());
        let saved: Vec<String> = channels.iter().map(|s| api::normalise_slug(s)).filter(|s| !s.is_empty()).collect();
        tokio::spawn(async move {
            let covered = match token.as_deref() {
                Some(tok) => refresh_followed_live(&state, &http, &account_id, tok).await,
                None => std::collections::HashSet::new(),
            };
            let uncovered: Vec<String> = saved.into_iter().filter(|s| !covered.contains(s)).collect();
            if !uncovered.is_empty() {
                refresh_uncovered_live(&state, &http, &account_id, &uncovered).await;
            }
        });
    }

    let mut fresh = Vec::new();
    for slug in &channels {
        let name = api::normalise_slug(slug);
        if name.is_empty() {
            continue;
        }
        let buffer_id = crate::model::buffer_id(account_id, &name);
        if !want_connected.contains(&buffer_id) {
            continue;
        }
        state.runtime.demand_mark_connecting(state, &buffer_id);
        let Some(known) = state.runtime.kick_channel(&buffer_id) else {
            fresh.push(name);
            continue;
        };
        subscribe(&mut socket, known.chatroom_id, known.channel_id).await?;
        watched.add_ids(&known.slug, known.chatroom_id, known.channel_id);
        state.runtime.demand_mark_connected(state, &buffer_id);
        spawn_connected_extras(state, &http, account_id, &buffer_id, &known);
    }

    let queue: Vec<_> = fresh
        .iter()
        .cloned()
        .map(|slug| {
            let http = &http;
            async move {
                let prepared = prepare(state, http, config, account_id, &slug).await;
                (slug, prepared)
            }
        })
        .collect();
    let mut prepares = futures::stream::iter(queue).buffer_unordered(CONNECT_CONCURRENCY);

    let mut refused = Vec::new();
    while let Some((slug, prepared)) = prepares.next().await {
        let buffer_id = crate::model::buffer_id(account_id, &api::normalise_slug(&slug));
        match prepared {
            Ok(channel) => {
                subscribe(&mut socket, channel.chatroom_id, channel.id).await?;
                watched.add(&channel);
                remember(state, account_id, &channel.slug);
                state.runtime.demand_mark_connected(state, &buffer_id);
                spawn_channel_cards_and_pin(state, &buffer_id);
            }
            // One bad handle in a saved list must not stop the other twenty
            // from connecting - a channel can be renamed or banned between
            // sessions, and that is this account's problem with one buffer
            // rather than with Kick.
            Err(e) if no_such_channel(&e) => forget_missing(state, account_id, &slug),
            Err(e) => {
                let words = format!("{e:#}");
                tracing::warn!("kick[{account_id}]: a channel: {words}");
                // Being told to slow down is not the same as being told no.
                // A channel refused for the rate limit is asked for again in
                // a moment; without that it is simply missing from the list
                // until the client is restarted, which is how an account
                // watching thirty channels loses eight of them.
                if words.contains("429") {
                    refused.push(slug);
                } else {
                    state.runtime.report_progress(state, account_id, &format!("{slug}: {words}"));
                    state.runtime.demand_mark_failed(state, &buffer_id, words);
                }
            }
        }
    }
    drop(prepares);

    if !refused.is_empty() {
        state.runtime.report_progress(
            state,
            account_id,
            &format!("Kick asked us to slow down - retrying {} channels", refused.len()),
        );
        for slug in refused {
            retry_later(state, account_id, slug, 1);
        }
    }

    state.runtime.set_conn_state(state, account_id, ConnState::Connected, None);

    // The connection's token runs out, and a connection past it is closed. A
    // fresh one is handed over before then. The keepalive is answered as it
    // arrives, in `handle_frame`.
    let mut renew = tokio::time::interval(token_ttl);
    renew.tick().await;

    // Who is live, and how many people are watching. Polled for EVERY saved
    // channel regardless of chat state (bulk follow list first, then a small
    // paced round-robin batch for any unfollowed or signed-out channels).
    let mut live_poll = tokio::time::interval(LIVE_POLL);
    live_poll.tick().await;
    let mut uncovered_cursor = 0usize;

    // Async channel preparation queue so on-demand connects and autojoin-all
    // bursts never stall the websocket keepalive loop.
    struct PreparedChannel {
        slug: String,
        remember_on_ok: bool,
        result: Result<api::Channel>,
    }
    let (prep_tx, mut prep_rx) = tokio::sync::mpsc::unbounded_channel::<PreparedChannel>();
    let prep_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(CONNECT_CONCURRENCY));
    let mut pending_connects: HashMap<String, Vec<tokio::sync::oneshot::Sender<Result<(), String>>>> = HashMap::new();

    loop {
        tokio::select! {
            command = rx.recv() => match command {
                None => return Ok(()),
                Some(Command::Join(handle, reply)) | Some(Command::Connect(handle, reply)) => {
                    let remember_on_ok = matches!(
                        state.accounts.get_kick(account_id).map(|c| c.channels.iter().any(|s| api::normalise_slug(s) == api::normalise_slug(&handle))),
                        Some(false) | None
                    );
                    let slug = api::normalise_slug(&handle);
                    if slug.is_empty() {
                        if let Some(reply) = reply {
                            let _ = reply.send(Err(format!("\"{handle}\" is not a Kick handle")));
                        }
                        continue;
                    }
                    let buffer_id = crate::model::buffer_id(account_id, &slug);
                    if watched.by_chatroom.values().any(|s| s == &slug) {
                        state.runtime.demand_mark_connected(state, &buffer_id);
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                        continue;
                    }
                    if let Some(waiters) = pending_connects.get_mut(&slug) {
                        if let Some(reply) = reply {
                            waiters.push(reply);
                        }
                        continue;
                    }
                    // Fast path: IDs and emotes are already cached from an
                    // earlier connect in this daemon run, so reconnect costs
                    // zero `/channels/<slug>` or `/emotes/<slug>` HTTP calls.
                    if let Some(known) = state.runtime.kick_channel(&buffer_id) {
                        state.runtime.ensure_buffer(state, account_id, &known.slug, "channel");
                        state.runtime.demand_mark_connecting(state, &buffer_id);
                        subscribe(&mut socket, known.chatroom_id, known.channel_id).await?;
                        watched.add_ids(&known.slug, known.chatroom_id, known.channel_id);
                        if remember_on_ok {
                            remember(state, account_id, &known.slug);
                        }
                        state.runtime.demand_register(state, account_id, &known.slug);
                        state.runtime.demand_mark_connected(state, &buffer_id);
                        spawn_connected_extras(state, &http, account_id, &buffer_id, &known);
                        if let Some(reply) = reply {
                            let _ = reply.send(Ok(()));
                        }
                        continue;
                    }
                    if !remember_on_ok {
                        state.runtime.demand_mark_connecting(state, &buffer_id);
                    }
                    let mut waiters = Vec::new();
                    if let Some(reply) = reply {
                        waiters.push(reply);
                    }
                    pending_connects.insert(slug.clone(), waiters);
                    let (state, http, cfg, account_id, prep_tx, slots) = (
                        state.clone(),
                        http.clone(),
                        state.accounts.get_kick(account_id).unwrap_or_else(|| config.clone()),
                        account_id.to_string(),
                        prep_tx.clone(),
                        prep_slots.clone(),
                    );
                    tokio::spawn(async move {
                        let _permit = slots.acquire_owned().await;
                        let result = prepare(&state, &http, &cfg, &account_id, &slug).await;
                        let _ = prep_tx.send(PreparedChannel { slug, remember_on_ok, result });
                    });
                }
                Some(Command::GoIdle(slug)) => {
                    let slug = api::normalise_slug(&slug);
                    for name in watched.remove(&slug) {
                        let _ = socket.send(WsMessage::Text(realtime::unsubscribe(&name).to_string())).await;
                    }
                    // Keep `kick_channel` cached in runtime so reconnecting
                    // avoids repeating `/channels/<slug>` and `/emotes/<slug>`.
                    let buffer_id = crate::model::buffer_id(account_id, &slug);
                    state.runtime.demand_mark_idle(state, &buffer_id);
                }
                Some(Command::Rejoin(handle, attempt)) => {
                    let slug = api::normalise_slug(&handle);
                    let buffer_id = crate::model::buffer_id(account_id, &slug);
                    if watched.by_chatroom.values().any(|s| s == &slug)
                        || state.runtime.channel_state_of(&buffer_id) == Some(crate::model::ChannelState::Idle)
                    {
                        continue;
                    }
                    match prepare(state, &http, config, account_id, &slug).await {
                        Ok(channel) => {
                            subscribe(&mut socket, channel.chatroom_id, channel.id).await?;
                            watched.add(&channel);
                            remember(state, account_id, &channel.slug);
                            state.runtime.demand_mark_connected(state, &buffer_id);
                            spawn_channel_cards_and_pin(state, &buffer_id);
                        }
                        Err(e) if no_such_channel(&e) => forget_missing(state, account_id, &slug),
                        Err(e) => {
                            let words = format!("{e:#}");
                            if words.contains("429") && attempt < REJOIN_ATTEMPTS {
                                retry_later(state, account_id, slug, attempt + 1);
                            } else {
                                state.runtime.report_progress(state, account_id, &format!("{slug}: {words}"));
                                state.runtime.demand_mark_failed(
                                    state,
                                    &buffer_id,
                                    format!("Kick would not answer for {slug}"),
                                );
                            }
                        }
                    }
                }
                Some(Command::Part(slug)) => {
                    let slug = api::normalise_slug(&slug);
                    pending_connects.remove(&slug);
                    for name in watched.remove(&slug) {
                        let _ = socket.send(WsMessage::Text(realtime::unsubscribe(&name).to_string())).await;
                    }
                    state.runtime.forget_kick_channel(&format!("{account_id}|{slug}"));
                }
            },
            Some(done) = prep_rx.recv() => {
                let waiters = pending_connects.remove(&done.slug).unwrap_or_default();
                let buffer_id = crate::model::buffer_id(account_id, &done.slug);
                match done.result {
                    Ok(channel) => {
                        subscribe(&mut socket, channel.chatroom_id, channel.id).await?;
                        watched.add(&channel);
                        if done.remember_on_ok {
                            remember(state, account_id, &channel.slug);
                        }
                        state.runtime.demand_register(state, account_id, &channel.slug);
                        state.runtime.demand_mark_connected(state, &buffer_id);
                        spawn_channel_cards_and_pin(state, &buffer_id);
                        for reply in waiters {
                            let _ = reply.send(Ok(()));
                        }
                    }
                    Err(e) if no_such_channel(&e) && !done.remember_on_ok => {
                        let msg = format!("{e:#}");
                        forget_missing(state, account_id, &done.slug);
                        for reply in waiters {
                            let _ = reply.send(Err(msg.clone()));
                        }
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        tracing::warn!("kick[{account_id}]: could not watch a channel: {msg}");
                        if state.runtime.get_buffer(&buffer_id).is_some() {
                            state.runtime.demand_mark_failed(state, &buffer_id, msg.clone());
                        }
                        if waiters.is_empty() {
                            state.runtime.report_progress(state, account_id, &msg);
                        } else {
                            for reply in waiters {
                                let _ = reply.send(Err(msg.clone()));
                            }
                        }
                    }
                }
            }
            _ = live_poll.tick() => {
                let (state, http) = (state.clone(), http.clone());
                let account_id = account_id.to_string();
                let token = state.accounts.get_kick(&account_id).and_then(|c| c.token).filter(|t| !t.is_empty());
                let saved: Vec<String> = state
                    .accounts
                    .get_kick(&account_id)
                    .map(|c| c.channels.into_iter().map(|s| api::normalise_slug(&s)).filter(|s| !s.is_empty()).collect())
                    .unwrap_or_default();
                let cursor = uncovered_cursor;
                uncovered_cursor = uncovered_cursor.wrapping_add(UNCOVERED_LIVE_BATCH);
                tokio::spawn(async move {
                    let covered = match token.as_deref() {
                        Some(tok) => refresh_followed_live(&state, &http, &account_id, tok).await,
                        None => std::collections::HashSet::new(),
                    };
                    let uncovered: Vec<String> = saved.into_iter().filter(|s| !covered.contains(s)).collect();
                    if !uncovered.is_empty() {
                        let start = cursor % uncovered.len();
                        let batch: Vec<String> = (0..uncovered.len().min(UNCOVERED_LIVE_BATCH))
                            .map(|i| uncovered[(start + i) % uncovered.len()].clone())
                            .collect();
                        refresh_uncovered_live(&state, &http, &account_id, &batch).await;
                    }
                });
            }
            _ = renew.tick() => {
                let token = realtime::token(&http, &realtime_client, None).await.context("renewing the chat connection's token")?;
                socket.send(WsMessage::Text(realtime::refresh(&token).to_string())).await
                    .context("Kick's chat connection went away")?;
            }
            frame = socket.next() => match frame {
                None => anyhow::bail!("Kick closed the chat connection"),
                Some(Err(e)) => return Err(e).context("reading from Kick's chat"),
                Some(Ok(WsMessage::Text(text))) => handle_frame(state, account_id, &mut watched, &text, &mut socket).await?,
                Some(Ok(WsMessage::Close(_))) => anyhow::bail!("Kick closed the chat connection"),
                Some(Ok(_)) => {}
            },
        }
    }
}

/// Opens the realtime connection as a guest: where it is, a token for it, and
/// the wait for the service to accept it. Returns how long the token is good
/// for, which is how long until it has to be renewed.
async fn open_realtime(http: &reqwest::Client, client: &str) -> Result<(Socket, Duration)> {
    let url = realtime::address(http, client).await?;
    let token = realtime::token(http, client, None).await?;
    let (mut socket, _) = crate::net::route::websocket(super::api::SHARED_KEY, url.as_str()).await.context("connecting to Kick's chat")?;
    socket.send(WsMessage::Text(realtime::connect(&token).to_string())).await.context("opening the connection to Kick's chat")?;
    let waited = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match socket.next().await {
                None => anyhow::bail!("Kick closed the chat connection before it answered"),
                Some(Err(e)) => return Err(e).context("reading from Kick's chat"),
                Some(Ok(WsMessage::Text(text))) => {
                    for said in realtime::read(&text) {
                        match said {
                            realtime::Said::Connected { ttl } => return Ok(ttl),
                            realtime::Said::Refused(why) | realtime::Said::Disconnect(why) => anyhow::bail!("Kick's chat refused the connection: {why}"),
                            _ => {}
                        }
                    }
                }
                Some(Ok(WsMessage::Close(_))) => anyhow::bail!("Kick closed the chat connection before it answered"),
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .context("Kick's chat did not answer")??;
    // Renewed well before it runs out. Not at the last moment: a renewal that
    // is slow or retried must still land inside the token's life.
    let ttl = waited.unwrap_or(2700);
    Ok((socket, Duration::from_secs((ttl * 2 / 3).max(30))))
}

pub(super) type Socket = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<crate::net::route::TcpOrSocks>,
>;

/// Everything about starting to follow a channel except the subscription:
/// resolve the handle, make its buffer, learn its emotes.
///
/// Split from the subscribe on purpose, because the two fail for opposite
/// reasons and want opposite answers. A handle that does not resolve is this
/// one channel's problem and the connection carries on without it; a socket
/// that will not carry the subscription is the connection's problem, and
/// swallowing that leaves a buffer sitting there looking joined while nothing
/// will ever arrive in it.
///
/// The buffer exists before the subscription does, so the first message to
/// arrive has somewhere to land rather than racing the thing that would have
/// created it.
async fn prepare(
    state: &AppState,
    http: &reqwest::Client,
    config: &KickAccountConfig,
    account_id: &str,
    handle: &str,
) -> Result<api::Channel> {
    let channel = api::channel(http, handle).await?;

    // No set_buffer_group here. ensure_buffer already files a new buffer under
    // its own account's rail entry, which is exactly where a Kick channel
    // belongs - there is no guild or space above it. Saying so again with the
    // bare account id wrote a group that does not exist, and a buffer in a
    // group with no rail tile is a conversation with no way to reach it:
    // receiving fine, listed by the daemon, and invisible.
    let buffer = state.runtime.ensure_buffer(state, account_id, &channel.slug, "channel");
    state.runtime.set_buffer_link(state, &buffer.id, None);
    state.runtime.set_kick_channel(
        &buffer.id,
        crate::runtime::KickChannel {
            slug: channel.slug.clone(),
            channel_id: channel.id,
            history_cursor: None,
            chatroom_id: channel.chatroom_id,
            subscribed: false,
            followers_only: channel.followers_only,
            subscribers_only: channel.subscribers_only,
            slow_seconds: None,
            emotes: Vec::new(),
        },
    );

    // What is on air. A Kick channel is a stream as much as a chat, and moho
    // showed only the chat - so the title, the game and how many people are
    // watching, which is most of what a viewer wants to know, were nowhere.
    // Follow state is not asked for here: this runs for every channel at
    // connect, and that would be one extra request per channel before the
    // first message arrives. It is filled in when the channel is opened.
    announce_stream(state, &buffer.id, &channel, None, channel.playback_url.as_deref().filter(|_| channel.live.is_some()).map(api::Playback::of).as_ref());

    // The streamer's own picture on the channel. Parsed since the first
    // version of this backend and used by nothing, so every Kick channel drew
    // as a bare "#" among rows that all had faces.
    if let Some(avatar) = channel.avatar_url.as_deref().filter(|a| !a.is_empty()) {
        state.runtime.set_buffer_avatar(state, &buffer.id, avatar);
    }

    // How the chat is restricted, said before anybody tries to speak into it.
    // Both values were already being parsed and then read by nothing, so moho
    // knew a channel was subscribers-only and let somebody type into it
    // anyway, learning otherwise from a refused send.
    state.runtime.set_kick_chat_mode(
        state,
        &buffer.id,
        channel.followers_only,
        channel.subscribers_only,
        None,
    );

    // The past, before the present starts arriving. Backgrounded with the
    // rest so a channel's first messages are not held up by it, and recorded
    // with their own timestamps so they sort into place whichever lands first.
    //
    // The cursor is kept so scrolling up continues where this stopped rather
    // than fetching the same page again.
    {
        let state = state.clone();
        let http = http.clone();
        let slug = channel.slug.clone();
        let buffer_id = buffer.id.clone();
        let account_id = account_id.to_string();
        let channel_id = channel.id;
        tokio::spawn(async move {
            let next = backfill(&state, &http, &account_id, &slug, channel_id, None).await;
            state.runtime.set_kick_history_cursor(&buffer_id, next);
        });
    }

    // The emote table and this account's standing in the channel are fetched
    // in the background rather than before the subscription.
    //
    // They are two more round trips per channel, and connecting can open fifty
    // at once now that a first connect brings in what the account follows -
    // which made "connecting" take as long as a hundred and fifty requests
    // while no messages arrived at all. Nothing needs them to be there yet:
    // the room id above is what a message needs to land, and the emote picker
    // is opened seconds later at the earliest.
    tokio::spawn({
        let state = state.clone();
        let http = http.clone();
        let token = config.token.clone().filter(|t| !t.is_empty());
        let slug = channel.slug.clone();
        let buffer_id = buffer.id.clone();
        let account_id = account_id.to_string();
        let avatar_url = channel.avatar_url.clone();
        async move {
            // Whether this account may *use* the streamer's subscriber emotes.
            // Treated as "no" if Kick will not say, which costs a greyed-out
            // emote rather than a conversation.
            let subscribed = match token.as_deref() {
                None => false,
                Some(token) => api::standing(&http, token, &slug).await.map(|s| s.subscribed).unwrap_or(false),
            };
            let emotes = api::emotes(&http, &slug).await.unwrap_or_default();

            // The same emotes, as a place they come from rather than as this
            // room's list. A Kick subscription buys the right to use that
            // channel's emotes across the whole site, so whether these reach
            // beyond this buffer is the subscription itself - which is why the
            // flag is set from it rather than being false everywhere but the
            // room on screen (see #205).
            if !emotes.is_empty() {
                let entries: Vec<crate::model::EmojiEntry> = emotes
                    .iter()
                    .map(|e| crate::model::EmojiEntry {
                        id: emotes::token(&e.id, &e.name),
                        name: e.name.clone(),
                        url: Some(e.url.clone()),
                        animated: false,
                        locked: e.subscribers_only && !subscribed,
                    })
                    .collect();
                state.runtime.set_emoji_source(
                    &account_id,
                    crate::model::EmojiSource {
                        id: format!("kick:{slug}"),
                        name: slug.clone(),
                        service: "kick".to_string(),
                        kind: "text".to_string(),
                        icon_url: avatar_url.clone(),
                        buffers: vec![buffer_id.clone()],
                        sendable_anywhere: subscribed,
                        emoji: entries,
                    },
                );
            }

            state.runtime.set_kick_emotes(&buffer_id, emotes, subscribed);
        }
    });

    Ok(channel)
}

/// Refreshes active poll, prediction and pinned message for a Kick channel
/// that just connected.
fn spawn_channel_cards_and_pin(state: &AppState, buffer_id: &str) {
    let (state, buffer_id) = (state.clone(), buffer_id.to_string());
    tokio::spawn(async move {
        refresh_poll(&state, &buffer_id).await;
        refresh_prediction(&state, &buffer_id).await;
        pins::refresh_pin(&state, &buffer_id).await;
    });
}

/// Re-hydrates a Kick channel on reconnect from idle using its already-cached
/// IDs and emotes: backfills recent chat, refreshes poll/prediction/pin, and
/// throttles a stream metadata check without repeating `/channels/<slug>` or
/// `/emotes/<slug>` when already known.
fn spawn_connected_extras(
    state: &AppState,
    http: &reqwest::Client,
    account_id: &str,
    buffer_id: &str,
    known: &crate::runtime::KickChannel,
) {
    let (state, http, account_id, buffer_id, slug, channel_id) = (
        state.clone(),
        http.clone(),
        account_id.to_string(),
        buffer_id.to_string(),
        known.slug.clone(),
        known.channel_id,
    );
    tokio::spawn(async move {
        let next = backfill(&state, &http, &account_id, &slug, channel_id, None).await;
        state.runtime.set_kick_history_cursor(&buffer_id, next);
        refresh_stream(&state, &buffer_id).await;
        refresh_poll(&state, &buffer_id).await;
        refresh_prediction(&state, &buffer_id).await;
        pins::refresh_pin(&state, &buffer_id).await;
    });
}

/// Asks the socket for everything that happens in a channel's chat.
///
/// Several subscriptions, not one, because Kick scatters them and only the first
/// carries what people say. Watching that one alone is why a chat can look
/// quiet while the stream is visibly reacting to something. Measured against a
/// live subathon rather than guessed - each name here is one an event was
/// actually observed arriving on:
///
///   - `chatrooms.<room>.v2`  what people say, and plain subscriptions
///   - `chatroom_<room>`      rewards and gifted subscriptions, on an older name entirely
///   - `channel.<channel>`    going live, and the channel's own subscriptions
///   - `channel_<channel>`    KICKs sent to the streamer, and goal and leaderboard updates
///
/// There used to be a sixth, `chatrooms.<room>` without the `.v2`. Kick's own
/// apps do not ask for it, and six minutes on a channel with 60,000 watching
/// delivered nothing on it - chat came on `.v2` and rewards on `chatroom_` -
/// so it was a subscription to silence, paid for on every channel opened.
///
/// The overlap is real and deliberate on Kick's part: one subscription arrives
/// more than once over several of these. Which of the three is believed is settled
/// in `describe_action`, not here - subscribing to fewer channels would lose
/// whole categories of event to avoid a duplicate that is cheaper to filter.
///
/// Empty auth: all four are public, and this backend subscribes to nothing
/// that is not.
pub(super) async fn subscribe(socket: &mut Socket, chatroom_id: u64, channel_id: u64) -> Result<()> {
    for channel in [
        format!("chatrooms.{chatroom_id}.v2"),
        format!("chatroom_{chatroom_id}"),
        format!("channel.{channel_id}"),
        // A third name for the channel, with an underscore, which is where
        // KICKs sent to the streamer arrive and nothing else this client
        // listened to carries them - found by listening to a live channel's
        // public events rather than guessed, which is why a gift of KICKs was
        // never drawn: nobody had asked for the subscription it came on.
        format!("channel_{channel_id}"),
        // Predictions are broadcast nowhere near the chat: Kick's own viewer
        // panel listens on this one, and this client heard none of them
        // because it never asked. Named with hyphens rather than dots, which
        // is a detail worth spelling out - the parser that reads a channel
        // id back out of a subscription has to know both shapes.
        format!("predictions-channel-{channel_id}"),
    ] {
        socket
            .send(WsMessage::Text(realtime::subscribe(&channel).to_string()))
            .await
            .context("subscribing to the channel's chat")?;
    }
    Ok(())
}

/// Where an event arrived. The most reliable way to know whose channel it
/// belongs to: a chat message names its room in the payload, but the
/// doing-things events name variously the channel, the chatroom, or nothing at
/// all - while the service always says which subscription delivered it.
pub(super) struct Delivery {
    pub(super) channel: Option<String>,
}

pub(super) async fn handle_frame(
    state: &AppState,
    account_id: &str,
    watched: &mut Watched,
    text: &str,
    socket: &mut Socket,
) -> Result<()> {
    for said in realtime::read(text) {
        match said {
            realtime::Said::Ping => socket.send(WsMessage::Text(realtime::pong().to_string())).await?,
            realtime::Said::Published { channel, event, data } => handle_event(state, account_id, watched, &event, Some(&channel), data)?,
            // A refused subscription is a channel that will not arrive, and
            // looks like nothing: said in the log, once for each.
            realtime::Said::Refused(why) => tracing::warn!("kick[{account_id}]: the chat service refused a request: {why}"),
            realtime::Said::Disconnect(why) => anyhow::bail!("Kick's chat ended the connection: {why}"),
            realtime::Said::Connected { .. } | realtime::Said::Other => {}
        }
    }
    Ok(())
}

/// The channel behind a conversation, waiting a little for it to arrive.
///
/// A window restores the conversation it had open before its account has
/// finished connecting - which for Kick means before the channel's ids are
/// known - so asking straight away is asking too early. Every caller here is
/// already running in the background, and the alternative to waiting is a
/// poll or a prediction that is running right now and shows up nowhere until
/// something else changes.
pub(super) async fn channel_when_ready(state: &AppState, buffer_id: &str) -> Option<crate::runtime::KickChannel> {
    for wait in [0, 3, 8, 20] {
        if wait > 0 {
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
        if let Some(channel) = state.runtime.kick_channel(buffer_id) {
            return Some(channel);
        }
    }
    None
}

/// Which watched channel an event belongs to.
///
/// The subscription it arrived on is asked first and is the reliable answer:
/// this connection subscribed per room, so the room is in the name. The
/// payload is the fallback, because these events disagree about what they name -
/// some carry the chatroom, some the channel, some neither - and a fallback
/// that is occasionally right beats an event dropped for lack of a field.
pub(super) fn channel_of(watched: &Watched, subscription: &Option<String>, payload: &serde_json::Value) -> Option<String> {
    if let Some(name) = subscription.as_deref() {
        match id_in_subscription(name) {
            Some(Subscribed::Chatroom(id)) => {
                if let Some(slug) = watched.by_chatroom.get(&id) {
                    return Some(slug.clone());
                }
            }
            Some(Subscribed::Channel(id)) => {
                if let Some(slug) = watched.by_channel.get(&id) {
                    return Some(slug.clone());
                }
            }
            None => {}
        }
    }
    // Each id is looked up only in its own map, for the same reason there are
    // two of them.
    if let Some(id) = payload.get("chatroom_id").and_then(|v| v.as_u64()) {
        if let Some(slug) = watched.by_chatroom.get(&id) {
            return Some(slug.clone());
        }
    }
    let channel = payload
        .get("livestream")
        .and_then(|l| l.get("channel_id"))
        .or_else(|| payload.get("channel_id"))
        .and_then(|v| v.as_u64())?;
    watched.by_channel.get(&channel).cloned()
}

/// Which of Kick's two numbers a subscription name carries.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Subscribed {
    Chatroom(u64),
    Channel(u64),
}

pub(super) fn id_in_subscription(name: &str) -> Option<Subscribed> {
    if let Some(rest) = name.strip_prefix("chatrooms.").or_else(|| name.strip_prefix("chatroom_")) {
        return rest.split('.').next()?.parse().ok().map(Subscribed::Chatroom);
    }
    if let Some(rest) = name.strip_prefix("channel.").or_else(|| name.strip_prefix("channel_")) {
        return rest.split('.').next()?.parse().ok().map(Subscribed::Channel);
    }
    if let Some(rest) = name.strip_prefix("predictions-channel-") {
        return rest.parse().ok().map(Subscribed::Channel);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::kick::testkit::*;





    #[test]
    fn finds_the_channel_by_the_subscription_it_arrived_on() {
        let w = watching_odablock();
        let none = serde_json::json!({});
        // All four names this connection subscribes to resolve to the same
        // streamer, across both of Kick's number spaces.
        for name in ["chatrooms.2393554.v2", "chatroom_2393554", "channel.2401072"] {
            assert_eq!(channel_of(&w, &Some(name.into()), &none).as_deref(), Some("odablock"), "for {name}");
        }
    }

    #[test]
    fn falls_back_to_whichever_id_the_payload_carries() {
        let w = watching_odablock();
        for payload in [
            serde_json::json!({ "livestream": { "channel_id": 2401072 } }),
            serde_json::json!({ "channel_id": 2401072 }),
            serde_json::json!({ "chatroom_id": 2393554 }),
        ] {
            assert_eq!(channel_of(&w, &None, &payload).as_deref(), Some("odablock"), "for {payload}");
        }
        // A channel this account is not watching is not ours to report.
        assert_eq!(channel_of(&w, &None, &serde_json::json!({ "channel_id": 1 })), None);
    }

    #[test]
    fn each_event_says_what_kind_of_thing_it_is() {
        // So a reader can turn off raids without losing redemptions. One kind
        // for all of them made the settings a single on-or-off switch.
        let kind = |event: &str, p: serde_json::Value| describe_action(event, &p).map(|(k, _)| k);
        assert_eq!(kind("RewardRedeemedEvent", serde_json::json!({ "username": "a", "reward_title": "x" })), Some("reward"));
        assert_eq!(kind("SubscriptionEvent", serde_json::json!({ "username": "a" })), Some("sub"));
        assert_eq!(kind("GiftedSubscriptionsEvent", serde_json::json!({ "gifter_username": "a" })), Some("sub"));
        assert_eq!(kind("StreamHostEvent", serde_json::json!({ "host_username": "a" })), Some("raid"));
        assert_eq!(kind("UserBannedEvent", serde_json::json!({ "user": { "username": "a" } })), Some("moderation"));
    }

    #[test]
    fn never_confuses_one_streamers_numbers_for_anothers() {
        // The bug two maps exist to prevent: nothing stops one streamer's
        // chatroom id from being another's channel id, and a single map keyed
        // by "some id" would deliver one's events into the other's buffer.
        let mut w = Watched::default();
        w.add(&api::Channel {
            id: 999, chatroom_id: 111, slug: "first".into(), username: "first".into(),
            avatar_url: None, subscribers_only: false, followers_only: false, live: None, followers: None,
            playback_url: None,
        });
        w.add(&api::Channel {
            id: 222, chatroom_id: 999, slug: "second".into(), username: "second".into(),
            avatar_url: None, subscribers_only: false, followers_only: false, live: None, followers: None,
            playback_url: None,
        });
        // 999 is first's channel and second's chatroom. Which one is meant is
        // never a guess - the subscription name says which kind it is.
        assert_eq!(channel_of(&w, &Some("channel.999".into()), &serde_json::json!({})).as_deref(), Some("first"));
        assert_eq!(channel_of(&w, &Some("chatrooms.999.v2".into()), &serde_json::json!({})).as_deref(), Some("second"));
    }

    #[test]
    fn closing_a_channel_cancels_every_subscription_it_had() {
        let mut w = watching_odablock();
        let mut names = w.remove("odablock");
        names.sort();
        assert_eq!(
            names,
            vec!["channel.2401072", "channel_2401072", "chatroom_2393554", "chatrooms.2393554.v2", "predictions-channel-2401072"]
        );
        // And it is gone from both maps, so a straggling event has nowhere to
        // land rather than reopening the buffer that was just closed.
        assert_eq!(channel_of(&w, &Some("chatrooms.2393554.v2".into()), &serde_json::json!({})), None);
        assert!(w.remove("odablock").is_empty());
    }

    #[test]
    fn reads_the_id_out_of_a_subscription_name() {
        assert_eq!(id_in_subscription("chatrooms.123.v2"), Some(Subscribed::Chatroom(123)));
        assert_eq!(id_in_subscription("chatroom_123"), Some(Subscribed::Chatroom(123)));
        assert_eq!(id_in_subscription("channel.123"), Some(Subscribed::Channel(123)));
        assert_eq!(id_in_subscription("channel_123"), Some(Subscribed::Channel(123)));
        assert_eq!(id_in_subscription("chatrooms.abc"), None);
        assert_eq!(id_in_subscription("something-else"), None);
    }
}

#[cfg(test)]
mod live {
    use super::*;
    use crate::backend::kick::testkit::simulated_daemon;
    use crate::runtime::ConnState;

    /// Against the real service: a signed-out account opens a live channel and
    /// has to hear somebody talk in it. Nothing is sent. Ignored because it
    /// needs the network and a channel that is live and busy.
    ///
    /// ```text
    /// MOHO_KICK_CHANNEL=xqc cargo test --release kick::socket::live -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "needs the network and a live Kick channel"]
    async fn a_signed_out_reader_hears_a_live_channel() {
        crate::tls::install_ring_default();
        let _ = tracing_subscriber::fmt().with_env_filter("nobilis::backend::kick=info").with_test_writer().try_init();
        let channel = std::env::var("MOHO_KICK_CHANNEL").unwrap_or_else(|_| "xqc".to_string());
        let state = simulated_daemon("kick-live-probe");
        let config = KickAccountConfig { username: "reader".into(), channels: vec![channel.clone()], ..Default::default() };
        let id = config.account_id();
        state.accounts.add_kick(config.clone()).unwrap();
        spawn(state.clone(), config);
        let buffer = crate::model::buffer_id(&id, &channel);
        let mut heard = 0;
        for _ in 0..240 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            heard = state.store.get_backlog(&buffer, 0, 200).map(|m| m.iter().filter(|m| m.kind == "chat" || m.kind == "message").count()).unwrap_or(0);
            if heard >= 5 && state.runtime.conn_state(&id) == Some(ConnState::Connected) {
                break;
            }
        }
        // And for as long as asked, to see that the keepalive is answered and
        // that chat keeps arriving after the first minute.
        let secs: u64 = std::env::var("MOHO_KICK_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        let before = heard;
        tokio::time::sleep(Duration::from_secs(secs)).await;
        let after = state.store.get_backlog(&buffer, 0, 1000).map(|m| m.len()).unwrap_or(0);
        println!("after {secs}s more: {} -> {after} message(s); state {:?}", before, state.runtime.conn_state(&id));
        if secs > 0 {
            assert!(after > before, "chat kept arriving");
            assert_eq!(state.runtime.conn_state(&id), Some(ConnState::Connected));
        }
        println!("state {:?}; heard {heard} message(s) in {channel}", state.runtime.conn_state(&id));
        for m in state.store.get_backlog(&buffer, 0, 5).unwrap_or_default() {
            println!("  {}: {}", m.from, m.body.chars().take(80).collect::<String>());
        }
        assert!(heard >= 5, "a live channel's chat should be arriving");
    }
}
