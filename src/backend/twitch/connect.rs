//! An account's connection to Twitch.
//!
//! Two things run side by side for each account, ended together:
//!
//! - **keeping the sign-in good.** The access token lasts four hours; this
//!   renews it before it stops, with the refresh token, which is single-use -
//!   so what comes back is written down before anything else is done with it -
//!   and checks who it belongs to when it starts and every so often after. A
//!   token Twitch will not accept any more (revoked, or thirty days unused)
//!   stops the account in the one state that says "sign in again", where
//!   retrying could never help.
//! - **the chat connection** (`session`): Twitch's IRC over a websocket, read
//!   anonymously or signed in, with every channel the account has open joined
//!   on it, and the commands the window gives it - join, part, say - handled on
//!   the same connection. It reconnects with a growing wait and rejoins.
//!
//! An anonymous account has no token to keep good and only the second runs.

use super::auth::{self, Renewal};
use super::chat::{self, Rooms};
use super::irc;
use crate::accounts::TwitchAccountConfig;
use crate::runtime::ConnState;
use crate::state::AppState;
use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// How often a good token is checked again with Twitch, in seconds. Twitch
/// asks apps to validate from time to time, and it is how a token revoked on
/// twitch.tv is noticed before it is next needed.
const VALIDATE_EVERY: i64 = 60 * 60;

/// Where Twitch's chat is.
pub const IRC_URL: &str = "wss://irc-ws.chat.twitch.tv:443";

/// Who to tell when a join has come to something.
pub type JoinReply = oneshot::Sender<std::result::Result<(), String>>;

/// What the window asks the connection to do.
pub enum Command {
    /// Open a brand-new channel: join it, make its conversation, remember it.
    /// Answers when Twitch has said the channel is there, or that it is not.
    Join(String, Option<JoinReply>),
    /// Connect an existing idle/failed channel on demand.
    Connect(String, Option<JoinReply>),
    /// Part a channel and return it to idle while keeping its buffer and history.
    GoIdle(String),
    /// Close and forget a channel permanently.
    Part(String),
    /// Say something in one, optionally as a reply to a message by its id.
    Say { channel: String, text: String, reply_to: Option<String>, respond: oneshot::Sender<std::result::Result<(), String>> },
    /// Do something to a channel's chat, or as oneself: remove a message, time
    /// somebody out, change a mode, whisper (see `moderation`). `target_id`
    /// is the person's Twitch number where the window already knows it.
    Act { channel: String, action: super::moderation::Action, target_id: Option<String>, respond: oneshot::Sender<std::result::Result<String, String>> },
}

pub fn spawn(state: AppState, config: TwitchAccountConfig) {
    let account_id = config.account_id();
    let routed = state.accounts.all_twitch().iter().any(|a| a.use_tor) || config.use_tor;
    crate::net::route::router().mark(super::SHARED_KEY, routed);
    state.runtime.begin_connection(&state, &account_id);
    // A sender that outlives the connection: a join asked for while it is
    // reconnecting waits in the queue and is made when it is back.
    let (tx, rx) = mpsc::unbounded_channel::<Command>();
    state.runtime.set_twitch_sender(&account_id, tx);
    let realtime = super::realtime::register(&account_id);
    let join_handle = tokio::spawn({
        let account_id = account_id.clone();
        let state = state.clone();
        async move {
            // Ended together: a sign-in Twitch will not accept stops the chat
            // too, and an account with nothing to keep good just chats.
            tokio::select! {
                _ = keeper(&state, &account_id, auth::ID_ROOT) => {}
                _ = chat_loop(&state, &account_id, rx) => {}
                // Raids, polls and predictions, heard from Twitch's own realtime service.
                _ = super::realtime::run(state.clone(), account_id.clone(), realtime, super::realtime::HERMES_URL.to_string(), super::gql::ROOT.to_string()) => {}
            }
            state.runtime.remove_task_handle(&account_id);
        }
    });
    state.runtime.insert_task_handle(&account_id, join_handle.abort_handle());
}

/// What keeping a sign-in good came to.
#[derive(Debug, PartialEq)]
pub enum Kept {
    /// Good until the given time (Unix seconds); look again then.
    Good(i64),
    /// Twitch will not accept it. Sign in again.
    SignInAgain(String),
}

/// Makes the account's token good, renewing it if it is due or Twitch has
/// stopped accepting it, and saves what it learned.
pub async fn keep_good(state: &AppState, account_id: &str, root: &str) -> Result<Kept> {
    let http = super::client()?;
    let Some(cfg) = state.accounts.get_twitch(account_id) else {
        return Ok(Kept::SignInAgain("this account was removed".into()));
    };
    let now = chrono::Utc::now().timestamp();
    let mut token = cfg.access_token.clone();
    let mut expires_at = cfg.expires_at;

    // Due: renewed before anything is asked of the old one.
    let mut due = now >= expires_at - auth::RENEW_BEFORE;
    if !due {
        // Not due by the clock. Twitch may still have ended it - asked now, so that is found here.
        match auth::validate(&http, root, &token).await? {
            Some(who) => {
                state.accounts.mutate_twitch(account_id, |a| {
                    a.user_id = who.user_id.clone();
                    if !who.scopes.is_empty() {
                        a.scopes = who.scopes.clone();
                    }
                })?;
                let renew = auth::renew_at(now, who.expires_in);
                return Ok(Kept::Good(renew.min(now + VALIDATE_EVERY)));
            }
            None => due = true,
        }
    }
    if due {
        match auth::refresh(&http, root, &cfg.refresh_token).await {
            Ok(tokens) => {
                token = tokens.access_token.clone();
                expires_at = now + tokens.expires_in;
                // Written before it is used: the old refresh token is spent, and
                // a crash between here and the write would lose the account.
                state.accounts.mutate_twitch(account_id, |a| {
                    a.access_token = tokens.access_token.clone();
                    a.refresh_token = tokens.refresh_token.clone();
                    a.expires_at = expires_at;
                    if !tokens.scope.is_empty() {
                        a.scopes = tokens.scope.clone();
                    }
                })?;
            }
            Err(Renewal::Refused(why)) => return Ok(Kept::SignInAgain(if why.is_empty() { "Twitch no longer accepts this sign-in".into() } else { why })),
            Err(Renewal::Failed(e)) => return Err(e),
        }
        // And who it is, now that it is new.
        if let Some(who) = auth::validate(&http, root, &token).await? {
            state.accounts.mutate_twitch(account_id, |a| a.user_id = who.user_id.clone())?;
        }
    }
    Ok(Kept::Good(auth::renew_at(now, (expires_at - now).max(0)).min(now + VALIDATE_EVERY)))
}

/// Keeps the sign-in good for as long as the account exists. Never returns
/// for an anonymous account, and returns for one Twitch will not accept.
async fn keeper(state: &AppState, account_id: &str, root: &str) {
    let mut wait = 5u64;
    loop {
        let Some(cfg) = state.accounts.get_twitch(account_id) else { return };
        if !cfg.is_signed_in() {
            // Anonymous: nothing to keep good.
            std::future::pending::<()>().await;
        }
        match keep_good(state, account_id, root).await {
            Ok(Kept::Good(until)) => {
                wait = 5;
                let now = chrono::Utc::now().timestamp();
                tokio::time::sleep(Duration::from_secs((until - now).max(30) as u64)).await;
            }
            Ok(Kept::SignInAgain(why)) => {
                state.runtime.set_conn_state(state, account_id, ConnState::AuthFailed, Some(&format!("{why}. Sign in to Twitch again from Accounts.")));
                return;
            }
            // The network, or Twitch having a bad moment: the token may be fine.
            Err(e) => {
                tracing::debug!("twitch[{account_id}]: {e:#}");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                wait = (wait * 2).min(300);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The chat connection
// ---------------------------------------------------------------------------

/// Twitch's limit on joining channels is twenty in ten seconds for an account
/// that is signed in; one every half second and a bit is inside it.
const JOIN_EVERY: Duration = Duration::from_millis(550);

/// How long a join may wait for Twitch to say the channel is there. A channel
/// that does not exist is never answered at all, which is how it is told.
const JOIN_PATIENCE: Duration = Duration::from_secs(10);

/// How long the connection may be silent. Twitch pings every five minutes or
/// so; a connection that has heard nothing for longer than that is gone
/// without having said so.
const SILENCE: Duration = Duration::from_secs(7 * 60);

/// Twitch's limit on what one account may send, and the window it is counted
/// over: twenty messages in thirty seconds, a hundred for a moderator.
const SEND_WINDOW: Duration = Duration::from_secs(30);
const SEND_LIMIT: usize = 20;
const SEND_LIMIT_MODERATOR: usize = 100;

/// The longest message Twitch takes, in characters.
pub const MAX_MESSAGE: usize = 500;

/// Reads whatever a person typed as a channel: a login, with or without the
/// `#`, or an address of the channel's page. `None` for anything Twitch could
/// not have a channel called.
pub fn normalise_login(input: &str) -> Option<String> {
    let mut text = input.trim().to_lowercase();
    if let Some(rest) = text.split_once("twitch.tv/").map(|(_, r)| r.to_string()) {
        text = rest;
    }
    let text = text.trim_start_matches(['#', '@']).split(['/', '?', '#']).next().unwrap_or("").to_string();
    let valid = !text.is_empty() && text.len() <= 25 && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some(text)
}

async fn chat_loop(state: &AppState, account_id: &str, mut rx: mpsc::UnboundedReceiver<Command>) {
    state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
    let mut wait = 3u64;
    loop {
        if state.accounts.get_twitch(account_id).is_none() {
            return;
        }
        match session(state, account_id, &mut rx, IRC_URL, super::helix::API_ROOT, Timing::default()).await {
            Ok(()) => wait = 3,
            Err(e) => {
                tracing::debug!("twitch[{account_id}]: chat ended: {e:#}");
                state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
                state.runtime.report_progress(state, account_id, &format!("Twitch chat dropped ({e}) - reconnecting"));
            }
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        wait = (wait * 2).min(120);
    }
}

/// Somebody asked for a channel and is waiting to hear it is there: its login,
/// when to give up, whether it is a brand-new Join (whose buffer should be
/// dropped on timeout) vs an existing Connect, and who to tell.
struct Waiting {
    channel: String,
    deadline: tokio::time::Instant,
    is_new_join: bool,
    reply: Option<oneshot::Sender<std::result::Result<(), String>>>,
}

/// What a limit on sending says to a person, in seconds to wait.
fn send_wait(sent: &VecDeque<std::time::Instant>, limit: usize) -> Option<u64> {
    if sent.len() < limit {
        return None;
    }
    let oldest = sent.front()?;
    Some(SEND_WINDOW.saturating_sub(oldest.elapsed()).as_secs() + 1)
}

/// How fast a connection joins and how long it waits - the constants above,
/// as a value so a test need not wait ten seconds to see a channel is absent.
#[derive(Clone, Copy)]
struct Timing {
    join_every: Duration,
    join_patience: Duration,
    poll_every: Duration,
    /// Whether to ask Twitch what is on air. A test with a websocket for a Twitch has no GraphQL to ask.
    watch_streams: bool,
}

impl Default for Timing {
    fn default() -> Self {
        Self { join_every: JOIN_EVERY, join_patience: JOIN_PATIENCE, poll_every: POLL_EVERY, watch_streams: true }
    }
}

/// How often what is on air is asked for.
const POLL_EVERY: Duration = Duration::from_secs(60);

/// One chat connection, from connecting to its end. `Ok` when Twitch asked us
/// to reconnect; an error when it dropped.
async fn session(state: &AppState, account_id: &str, rx: &mut mpsc::UnboundedReceiver<Command>, url: &str, helix: &str, timing: Timing) -> Result<()> {
    let Some(cfg) = state.accounts.get_twitch(account_id) else { return Ok(()) };
    let token = cfg.is_signed_in().then(|| cfg.access_token.clone());
    let (mut socket, _) = crate::net::route::websocket(super::SHARED_KEY, url).await.context("connecting to Twitch's chat")?;
    for line in irc::greeting(&cfg.login, token.as_deref()) {
        socket.send(WsMessage::Text(format!("{line}\r\n"))).await?;
    }

    let mut rooms = Rooms::new(&cfg.login, &cfg.user_id);
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut joined: HashSet<String> = HashSet::new();
    // Joins waiting to hear that the channel is there, with who asked.
    let mut waiting: Vec<Waiting> = Vec::new();
    let mut sent: VecDeque<std::time::Instant> = VecDeque::new();
    let mut welcomed = false;
    let mut pacer = crate::channel_demand::JoinPacer::new(
        20,
        10_000,
        timing.join_every.as_millis() as u64,
        3,
    );
    let tick_every = timing.join_every.min(Duration::from_millis(50)).max(Duration::from_millis(10));
    let mut pace = tokio::time::interval(tick_every);
    // What is on air, asked for every saved channel (idle or connected), once a
    // minute: Twitch tells nobody when a stream starts or how many are watching.
    let mut poll = tokio::time::interval(timing.poll_every);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_heard = tokio::time::Instant::now();

    loop {
        tokio::select! {
            frame = socket.next() => {
                let Some(frame) = frame else { anyhow::bail!("the connection closed") };
                match frame.context("reading from Twitch's chat")? {
                    WsMessage::Text(text) => {
                        last_heard = tokio::time::Instant::now();
                        for raw in text.split("\r\n").filter(|l| !l.is_empty()) {
                            if raw.starts_with("PING") {
                                socket.send(WsMessage::Text("PONG :tmi.twitch.tv\r\n".to_string())).await?;
                                continue;
                            }
                            let Some(line) = irc::parse(raw) else { continue };
                            if line.command == "001" && !welcomed {
                                welcomed = true;
                                state.runtime.set_conn_state(state, account_id, ConnState::Connected, None);
                                // What was open last time, and - the first time a signed-in account connects - what it follows.
                                let mut channels = state.accounts.get_twitch(account_id).map(|a| a.channels).unwrap_or_default();
                                open_follows(state, account_id, helix, &mut channels).await;
                                for channel in &channels {
                                    state.runtime.ensure_buffer(state, account_id, channel, "channel");
                                    state.runtime.demand_register(state, account_id, channel);
                                }
                                let want_connected: HashSet<String> =
                                    state.runtime.demand_should_be_connected(account_id).into_iter().collect();
                                for channel in &channels {
                                    let buffer_id = crate::model::buffer_id(account_id, channel);
                                    if !want_connected.contains(&buffer_id) {
                                        continue;
                                    }
                                    state.runtime.demand_mark_connecting(state, &buffer_id);
                                    waiting.push(Waiting {
                                        channel: channel.clone(),
                                        deadline: tokio::time::Instant::now() + timing.join_patience + timing.join_every * queue.len() as u32,
                                        is_new_join: false,
                                        reply: None,
                                    });
                                    if !queue.contains(channel) {
                                        queue.push_back(channel.clone());
                                    }
                                }
                                // Initial batched live-status baseline for ALL channels
                                // (idle or connected) so live dots appear at once and
                                // already-live channels do not notify.
                                if timing.watch_streams && !channels.is_empty() {
                                    let (state, account_id) = (state.clone(), account_id.to_string());
                                    tokio::spawn(async move { super::stream::refresh(&state, &account_id, &channels).await });
                                }
                                continue;
                            }
                            let outcome = chat::handle(state, account_id, &mut rooms, &line, false);
                            if let Some(why) = outcome.refused {
                                state.runtime.set_conn_state(state, account_id, ConnState::AuthFailed, Some(&format!("{why}. Sign in to Twitch again from Accounts.")));
                                anyhow::bail!("Twitch refused the sign-in: {why}");
                            }
                            if outcome.reconnect {
                                return Ok(());
                            }
                            if let Some(channel) = outcome.joined {
                                joined.insert(channel.clone());
                                remember(state, account_id, &channel);
                                let buffer_id = crate::model::buffer_id(account_id, &channel);
                                state.runtime.demand_register(state, account_id, &channel);
                                state.runtime.demand_mark_connected(state, &buffer_id);
                                // What it is broadcasting, now: the header and the Watch button have nothing until this answers.
                                // And what its chat is written in: the badge pictures and the other services' emotes.
                                if timing.watch_streams {
                                    let (state, account_id, channel, buffer_id) = (state.clone(), account_id.to_string(), channel.clone(), buffer_id.clone());
                                    let room = rooms.room_ids.get(&channel).cloned();
                                    if let Some(room) = room.as_deref() {
                                        super::realtime::watch(&account_id, &channel, room);
                                    }
                                    tokio::spawn(async move {
                                        let (refreshing, extras) = (super::stream::refresh_one(&state, &buffer_id), load_extras(&state, &account_id, &channel, room.as_deref()));
                                        tokio::join!(refreshing, extras);
                                    });
                                }
                                for w in waiting.iter_mut().filter(|w| w.channel == channel) {
                                    if let Some(reply) = w.reply.take() {
                                        let _ = reply.send(Ok(()));
                                    }
                                }
                                waiting.retain(|w| w.channel != channel);
                            }
                            if let Some((channel, why)) = outcome.barred {
                                let buffer_id = crate::model::buffer_id(account_id, &channel);
                                if state.runtime.get_buffer(&buffer_id).is_some() {
                                    state.runtime.demand_mark_failed(state, &buffer_id, why.clone());
                                }
                                for w in waiting.iter_mut().filter(|w| w.channel == channel) {
                                    if let Some(reply) = w.reply.take() {
                                        let _ = reply.send(Err(why.clone()));
                                    }
                                }
                                waiting.retain(|w| w.channel != channel);
                            }
                        }
                    }
                    WsMessage::Ping(data) => socket.send(WsMessage::Pong(data)).await?,
                    WsMessage::Close(_) => anyhow::bail!("Twitch closed the connection"),
                    _ => {}
                }
            }

            command = rx.recv() => {
                let Some(command) = command else { return Ok(()) };
                match command {
                    Command::Join(login, reply) => {
                        let Some(channel) = normalise_login(&login) else {
                            if let Some(reply) = reply { let _ = reply.send(Err(format!("\"{login}\" cannot be a Twitch channel"))); }
                            continue;
                        };
                        let buffer_id = crate::model::buffer_id(account_id, &channel);
                        if joined.contains(&channel) {
                            state.runtime.ensure_buffer(state, account_id, &channel, "channel");
                            state.runtime.demand_register(state, account_id, &channel);
                            state.runtime.demand_mark_connected(state, &buffer_id);
                            if let Some(reply) = reply { let _ = reply.send(Ok(())); }
                            continue;
                        }
                        state.runtime.ensure_buffer(state, account_id, &channel, "channel");
                        state.runtime.demand_register(state, account_id, &channel);
                        state.runtime.demand_mark_connecting(state, &buffer_id);
                        waiting.push(Waiting {
                            channel: channel.clone(),
                            deadline: tokio::time::Instant::now() + timing.join_patience + timing.join_every * queue.len() as u32,
                            is_new_join: true,
                            reply,
                        });
                        if !queue.contains(&channel) {
                            queue.push_back(channel);
                        }
                    }
                    Command::Connect(login, reply) => {
                        let Some(channel) = normalise_login(&login) else {
                            if let Some(reply) = reply { let _ = reply.send(Err(format!("\"{login}\" cannot be a Twitch channel"))); }
                            continue;
                        };
                        let buffer_id = crate::model::buffer_id(account_id, &channel);
                        if joined.contains(&channel) {
                            state.runtime.demand_mark_connected(state, &buffer_id);
                            if let Some(reply) = reply { let _ = reply.send(Ok(())); }
                            continue;
                        }
                        state.runtime.ensure_buffer(state, account_id, &channel, "channel");
                        state.runtime.demand_mark_connecting(state, &buffer_id);
                        waiting.push(Waiting {
                            channel: channel.clone(),
                            deadline: tokio::time::Instant::now() + timing.join_patience + timing.join_every * queue.len() as u32,
                            is_new_join: false,
                            reply,
                        });
                        if !queue.contains(&channel) {
                            queue.push_back(channel);
                        }
                    }
                    Command::GoIdle(login) => {
                        let Some(channel) = normalise_login(&login) else { continue };
                        queue.retain(|c| *c != channel);
                        for w in waiting.iter_mut().filter(|w| w.channel == channel) {
                            if let Some(reply) = w.reply.take() {
                                let _ = reply.send(Err("channel went idle".into()));
                            }
                        }
                        waiting.retain(|w| w.channel != channel);
                        if joined.remove(&channel) {
                            socket.send(WsMessage::Text(format!("PART #{channel}\r\n"))).await?;
                        }
                        rooms.forget_channel(&channel);
                        super::realtime::unwatch(account_id, &channel);
                        let buffer_id = crate::model::buffer_id(account_id, &channel);
                        state.runtime.demand_mark_idle(state, &buffer_id);
                    }
                    Command::Part(login) => {
                        let Some(channel) = normalise_login(&login) else { continue };
                        queue.retain(|c| *c != channel);
                        waiting.retain(|w| w.channel != channel);
                        if joined.remove(&channel) {
                            socket.send(WsMessage::Text(format!("PART #{channel}\r\n"))).await?;
                        }
                        rooms.forget_channel(&channel);
                        super::realtime::unwatch(account_id, &channel);
                        super::badges::forget(&channel);
                        let _ = state.accounts.mutate_twitch(account_id, |a| a.channels.retain(|c| *c != channel));
                        let _ = state.accounts.forget_channel_flags(account_id, &channel);
                    }
                    Command::Act { channel, action, target_id, respond } => {
                        let result = act(state, account_id, &mut rooms, &channel, &action, target_id.as_deref(), helix).await;
                        let _ = respond.send(result);
                    }
                    Command::Say { channel, text, reply_to, respond } => {
                        let moderator = rooms.moderator_in.contains(&channel);
                        let result = say(state, account_id, &mut rooms, &joined, &mut sent, moderator, &channel, &text, reply_to.as_deref(), helix, &mut socket).await;
                        let _ = respond.send(result);
                    }
                }
            }

            _ = poll.tick() => {
                if welcomed && timing.watch_streams {
                    let logins: Vec<String> = state
                        .accounts
                        .get_twitch(account_id)
                        .map(|a| a.channels)
                        .unwrap_or_default();
                    if !logins.is_empty() {
                        let (state, account_id) = (state.clone(), account_id.to_string());
                        tokio::spawn(async move { super::stream::refresh(&state, &account_id, &logins).await });
                    }
                }
            }

            _ = pace.tick() => {
                if welcomed && !queue.is_empty() {
                    let now_ms = crate::channel_demand::monotonic_ms();
                    if pacer.wait_ms(now_ms) == 0 {
                        if let Some(channel) = queue.pop_front() {
                            socket.send(WsMessage::Text(format!("JOIN #{channel}\r\n"))).await?;
                            pacer.record(now_ms);
                        }
                    }
                }
                // A join Twitch never answered is a channel that is not there (or timed out).
                let now = tokio::time::Instant::now();
                let due: Vec<String> = waiting.iter().filter(|w| w.deadline <= now && !queue.contains(&w.channel)).map(|w| w.channel.clone()).collect();
                for channel in due {
                    let mut remove_buffer = false;
                    for w in waiting.iter_mut().filter(|w| w.channel == channel) {
                        if w.is_new_join {
                            remove_buffer = true;
                        }
                        if let Some(reply) = w.reply.take() {
                            let msg = if w.is_new_join {
                                format!("Twitch has no channel called {channel}")
                            } else {
                                format!("Twitch did not answer for {channel}")
                            };
                            let _ = reply.send(Err(msg));
                        }
                    }
                    waiting.retain(|w| w.channel != channel);
                    let buffer_id = crate::model::buffer_id(account_id, &channel);
                    if remove_buffer {
                        // Asked for by a person as a new channel: it does not exist, so it is not kept.
                        state.runtime.remove_buffer(state, &buffer_id);
                        let _ = socket.send(WsMessage::Text(format!("PART #{channel}\r\n"))).await;
                    } else {
                        // Saved channel that timed out on connect: stay in list as Failed.
                        let msg = format!("Twitch did not answer for {channel}");
                        state.runtime.demand_mark_failed(state, &buffer_id, msg.clone());
                        state.runtime.report_progress(state, account_id, &msg);
                    }
                }
                if last_heard.elapsed() > SILENCE {
                    anyhow::bail!("nothing heard from Twitch for {} minutes", SILENCE.as_secs() / 60);
                }
            }
        }
    }
}

/// How many followed channels are opened the first time: the live ones first, then the rest, up to this many.
const FOLLOWED_OPENED: usize = 100;

/// Adds what a signed-in account follows to the channels to open, once.
///
/// Once and never again, as Kick's is - the flag is kept with the account. A list read at every connection would
/// put back every channel the person had closed, which is the one thing closing a channel is meant to mean; after
/// this the list is theirs, and "Open everyone I follow" in Accounts reads it again when they want that.
async fn open_follows(state: &AppState, account_id: &str, helix: &str, channels: &mut Vec<String>) {
    let Some(cfg) = state.accounts.get_twitch(account_id).filter(|a| a.is_signed_in() && !a.followed_synced) else { return };
    if !cfg.scopes.iter().any(|s| s == "user:read:follows") || cfg.user_id.is_empty() {
        return;
    }
    let Ok(http) = super::client() else { return };
    let who = super::helix::Caller { root: helix, client_id: auth::CLIENT_ID, token: &cfg.access_token };
    let live = super::helix::followed(&http, &who, &cfg.user_id, true, FOLLOWED_OPENED).await;
    let all = super::helix::followed(&http, &who, &cfg.user_id, false, FOLLOWED_OPENED).await;
    if let (Err(e), Err(_)) = (&live, &all) {
        // Not retried at the next connection either, if it had been read before; here it never was, so it is tried again.
        state.runtime.report_progress(state, account_id, &format!("could not read your Twitch follows: {e:#}"));
        return;
    }
    let before = channels.len();
    for login in live.unwrap_or_default().into_iter().chain(all.unwrap_or_default()) {
        if channels.len() - before >= FOLLOWED_OPENED {
            break;
        }
        if !channels.contains(&login) {
            channels.push(login);
        }
    }
    let _ = state.accounts.mutate_twitch(account_id, |a| {
        a.channels = channels.clone();
        a.followed_synced = true;
    });
    let added = channels.len() - before;
    if added > 0 {
        state.runtime.report_progress(state, account_id, &format!("added {added} channels you follow on Twitch"));
    }
}

/// What a channel's chat is written in, fetched as it is joined: Twitch's badge
/// pictures and, for an account that signed in with the scope, the emotes it can use there.
async fn load_extras(state: &AppState, account_id: &str, channel: &str, room_id: Option<&str>) {
    let Ok(http) = super::client() else { return };
    super::badges::load_global(&http, super::gql::ROOT).await;
    super::badges::load_channel(&http, super::gql::ROOT, channel).await;

    // Twitch's own emotes for this account, which only an account can ask about.
    if let Some(room) = room_id {
        refresh_user_emotes(state, account_id, channel, room).await;
    }
}

/// Sorts what an account has into what belongs to the channel and what does not. A channel's own emotes are what it
/// lists (those the account has first, then the ones it would have to subscribe or follow for), and a changed version
/// of one (`<id>_BW`, `_SG` and so on, which a reward unlocks and the channel's list does not name) or any emote the
/// channel owns is the channel's too. Returns (the channel's the account can use, the channel's it cannot, the rest).
fn split_channel<'a>(
    room_id: &str,
    channels: &'a [super::helix::UserEmote],
    mine: &'a [super::helix::UserEmote],
) -> (Vec<&'a super::helix::UserEmote>, Vec<&'a super::helix::UserEmote>, Vec<&'a super::helix::UserEmote>) {
    if channels.is_empty() {
        return (Vec::new(), Vec::new(), mine.iter().collect());
    }
    let theirs: HashSet<&str> = channels.iter().map(|e| e.id.as_str()).collect();
    let have: HashSet<&str> = mine.iter().map(|e| e.id.as_str()).collect();
    let belongs = |e: &super::helix::UserEmote| {
        theirs.contains(e.id.as_str())
            || (!room_id.is_empty() && e.owner == room_id)
            || e.id.split_once('_').is_some_and(|(base, change)| theirs.contains(base) && change.len() <= 3 && change.chars().all(|c| c.is_ascii_uppercase()))
    };
    let mut usable: Vec<&super::helix::UserEmote> = channels.iter().filter(|e| have.contains(e.id.as_str())).collect();
    usable.extend(mine.iter().filter(|e| belongs(e) && !theirs.contains(e.id.as_str())));
    let locked = channels.iter().filter(|e| !have.contains(e.id.as_str())).collect();
    (usable, locked, mine.iter().filter(|e| !belongs(e)).collect())
}

/// Reads the emotes this account can use in a channel again, and replaces what the picker offers with them:
/// an emote that has lapsed (a 24-hour unlock, a limited-time one) is gone from Twitch's answer and so from the
/// picker, and one just unlocked is there.
pub async fn refresh_user_emotes(state: &AppState, account_id: &str, channel: &str, room_id: &str) {
    let Ok(http) = super::client() else { return };
    let Some(cfg) = state.accounts.get_twitch(account_id) else { return };
    if !cfg.is_signed_in() || !cfg.scopes.iter().any(|s| s == "user:read:emotes") || cfg.user_id.is_empty() {
        return;
    }
    let who = super::helix::Caller { root: super::helix::API_ROOT, client_id: auth::CLIENT_ID, token: &cfg.access_token };
    match super::helix::user_emotes(&http, &who, &cfg.user_id, room_id, 3000).await {
        Ok(mut mine) => {
            super::emotes::note_user_emotes(account_id, channel, room_id);
            // Twitch lists an emote once for each set it is in: one picture is one cell.
            let mut seen = HashSet::new();
            mine.retain(|e| seen.insert(e.id.clone()));
            let buffer_id = crate::model::buffer_id(account_id, channel);
            let entry = |e: &super::helix::UserEmote, locked: bool| crate::model::EmojiEntry {
                id: format!("[twitch:{}:{}:{}]", if e.animated { "aemote" } else { "emote" }, e.id, e.name.replace(']', "_")),
                name: e.name.clone(),
                url: Some(e.url.clone()),
                animated: e.animated,
                locked,
            };
            // What the channel has of its own is shown whole: what the account can use, and what it would have to
            // subscribe or follow for (greyed out, as Kick's are). The rest of what the account has is grouped by
            // whose it is: Twitch's own, and a section for each other channel (with its picture) that gives the
            // account emotes, as a subscription elsewhere does.
            let channels = super::helix::channel_emotes(&http, &who, room_id).await.unwrap_or_default();
            let (own_usable, own_locked, other) = split_channel(room_id, &channels, &mine);
            let section = |id: String, name: String, icon_url: Option<String>, emoji: Vec<crate::model::EmojiEntry>| crate::model::EmojiSource {
                id,
                name,
                service: "twitch".to_string(),
                kind: "text".to_string(),
                icon_url,
                buffers: vec![buffer_id.clone()],
                sendable_anywhere: false,
                emoji,
            };
            // Rebuilt whole: an owner the account no longer has emotes from is not left behind.
            state.runtime.clear_emoji_sources(account_id, &format!("twitch:{channel}"));
            let mut owners: Vec<String> = other.iter().map(|e| e.owner.clone()).filter(|o| !o.is_empty() && o != "twitch" && o != "0").collect();
            owners.sort();
            owners.dedup();
            let people = super::emotes::owners(&http, &who, &owners).await;
            let mut twitchs: Vec<crate::model::EmojiEntry> = Vec::new();
            let mut by_owner: std::collections::BTreeMap<String, Vec<crate::model::EmojiEntry>> = Default::default();
            for e in other {
                match people.get(&e.owner) {
                    Some(person) if !e.owner.is_empty() => by_owner.entry(person.login.clone()).or_default().push(entry(e, false)),
                    _ => twitchs.push(entry(e, false)),
                }
            }
            if !channels.is_empty() {
                // What can be used comes first, in the order Twitch lists it; what cannot follows, greyed out.
                let own: Vec<_> = own_usable.into_iter().map(|e| entry(e, false)).chain(own_locked.into_iter().map(|e| entry(e, true))).collect();
                state.runtime.set_emoji_source(account_id, section(format!("twitch:{channel}"), channel.to_string(), None, own));
            }
            state.runtime.set_emoji_source(account_id, section(format!("twitch:{channel}:1"), "Twitch".to_string(), None, twitchs));
            for (login, emoji) in by_owner {
                let person = people.values().find(|p| p.login == login);
                let picture = person.map(|p| p.picture.clone()).filter(|p| !p.is_empty());
                let name = person.map(|p| p.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| login.clone());
                state.runtime.set_emoji_source(account_id, section(format!("twitch:{channel}:2:{login}"), name, picture, emoji));
            }
        }
        Err(e) => tracing::debug!("twitch[{account_id}]: your emotes in {channel}: {e:#}"),
    }
}

/// Saves a channel once Twitch has said it is there, so it comes back tomorrow.
fn remember(state: &AppState, account_id: &str, channel: &str) {
    if let Some(cfg) = state.accounts.get_twitch(account_id) {
        if !cfg.channels.iter().any(|c| c == channel) {
            let mut channels = cfg.channels;
            channels.push(channel.to_string());
            let _ = state.accounts.mutate_twitch(account_id, |a| a.channels = channels.clone());
        }
    }
}

/// What scope an action needs, said to a person who has not turned it on.
fn scope_for(action: &super::moderation::Action) -> &'static str {
    use super::moderation::Action::*;
    match action {
        Timeout { .. } | Ban { .. } | Unban { .. } => "moderator:manage:banned_users",
        Delete { .. } => "moderator:manage:chat_messages",
        Slow(_) | Followers(_) | Subscribers(_) | EmoteOnly(_) | Unique(_) => "moderator:manage:chat_settings",
        Announce { .. } => "moderator:manage:announcements",
        Color(_) => "user:manage:chat_color",
        Whisper { .. } => "user:manage:whispers",
        Block { .. } | Unblock { .. } => "user:manage:blocked_users",
        Shoutout { .. } => "moderator:manage:shoutouts",
    }
}

/// Does what was asked, and says so in the channel (or, for a whisper, in its conversation).
async fn act(
    state: &AppState,
    account_id: &str,
    rooms: &mut Rooms,
    channel: &str,
    action: &super::moderation::Action,
    target_id: Option<&str>,
    helix: &str,
) -> std::result::Result<String, String> {
    let Some(cfg) = state.accounts.get_twitch(account_id).filter(|a| a.is_signed_in()) else {
        return Err("Sign in to Twitch from Accounts first".into());
    };
    if !cfg.scopes.iter().any(|s| s == scope_for(action)) {
        return Err("This sign-in was made before that was part of signing in. Sign in again from Accounts to add it".into());
    }
    use super::moderation::Action as A;
    let is_whisper = matches!(action, A::Whisper { .. });
    let room_id = rooms.room_ids.get(channel).cloned().unwrap_or_default();
    if !is_whisper && !matches!(action, A::Color(_) | A::Block { .. } | A::Unblock { .. }) && room_id.is_empty() {
        return Err(format!("Twitch has not told this account about {channel} yet"));
    }
    let http = super::client().map_err(|e| format!("{e:#}"))?;
    let cx = super::moderation::Ctx {
        token: &cfg.access_token,
        my_id: &cfg.user_id,
        room_id: &room_id,
        moderator: rooms.moderator_in.contains(channel),
        api_root: helix,
        client_id: auth::CLIENT_ID,
    };
    let done = super::moderation::run(&http, &cx, action, target_id).await?;
    match action {
        super::moderation::Action::Whisper { to, text } => {
            // Shown in the whisper's own conversation, as sent.
            let shown = if rooms.me_display.is_empty() { cfg.login.clone() } else { rooms.me_display.clone() };
            state.runtime.record_message_at(
                state,
                account_id,
                &super::chat::whisper_buffer(to),
                "dm",
                &shown,
                text,
                false,
                "chat",
                None,
                None,
                false,
                None,
                Vec::new(),
                Vec::new(),
                Some(cfg.user_id.clone()).filter(|i| !i.is_empty()),
                None,
                None,
                None,
            );
        }
        _ if !channel.is_empty() => super::moderation::say_done(state, account_id, channel, action, &done),
        _ => {}
    }
    Ok(done)
}

/// What it takes to send a message and show it as sent.
#[allow(clippy::too_many_arguments)]
async fn say<S>(
    state: &AppState,
    account_id: &str,
    rooms: &mut Rooms,
    joined: &HashSet<String>,
    sent: &mut VecDeque<std::time::Instant>,
    moderator: bool,
    channel: &str,
    text: &str,
    reply_to: Option<&str>,
    helix: &str,
    socket: &mut S,
) -> std::result::Result<(), String>
where
    S: futures::Sink<WsMessage, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let Some(cfg) = state.accounts.get_twitch(account_id) else { return Err("this account is gone".into()) };
    if !cfg.is_signed_in() {
        return Err("Sign in to Twitch from Accounts to talk in chat. Reading needs no account.".into());
    }
    if !joined.contains(channel) {
        return Err(format!("This account has not joined {channel} yet"));
    }
    // A slash command is an action, not a message: Twitch no longer reads them as text.
    if let Some(parsed) = super::moderation::parse(text) {
        let action = parsed?;
        act(state, account_id, rooms, channel, &action, None, helix).await?;
        return Ok(());
    }
    // An emote picked from the picker is a picture in the box and a token in the text; Twitch reads its word.
    let typed = text;
    let text = super::emotes::tokens_to_names(text);
    // Twitch's chat is one line: a break typed in the box becomes a space.
    let text: String = text.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return Err("There is nothing to send".into());
    }
    if text.chars().count() > MAX_MESSAGE {
        return Err(format!("Twitch takes at most {MAX_MESSAGE} characters in a message; this one has {}", text.chars().count()));
    }
    while sent.front().is_some_and(|t| t.elapsed() > SEND_WINDOW) {
        sent.pop_front();
    }
    if let Some(wait) = send_wait(sent, if moderator { SEND_LIMIT_MODERATOR } else { SEND_LIMIT }) {
        return Err(format!("Twitch lets an account send {} messages in 30 seconds. Wait {wait} seconds.", if moderator { SEND_LIMIT_MODERATOR } else { SEND_LIMIT }));
    }

    // The reply, quoted from what is stored when it is stored. Twitch needs
    // only the id of what is answered; the name in front and the quote above
    // are for how it is drawn.
    let parent = reply_to.and_then(|id| state.store.get_message(&crate::model::buffer_id(account_id, channel), id).ok().flatten());
    let shown_text = match &parent {
        Some(parent) => {
            // Twitch's own clients put the name in front of a reply's text.
            let login = parent.from.to_lowercase();
            let named = login.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if named && !text.starts_with('@') { format!("@{login} {text}") } else { text.clone() }
        }
        None => text.clone(),
    };

    // By Helix when this account may: it says whether a message was sent and
    // why not, and gives the message its id. Anything that stops it before
    // Twitch has heard the message (the network, a scope, a token) falls back
    // to IRC, which asks for no more than the account already agreed to.
    let room_id = rooms.room_ids.get(channel).cloned();
    let mut echoed_id: Option<String> = None;
    let mut via_helix = false;
    let by_helix = cfg.scopes.iter().any(|s| s == "user:write:chat") && !cfg.user_id.is_empty() && room_id.is_some();
    if by_helix {
        match super::client() {
            Ok(http) => match super::helix::send_chat_message(
                &http,
                &super::helix::Caller { root: helix, client_id: auth::CLIENT_ID, token: &cfg.access_token },
                &super::helix::Outgoing { broadcaster_id: room_id.as_deref().unwrap_or(""), sender_id: &cfg.user_id, message: &shown_text, reply_parent: reply_to },
            )
            .await
            {
                Ok(sent_by_helix) => match sent_by_helix.dropped {
                    None => {
                        via_helix = true;
                        echoed_id = Some(sent_by_helix.message_id).filter(|id| !id.is_empty());
                    }
                    Some(why) => return Err(why),
                },
                Err(super::helix::SendError::Refused(why)) => return Err(why),
                Err(super::helix::SendError::Unavailable(e)) => tracing::debug!("twitch[{account_id}]: Helix would not take a message, sending by IRC: {e:#}"),
            },
            Err(e) => tracing::debug!("twitch[{account_id}]: no HTTP client for Helix: {e:#}"),
        }
    }
    if !via_helix {
        let tags = reply_to.map(|id| format!("@reply-parent-msg-id={id} ")).unwrap_or_default();
        socket
            .send(WsMessage::Text(format!("{tags}PRIVMSG #{channel} :{shown_text}\r\n")))
            .await
            .map_err(|e| format!("Twitch's chat is not answering: {e}"))?;
    }
    sent.push_back(std::time::Instant::now());

    // Twitch does not send a message back to the one who sent it over IRC, so
    // it is shown as sent, in the colour and badges Twitch last said we have.
    // One sent by Helix is shown under the id Twitch gave it, so if Twitch
    // does send it back it is the same message and not a second.
    // Each emote in it, picked or typed, is drawn as the picture the others see.
    let mine: HashMap<String, String> = state
        .runtime
        .emoji_catalogue(account_id)
        .into_iter()
        .filter(|s| s.buffers.iter().any(|b| *b == crate::model::buffer_id(account_id, channel)))
        .flat_map(|s| s.emoji)
        .filter(|e| !e.locked)
        .map(|e| (e.name, e.id))
        .collect();
    let drawn: String = typed.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    let drawn = super::emotes::tokens_for_own(&drawn, &mine);
    let (action, plain) = match (text.strip_prefix("/me "), drawn.strip_prefix("/me ")) {
        (Some(_), Some(rest)) => (true, rest.to_string()),
        _ => (false, drawn),
    };
    let shown = if rooms.me_display.is_empty() { cfg.login.clone() } else { rooms.me_display.clone() };
    let style = crate::model::SenderStyle { color: rooms.me_color.clone(), badges: rooms.me_badges.get(channel).cloned().unwrap_or_default() };
    let reply = match (&parent, reply_to) {
        (Some(p), _) => {
            let root = p.reply_to.as_ref().and_then(|r| r.thread_root.clone()).unwrap_or_else(|| p.id.clone());
            Some(crate::model::ReplyPreview { id: p.id.clone(), from: p.from.clone(), body: p.body.clone(), thread: false, forwarded: false, thread_root: Some(root), chat: None })
        }
        _ => None,
    };
    state.runtime.record_message_at(
        state,
        account_id,
        channel,
        "channel",
        &shown,
        &plain,
        action,
        "chat",
        reply,
        echoed_id,
        false,
        None,
        Vec::new(),
        Vec::new(),
        Some(cfg.user_id.clone()).filter(|i| !i.is_empty()),
        None,
        None,
        Some(style),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::kick::testkit;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A Twitch that answers requests by what they are, with a count of each.
    async fn twitch(refresh: (u16, &'static str), valid: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    let line = text.lines().next().unwrap_or("").to_string();
                    log.lock().unwrap().push(format!("{line} | {}", text.split("\r\n\r\n").nth(1).unwrap_or("")));
                    let (status, body) = if line.starts_with("POST /oauth2/token") {
                        (refresh.0, refresh.1.to_string())
                    } else if line.starts_with("GET /oauth2/validate") {
                        if valid {
                            (200, r#"{"client_id":"c","login":"someone","scopes":["chat:read","chat:edit"],"user_id":"42","expires_in":10000}"#.to_string())
                        } else {
                            (401, r#"{"message":"invalid access token"}"#.to_string())
                        }
                    } else {
                        (404, "{}".to_string())
                    };
                    let reply = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        (root, seen)
    }

    const NEW: &str = r#"{"access_token":"new-acc","refresh_token":"new-ref","expires_in":14000,"scope":["chat:read"],"token_type":"bearer"}"#;

    fn signed_in(state: &AppState, expires_in: i64) {
        state
            .accounts
            .add_twitch(TwitchAccountConfig {
                login: "someone".into(),
                user_id: "42".into(),
                access_token: "old-acc".into(),
                refresh_token: "old-ref".into(),
                expires_at: chrono::Utc::now().timestamp() + expires_in,
                ..Default::default()
            })
            .unwrap();
    }

    #[tokio::test]
    async fn a_token_with_time_left_is_checked_and_left_alone() {
        let state = testkit::simulated_daemon("twitch-keep-good");
        signed_in(&state, 10_000);
        let (root, seen) = twitch((500, "{}"), true).await;
        let kept = keep_good(&state, "twitch:someone", &root).await.unwrap();
        assert!(matches!(kept, Kept::Good(_)));
        assert_eq!(state.accounts.get_twitch("twitch:someone").unwrap().access_token, "old-acc");
        assert!(seen.lock().unwrap().iter().all(|l| !l.contains("/oauth2/token")), "no renewal when none is due");
    }

    #[tokio::test]
    async fn a_token_that_is_nearly_out_is_renewed_and_the_new_pair_is_kept() {
        let state = testkit::simulated_daemon("twitch-renew");
        signed_in(&state, 100);
        let (root, seen) = twitch((200, NEW), true).await;
        let kept = keep_good(&state, "twitch:someone", &root).await.unwrap();
        assert!(matches!(kept, Kept::Good(_)));
        let saved = state.accounts.get_twitch("twitch:someone").unwrap();
        assert_eq!((saved.access_token.as_str(), saved.refresh_token.as_str()), ("new-acc", "new-ref"));
        assert!(saved.expires_at > chrono::Utc::now().timestamp() + 13_000);
        assert!(seen.lock().unwrap().iter().any(|l| l.contains("refresh_token=old-ref")));
    }

    #[tokio::test]
    async fn a_token_twitch_has_ended_is_renewed_before_its_time_and_a_dead_refresh_means_sign_in_again() {
        let state = testkit::simulated_daemon("twitch-revoked");
        signed_in(&state, 10_000);
        // Not due by the clock, but Twitch will not have it: renewed, and the renewal is refused too.
        let (root, _) = twitch((400, r#"{"status":400,"message":"Invalid refresh token"}"#), false).await;
        match keep_good(&state, "twitch:someone", &root).await.unwrap() {
            Kept::SignInAgain(why) => assert_eq!(why, "Invalid refresh token"),
            other => panic!("{other:?}"),
        }
        // The account is kept: it is the sign-in that has to be redone, not the account.
        assert!(state.accounts.get_twitch("twitch:someone").is_some());
    }

    #[tokio::test]
    async fn twitch_being_unreachable_is_an_error_to_retry_and_not_a_verdict() {
        let state = testkit::simulated_daemon("twitch-down");
        signed_in(&state, 100);
        assert!(keep_good(&state, "twitch:someone", "http://127.0.0.1:9").await.is_err());
        assert_eq!(state.accounts.get_twitch("twitch:someone").unwrap().refresh_token, "old-ref", "nothing was spent");
    }

    #[tokio::test]
    async fn an_account_that_was_removed_is_not_kept() {
        let state = testkit::simulated_daemon("twitch-gone");
        assert!(matches!(keep_good(&state, "twitch:nobody", "http://127.0.0.1:9").await.unwrap(), Kept::SignInAgain(_)));
    }

    // -----------------------------------------------------------------------
    // The chat connection, against a Twitch that is a websocket in a test
    // -----------------------------------------------------------------------

    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as Ws;

    /// What a fake Twitch is told to do, and what it was sent.
    #[derive(Default)]
    struct Fake {
        /// Channels that exist: joining one is answered with a room state and a message.
        exists: Vec<&'static str>,
        /// Lines to send as soon as the greeting is done, ahead of anything.
        after_welcome: Vec<String>,
        /// Every line the client sent.
        got: Arc<Mutex<Vec<String>>>,
        /// Sends RECONNECT after the first join.
        reconnect: bool,
        /// Refuses the login.
        refuse: bool,
    }

    async fn fake_twitch(fake: Fake) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut greeted = 0;
            while let Some(Ok(frame)) = ws.next().await {
                let Ws::Text(text) = frame else { continue };
                for line in text.split("\r\n").filter(|l| !l.is_empty()) {
                    fake.got.lock().unwrap().push(line.to_string());
                    if line.starts_with("NICK") {
                        greeted += 1;
                        if fake.refuse {
                            let _ = ws.send(Ws::Text(":tmi.twitch.tv NOTICE * :Login authentication failed\r\n".into())).await;
                            continue;
                        }
                        let _ = ws.send(Ws::Text(":tmi.twitch.tv 001 me :Welcome, GLHF!\r\n".into())).await;
                        let _ = ws.send(Ws::Text("@color=#8A2BE2;display-name=Someone;user-id=42 :tmi.twitch.tv GLOBALUSERSTATE\r\n".into())).await;
                        for l in &fake.after_welcome {
                            let _ = ws.send(Ws::Text(format!("{l}\r\n"))).await;
                        }
                    }
                    if let Some(channel) = line.strip_prefix("JOIN #") {
                        if fake.exists.contains(&channel) {
                            let _ = ws.send(Ws::Text(format!("@emote-only=0;followers-only=-1;r9k=0;room-id=100;slow=0;subs-only=1 :tmi.twitch.tv ROOMSTATE #{channel}\r\n"))).await;
                            let _ = ws.send(Ws::Text(format!("@badge-info=;badges=moderator/1;color=#8A2BE2;display-name=Someone;mod=1 :tmi.twitch.tv USERSTATE #{channel}\r\n"))).await;
                            let _ = ws.send(Ws::Text(format!("@display-name=Fan;id=m1;room-id=100;tmi-sent-ts=1791949381404;user-id=7 :fan!fan@fan.tmi.twitch.tv PRIVMSG #{channel} :hello chat\r\n"))).await;
                            if fake.reconnect {
                                let _ = ws.send(Ws::Text(":tmi.twitch.tv RECONNECT\r\n".into())).await;
                            }
                        }
                    }
                    if line.starts_with("PRIVMSG") {
                        // Twitch answers a sent message with the sender's state, never with the message.
                        let _ = ws.send(Ws::Text("@badge-info=;badges=moderator/1;color=#8A2BE2;display-name=Someone;mod=1 :tmi.twitch.tv USERSTATE #xqc\r\n".into())).await;
                    }
                }
            }
            let _ = greeted;
        });
        url
    }

    fn quick() -> Timing {
        Timing { join_every: Duration::from_millis(20), join_patience: Duration::from_millis(400), poll_every: Duration::from_secs(3600), watch_streams: false }
    }

    fn anonymous(state: &AppState) {
        state.accounts.add_twitch(TwitchAccountConfig { anonymous: true, ..Default::default() }).unwrap();
    }

    fn signed_in_chat(state: &AppState) {
        state
            .accounts
            .add_twitch(TwitchAccountConfig { login: "someone".into(), user_id: "42".into(), access_token: "tok".into(), refresh_token: "r".into(), expires_at: chrono::Utc::now().timestamp() + 10_000, ..Default::default() })
            .unwrap();
    }

    async fn join(tx: &mpsc::UnboundedSender<Command>, channel: &str) -> std::result::Result<(), String> {
        let (reply, answer) = oneshot::channel();
        tx.send(Command::Join(channel.into(), Some(reply))).unwrap();
        tokio::time::timeout(Duration::from_secs(5), answer).await.expect("an answer").expect("a reply")
    }

    async fn say_in(tx: &mpsc::UnboundedSender<Command>, channel: &str, text: &str, reply_to: Option<&str>) -> std::result::Result<(), String> {
        let (respond, answer) = oneshot::channel();
        tx.send(Command::Say { channel: channel.into(), text: text.into(), reply_to: reply_to.map(str::to_string), respond }).unwrap();
        tokio::time::timeout(Duration::from_secs(5), answer).await.expect("an answer").expect("a reply")
    }

    #[tokio::test]
    async fn an_anonymous_reader_joins_a_channel_and_reads_it() {
        let state = testkit::simulated_daemon("twitch-session-read");
        anonymous(&state);
        let got = Arc::new(Mutex::new(Vec::new()));
        let url = fake_twitch(Fake { exists: vec!["xqc"], got: got.clone(), ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:~anonymous");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });

        join(&tx, "XQC").await.expect("a channel that exists");
        // Its conversation exists, it said hello, and the room's modes are in its header.
        for _ in 0..50 {
            if !state.store.get_backlog("twitch:~anonymous|xqc", 0, 10).unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let log = state.store.get_backlog("twitch:~anonymous|xqc", 0, 10).unwrap();
        assert_eq!((log[0].from.as_str(), log[0].body.as_str()), ("Fan", "hello chat"));
        assert_eq!(state.runtime.get_buffer("twitch:~anonymous|xqc").unwrap().channel_modes.as_deref(), Some("subscribers only"));
        // It is remembered, so it is open again tomorrow, and the greeting was anonymous and in order.
        assert_eq!(state.accounts.get_twitch("twitch:~anonymous").unwrap().channels, vec!["xqc"]);
        let sent = got.lock().unwrap().clone();
        assert_eq!(sent[0], "CAP REQ :twitch.tv/tags twitch.tv/commands");
        assert!(sent[2].starts_with("NICK justinfan"), "{sent:?}");
        assert!(sent.iter().any(|l| l == "JOIN #xqc"));
        // An anonymous reader cannot talk, and is told what to do.
        let refused = say_in(&tx, "xqc", "hi", None).await.unwrap_err();
        assert!(refused.contains("Sign in"), "{refused}");
        // Closing the channel parts it and forgets it.
        tx.send(Command::Part("xqc".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(got.lock().unwrap().iter().any(|l| l == "PART #xqc"));
        assert!(state.accounts.get_twitch("twitch:~anonymous").unwrap().channels.is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn a_channel_twitch_never_answers_for_is_said_not_to_exist_and_is_not_kept() {
        let state = testkit::simulated_daemon("twitch-session-absent");
        anonymous(&state);
        let url = fake_twitch(Fake { exists: vec![], ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:~anonymous");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });
        let e = join(&tx, "nosuchchannel").await.unwrap_err();
        assert!(e.contains("no channel called nosuchchannel"), "{e}");
        assert!(state.runtime.get_buffer("twitch:~anonymous|nosuchchannel").is_none(), "no empty conversation is left behind");
        assert!(state.accounts.get_twitch("twitch:~anonymous").unwrap().channels.is_empty());
        // And what is not a login at all is refused at once.
        assert!(join(&tx, "not a channel!").await.unwrap_err().contains("cannot be a Twitch channel"));
        task.abort();
    }

    #[test]
    fn what_a_reward_unlocked_is_listed_with_the_channels_own_emotes() {
        use crate::backend::twitch::helix::UserEmote;
        let e = |owner: &str, id: &str| UserEmote { owner: owner.into(), id: id.into(), name: id.into(), url: String::new(), animated: false };
        let channels = vec![e("71", "a"), e("71", "b"), e("71", "c")];
        let mine = vec![e("twitch", "25"), e("71", "a"), e("twitch", "b_BW"), e("9", "z"), e("71", "d")];
        let (usable, locked, other) = split_channel("71", &channels, &mine);
        let names = |v: &[&UserEmote]| v.iter().map(|e| e.id.clone()).collect::<Vec<_>>();
        assert_eq!(names(&usable), ["a", "b_BW", "d"], "what the account has first, a changed one and one the channel owns with them");
        assert_eq!(names(&locked), ["b", "c"]);
        assert_eq!(names(&other), ["25", "z"]);
        // With the channel's list unavailable nothing is claimed for it.
        assert_eq!(split_channel("71", &[], &mine).2.len(), 5);
    }

    #[tokio::test]
    async fn a_signed_in_account_sends_a_message_and_sees_it_as_its_own() {
        let state = testkit::simulated_daemon("twitch-session-say");
        signed_in_chat(&state);
        let got = Arc::new(Mutex::new(Vec::new()));
        let url = fake_twitch(Fake { exists: vec!["xqc"], got: got.clone(), ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });
        join(&tx, "xqc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        say_in(&tx, "xqc", "hello\nthere", None).await.unwrap();
        say_in(&tx, "xqc", "/me waves", None).await.unwrap();
        // A reply to what Fan said: Twitch's tag, and the name in front as its own clients write it.
        say_in(&tx, "xqc", "same", Some("m1")).await.unwrap();
        // An emote picked from the picker leaves as its word and is drawn in our own line as the picture it is.
        say_in(&tx, "xqc", "[twitch:emote:9:Pog] nice", None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let sent = got.lock().unwrap().clone();
        assert!(sent.iter().any(|l| l == "PASS oauth:tok"), "{sent:?}");
        assert!(sent.iter().any(|l| l == "NICK someone"));
        assert!(sent.iter().any(|l| l == "PRIVMSG #xqc :hello there"), "a line break is a space: {sent:?}");
        assert!(sent.iter().any(|l| l == "PRIVMSG #xqc :/me waves"));
        assert!(sent.iter().any(|l| l == "@reply-parent-msg-id=m1 PRIVMSG #xqc :@fan same"), "{sent:?}");
        assert!(sent.iter().any(|l| l == "PRIVMSG #xqc :Pog nice"), "{sent:?}");

        // Shown as sent: under the name Twitch writes it, in our colour, with the badge we were just told we have.
        let log = state.store.get_backlog("twitch:someone|xqc", 0, 20).unwrap();
        let mine: Vec<_> = log.iter().filter(|m| m.is_own).collect();
        assert_eq!(mine.len(), 4);
        assert_eq!(mine[3].body, "[twitch:emote:9:Pog] nice", "our own line keeps the picture");
        assert_eq!((mine[0].from.as_str(), mine[0].body.as_str(), mine[0].sender_color.as_deref()), ("Someone", "hello there", Some("#8A2BE2")));
        assert!(mine[0].badges.iter().any(|b| b.kind == "moderator"));
        assert!(mine[1].is_action && mine[1].body == "waves");
        let reply = mine[2].reply_to.clone().expect("a reply");
        assert_eq!((reply.id.as_str(), reply.from.as_str(), reply.body.as_str()), ("m1", "Fan", "hello chat"));
        task.abort();
    }

    #[tokio::test]
    async fn what_twitch_would_refuse_is_refused_here_in_words() {
        let state = testkit::simulated_daemon("twitch-session-refuse");
        signed_in_chat(&state);
        let url = fake_twitch(Fake { exists: vec!["xqc"], ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });
        join(&tx, "xqc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(say_in(&tx, "xqc", "   ", None).await.unwrap_err().contains("nothing to send"));
        assert!(say_in(&tx, "xqc", &"x".repeat(501), None).await.unwrap_err().contains("at most 500"));
        assert!(say_in(&tx, "other", "hi", None).await.unwrap_err().contains("not joined"));
        // The twenty-first message inside thirty seconds waits - unless we moderate, which the fake said we do.
        for i in 0..21 {
            say_in(&tx, "xqc", &format!("m{i}"), None).await.unwrap();
        }
        task.abort();
    }

    #[tokio::test]
    async fn an_ordinary_account_is_told_to_wait_after_twenty_messages() {
        let state = testkit::simulated_daemon("twitch-session-limit");
        signed_in_chat(&state);
        // No USERSTATE says moderator here.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while let Some(Ok(Ws::Text(text))) = ws.next().await {
                for line in text.split("\r\n") {
                    if line.starts_with("NICK") {
                        let _ = ws.send(Ws::Text(":tmi.twitch.tv 001 me :Welcome\r\n".into())).await;
                    }
                    if let Some(c) = line.strip_prefix("JOIN #") {
                        let _ = ws.send(Ws::Text(format!("@room-id=1 :tmi.twitch.tv ROOMSTATE #{c}\r\n"))).await;
                    }
                }
            }
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });
        join(&tx, "xqc").await.unwrap();
        for i in 0..SEND_LIMIT {
            say_in(&tx, "xqc", &format!("m{i}"), None).await.unwrap();
        }
        let e = say_in(&tx, "xqc", "one too many", None).await.unwrap_err();
        assert!(e.contains("20 messages in 30 seconds"), "{e}");
        task.abort();
    }

    #[tokio::test]
    async fn twitch_saying_reconnect_ends_the_session_cleanly_and_a_refused_login_is_an_error() {
        let state = testkit::simulated_daemon("twitch-session-reconnect");
        anonymous(&state);
        let url = fake_twitch(Fake { exists: vec!["xqc"], reconnect: true, ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:~anonymous");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });
        let _ = join(&tx, "xqc").await;
        let ended = tokio::time::timeout(Duration::from_secs(5), task).await.expect("it ends").unwrap();
        assert!(ended.is_ok(), "RECONNECT is not a failure");

        let state = testkit::simulated_daemon("twitch-session-refused");
        signed_in_chat(&state);
        let url = fake_twitch(Fake { refuse: true, ..Default::default() }).await;
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let e = session(&state, "twitch:someone", &mut rx, &url, "http://127.0.0.1:9", quick()).await.unwrap_err();
        assert!(format!("{e}").contains("authentication failed"), "{e}");
    }

    #[test]
    fn what_people_type_for_a_channel_is_read_as_a_login() {
        for (typed, login) in [("xqc", "xqc"), ("#XQC", "xqc"), ("@Xqc", "xqc"), ("https://www.twitch.tv/xqc", "xqc"), ("twitch.tv/xqc?sr=a", "xqc"), ("  some_one  ", "some_one")] {
            assert_eq!(normalise_login(typed).as_deref(), Some(login), "{typed}");
        }
        for typed in ["", "   ", "has space", "bang!", "a".repeat(26).as_str(), "twitch.tv/"] {
            assert_eq!(normalise_login(typed), None, "{typed}");
        }
    }

    #[tokio::test]
    async fn a_reply_to_a_message_that_is_not_stored_still_names_it_to_twitch() {
        let state = testkit::simulated_daemon("twitch-session-reply-unstored");
        signed_in_chat(&state);
        let got = Arc::new(Mutex::new(Vec::new()));
        let url = fake_twitch(Fake { exists: vec!["xqc"], got: got.clone(), ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });
        join(&tx, "xqc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The first message of a thread, older than the scrollback: nothing to quote, everything to name.
        say_in(&tx, "xqc", "answering the root", Some("root-from-long-ago")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(got.lock().unwrap().iter().any(|l| l == "@reply-parent-msg-id=root-from-long-ago PRIVMSG #xqc :answering the root"));
        task.abort();
    }

    /// A Helix that answers a message by what it says, and remembers what it was told.
    async fn fake_helix(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut got = 0;
                    loop {
                        let n = sock.read(&mut buf[got..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got += n;
                        let text = String::from_utf8_lossy(&buf[..got]).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end].lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                            if got >= end + 4 + length {
                                break;
                            }
                        }
                    }
                    log.lock().unwrap().push(String::from_utf8_lossy(&buf[..got]).to_string());
                    let reply = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        (root, seen)
    }

    fn signed_in_with_helix(state: &AppState) {
        state
            .accounts
            .add_twitch(TwitchAccountConfig {
                login: "someone".into(),
                user_id: "42".into(),
                access_token: "tok".into(),
                refresh_token: "r".into(),
                expires_at: chrono::Utc::now().timestamp() + 10_000,
                scopes: vec!["chat:read".into(), "chat:edit".into(), "user:write:chat".into()],
                ..Default::default()
            })
            .unwrap();
    }

    #[tokio::test]
    async fn an_account_that_may_uses_helix_and_the_message_is_shown_under_the_id_twitch_gave_it() {
        let state = testkit::simulated_daemon("twitch-session-helix");
        signed_in_with_helix(&state);
        let got = Arc::new(Mutex::new(Vec::new()));
        let url = fake_twitch(Fake { exists: vec!["xqc"], got: got.clone(), ..Default::default() }).await;
        let (helix, asked) = fake_helix(200, r#"{"data":[{"message_id":"from-helix","is_sent":true}]}"#).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, &helix, quick()).await });
        join(&tx, "xqc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        say_in(&tx, "xqc", "by the official way", None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Helix heard it, with the room's number from the room state and our own id; IRC did not.
        let request = asked.lock().unwrap()[0].clone();
        assert!(request.contains(r#""broadcaster_id":"100""#) && request.contains(r#""sender_id":"42""#) && request.contains("by the official way"), "{request}");
        assert!(!got.lock().unwrap().iter().any(|l| l.starts_with("PRIVMSG")));
        let log = state.store.get_backlog("twitch:someone|xqc", 0, 20).unwrap();
        let mine = log.iter().find(|m| m.is_own).expect("shown as sent");
        assert_eq!((mine.id.as_str(), mine.body.as_str()), ("from-helix", "by the official way"));
        task.abort();
    }

    #[tokio::test]
    async fn a_message_twitch_drops_is_an_error_with_its_reason_and_is_not_shown() {
        let state = testkit::simulated_daemon("twitch-session-helix-drop");
        signed_in_with_helix(&state);
        let url = fake_twitch(Fake { exists: vec!["xqc"], ..Default::default() }).await;
        let (helix, _) = fake_helix(200, r#"{"data":[{"message_id":"","is_sent":false,"drop_reason":{"code":"msg_duplicate","message":"Your message was not sent because it is identical to the previous one."}}]}"#).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, &helix, quick()).await });
        join(&tx, "xqc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let e = say_in(&tx, "xqc", "again", None).await.unwrap_err();
        assert!(e.contains("identical to the previous one"), "{e}");
        assert!(!state.store.get_backlog("twitch:someone|xqc", 0, 20).unwrap().iter().any(|m| m.is_own));
        task.abort();
    }

    #[tokio::test]
    async fn when_helix_cannot_be_reached_the_message_goes_by_irc_instead() {
        let state = testkit::simulated_daemon("twitch-session-helix-fallback");
        signed_in_with_helix(&state);
        let got = Arc::new(Mutex::new(Vec::new()));
        let url = fake_twitch(Fake { exists: vec!["xqc"], got: got.clone(), ..Default::default() }).await;
        // A 401: Helix will not take this token for a message, which is no verdict on the message.
        let (helix, _) = fake_helix(401, r#"{"message":"Missing scope: user:write:chat"}"#).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, &helix, quick()).await });
        join(&tx, "xqc").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        say_in(&tx, "xqc", "the old way", None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(got.lock().unwrap().iter().any(|l| l == "PRIVMSG #xqc :the old way"));
        assert!(state.store.get_backlog("twitch:someone|xqc", 0, 20).unwrap().iter().any(|m| m.is_own && m.body == "the old way"));
        task.abort();
    }

    #[tokio::test]
    async fn the_first_time_a_signed_in_account_connects_the_channels_it_follows_are_listed_idle_and_only_autojoin_joins() {
        let state = testkit::simulated_daemon("twitch-follows-open");
        state
            .accounts
            .add_twitch(TwitchAccountConfig {
                login: "someone".into(),
                user_id: "42".into(),
                access_token: "tok".into(),
                refresh_token: "r".into(),
                expires_at: chrono::Utc::now().timestamp() + 10_000,
                scopes: vec!["chat:read".into(), "user:read:follows".into()],
                channels: vec!["already".into()],
                autojoin_channels: vec!["already".into()],
                ..Default::default()
            })
            .unwrap();
        let (helix, seen) = fake_helix(200, r#"{"data":[{"broadcaster_login":"Alpha"},{"broadcaster_login":"beta"},{"broadcaster_login":"already"}]}"#).await;
        let got = Arc::new(Mutex::new(Vec::new()));
        let url = fake_twitch(Fake { exists: vec!["alpha", "beta", "already"], got: got.clone(), ..Default::default() }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (s, id) = (state.clone(), "twitch:someone");
        let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, &helix, quick()).await });
        for _ in 0..100 {
            if state.runtime.get_buffer("twitch:someone|beta").is_some()
                && state.runtime.channel_state_of("twitch:someone|already") == Some(crate::model::ChannelState::Connected)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Only the autojoined channel joined over IRC; follows are listed as Idle.
        let joined: Vec<String> = got.lock().unwrap().iter().filter_map(|l| l.strip_prefix("JOIN #").map(str::to_string)).collect();
        assert_eq!(joined, vec!["already"], "only autojoin channel connects on startup");
        assert_eq!(state.runtime.channel_state_of("twitch:someone|alpha"), Some(crate::model::ChannelState::Idle));
        assert_eq!(state.runtime.channel_state_of("twitch:someone|beta"), Some(crate::model::ChannelState::Idle));
        let requests = seen.lock().unwrap().clone();
        assert!(requests.iter().any(|r| r.contains("streams/followed")) && requests.iter().any(|r| r.contains("channels/followed")), "{requests:?}");
        assert!(state.accounts.get_twitch("twitch:someone").unwrap().followed_synced);

        // Connecting an idle channel on demand joins it, then GoIdle parts it while keeping its buffer.
        let (reply, answer) = oneshot::channel();
        tx.send(Command::Connect("alpha".into(), Some(reply))).unwrap();
        tokio::time::timeout(Duration::from_secs(5), answer).await.unwrap().unwrap().unwrap();
        assert_eq!(state.runtime.channel_state_of("twitch:someone|alpha"), Some(crate::model::ChannelState::Connected));
        tx.send(Command::GoIdle("alpha".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(got.lock().unwrap().iter().any(|l| l == "PART #alpha"));
        assert_eq!(state.runtime.channel_state_of("twitch:someone|alpha"), Some(crate::model::ChannelState::Idle));
        assert!(state.runtime.get_buffer("twitch:someone|alpha").is_some(), "idle channel stays in the list");
        task.abort();

        // Turning autojoin-all ON connects all saved channels on the next connection without re-reading follows.
        state.accounts.set_channel_prefs(None, Some(true)).unwrap();
        let (helix2, seen2) = fake_helix(200, r#"{"data":[{"broadcaster_login":"gamma"}]}"#).await;
        let got2 = Arc::new(Mutex::new(Vec::new()));
        let url2 = fake_twitch(Fake { exists: vec!["gamma", "already", "alpha", "beta"], got: got2.clone(), ..Default::default() }).await;
        let (_tx2, mut rx2) = mpsc::unbounded_channel();
        let (s2, id2) = (state.clone(), "twitch:someone");
        let task2 = tokio::spawn(async move { session(&s2, id2, &mut rx2, &url2, &helix2, quick()).await });
        for _ in 0..100 {
            if got2.lock().unwrap().iter().filter(|l| l.starts_with("JOIN #")).count() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        task2.abort();
        let joined2: Vec<String> = got2.lock().unwrap().iter().filter_map(|l| l.strip_prefix("JOIN #").map(str::to_string)).collect();
        assert_eq!(joined2, vec!["already", "alpha", "beta"]);
        assert!(!got2.lock().unwrap().iter().any(|l| l == "JOIN #gamma"));
        assert!(seen2.lock().unwrap().is_empty(), "the follows are not read again");
    }

    #[test]
    fn sending_in_an_idle_twitch_channel_connects_first_then_sends_once() {
        testkit::on_the_daemons_runtime(async {
            let state = testkit::simulated_daemon("twitch-send-on-idle");
            state
                .accounts
                .add_twitch(TwitchAccountConfig {
                    login: "someone".into(),
                    user_id: "42".into(),
                    access_token: "tok".into(),
                    refresh_token: "r".into(),
                    expires_at: chrono::Utc::now().timestamp() + 10_000,
                    channels: vec!["xqc".into()],
                    followed_synced: true,
                    ..Default::default()
                })
                .unwrap();
            let got = Arc::new(Mutex::new(Vec::new()));
            let url = fake_twitch(Fake { exists: vec!["xqc"], got: got.clone(), ..Default::default() }).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            state.runtime.set_twitch_sender("twitch:someone", tx);
            let (s, id) = (state.clone(), "twitch:someone");
            let task = tokio::spawn(async move { session(&s, id, &mut rx, &url, "http://127.0.0.1:9", quick()).await });

            // Wait for welcome; xqc must start Idle without sending JOIN.
            for _ in 0..100 {
                if state.runtime.get_buffer("twitch:someone|xqc").is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(state.runtime.channel_state_of("twitch:someone|xqc"), Some(crate::model::ChannelState::Idle));
            assert!(!got.lock().unwrap().iter().any(|l| l == "JOIN #xqc"));

            // Sending via sendMessage connects first, then sends once.
            let subs: crate::rpc::Subscriptions = Default::default();
            let (_, err) = crate::rpc::methods::dispatch(
                &state,
                "sendMessage",
                &serde_json::json!({ "bufferId": "twitch:someone|xqc", "body": "hello from idle" }),
                &subs,
            )
            .await;
            assert!(err.is_none(), "sendMessage failed: {err:?}");
            for _ in 0..100 {
                if got.lock().unwrap().iter().any(|l| l == "PRIVMSG #xqc :hello from idle") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let sent = got.lock().unwrap().clone();
            assert_eq!(sent.iter().filter(|l| l.as_str() == "JOIN #xqc").count(), 1);
            assert_eq!(sent.iter().filter(|l| l.as_str() == "PRIVMSG #xqc :hello from idle").count(), 1);
            assert_eq!(state.runtime.channel_state_of("twitch:someone|xqc"), Some(crate::model::ChannelState::Connected));
            task.abort();
        });
    }

    #[test]
    fn a_whisper_is_sent_without_joining_a_channel_named_after_the_person() {
        testkit::on_the_daemons_runtime(async {
            let state = testkit::simulated_daemon("twitch-whisper");
            let (tx, mut rx) = mpsc::unbounded_channel();
            state.runtime.set_twitch_sender("twitch:someone", tx);
            let whispers = state.runtime.ensure_buffer(&state, "twitch:someone", "@wren", "dm");
            let twitch = tokio::spawn(async move {
                match rx.recv().await {
                    Some(Command::Act { action: crate::backend::twitch::moderation::Action::Whisper { to, text }, respond, .. }) => {
                        let _ = respond.send(Ok(String::new()));
                        Some((to, text))
                    }
                    // Anything else, such as joining `@wren`, is not a whisper.
                    _ => None,
                }
            });
            let subs: crate::rpc::Subscriptions = Default::default();
            let params = serde_json::json!({ "bufferId": whispers.id, "body": "psst" });
            let (_, err) = crate::rpc::methods::dispatch(&state, "sendMessage", &params, &subs).await;
            assert_eq!(err, None);
            assert_eq!(twitch.await.unwrap(), Some(("wren".to_string(), "psst".to_string())));
        });
    }
}
