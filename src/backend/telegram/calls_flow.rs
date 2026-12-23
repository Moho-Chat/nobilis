//! One-to-one calls with Telegram: placing one, being called, picking up, hanging up. The call itself (keys,
//! encryption, stages) is `calls`; the media is WebRTC in the window.
//!
//! # For a window
//!
//! One RPC method, `telegramCall`, whose `op` is:
//!
//! - `info` `{bufferId}` - `{available, video, private}`: whether this person may be called at all (`private`: their
//!   privacy settings refuse calls), whether with video.
//! - `start` `{bufferId, video}` - calls the person the conversation is with. Answers the call (below).
//! - `answer` `{accountId, callId}` - picks up. The window that asked holds the media.
//! - `hangup` `{accountId, callId, reason?}` - ends it, turns it down, or gives up. `reason` "disconnect" is for a
//!   connection that failed; otherwise the stage says what it means.
//! - `signal` `{accountId, callId, message}` - something the window's WebRTC says to the other app, as plain JSON.
//! - `connected` `{accountId, callId}` - the media is up: the call's length is counted from here.
//! - `rate` `{accountId, callId, rating, comment}` - 1 to 5, when Telegram asked (`needsRating`).
//! - `current` `{accountId}` - the call as it is, or null: for a window that has just opened.
//!
//! and one event, `telegramCall`, with `accountId` and a `kind`:
//!
//! - `state` - `call`: `{id, userId, name, avatarUrl, bufferId, outgoing, video, state, emojis, p2p, iceServers,
//!   connectedAt, reason, words, duration, needsRating}`. `state` is "requesting" (nothing rings yet), "ringing" (it
//!   rings at the other end), "incoming" (it rings here), "exchanging" (picked up), "active" (connect the media: with
//!   `iceServers`, relayed only unless `p2p`) or "ended", with `reason` ("hangup", "busy", "missed", "disconnect",
//!   "elsewhere") and `words` that say so to a person. `emojis` are the four to compare, from "active" on.
//! - `signal` - `callId` and `message`: what the other app says to the window's WebRTC.
//!
//! The messages in `signal` are Telegram's `InitialSetup`, `NegotiateChannels`, `Candidates` and `MediaState`, whose
//! shapes are in Web A's `src/lib/vibecalls/phone/signalingMessages.ts` (and `lib/telegramcall.ts` here).
//!
//! An account that goes through Tor or a proxy makes no calls (the media could not go through it), and a call to one
//! does not ring: the conversation says somebody called. It is not turned down, so the account's phone rings on.

use super::calls::{self, Call, Do, Exchange, Reason, Stage};
use super::send::{explain, peer_for};
use super::Handle;
use crate::model::Buffer;
use crate::state::AppState;
use grammers_client::{tl, InvocationError};
use grammers_session::types::PeerKind;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::Mutex;

/// A call and who it is with, as the windows are told.
struct Held {
    call: Call,
    name: String,
    avatar: Option<String>,
    buffer_id: Option<String>,
    settings: Settings,
    /// The stage the clock was last started for, and when: each has its own limit.
    clock: (Stage, Instant),
    /// Signaling goes out one packet after the other, by a task of its own.
    out: UnboundedSender<Vec<u8>>,
}

type Slot = Arc<Mutex<Option<Held>>>;

/// How long Telegram lets each stage last, and how its apps frame signaling.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Settings {
    /// For one of the other person's devices to say it has the call.
    receive_ms: u64,
    ring_ms: u64,
    connect_ms: u64,
    sctp: bool,
}

/// Telegram's own defaults, when it cannot be asked.
const DEFAULTS: Settings = Settings { receive_ms: 20_000, ring_ms: 90_000, connect_ms: 30_000, sctp: true };

fn slots() -> &'static std::sync::Mutex<HashMap<String, Slot>> {
    static S: OnceLock<std::sync::Mutex<HashMap<String, Slot>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn slot_of(account_id: &str) -> Slot {
    slots().lock().unwrap_or_else(|e| e.into_inner()).entry(account_id.to_string()).or_default().clone()
}

fn handle_of(state: &AppState, account_id: &str) -> Result<Handle, String> {
    state.runtime.telegram_handle(account_id).ok_or_else(|| "that Telegram account is not connected".to_string())
}

/// Milliseconds on a clock that only goes forward, for what is sent again.
fn ticks() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Telegram's refusal about a call, in words a person can act on.
fn explain_call(error: &InvocationError, name: &str) -> String {
    match error {
        InvocationError::Rpc(r) => match r.name.as_str() {
            "USER_PRIVACY_RESTRICTED" => format!("{name}'s privacy settings do not let you call them"),
            "USER_IS_BLOCKED" => format!("{name} has blocked you, so you cannot call them"),
            "PARTICIPANT_VERSION_OUTDATED" => format!("{name}'s Telegram app is too old to take a call"),
            "PARTICIPANT_CALL_FAILED" => format!("Telegram could not reach {name}"),
            "USER_ID_INVALID" | "INPUT_USER_DEACTIVATED" => format!("{name} cannot be called"),
            "CALL_ALREADY_ACCEPTED" => "Another of your devices picked up already".to_string(),
            "CALL_ALREADY_DECLINED" | "CALL_PEER_INVALID" | "CALL_ALREADY_DISCARDED" => "That call is over".to_string(),
            "CALL_OCCUPY_FAILED" => "Telegram could not set up the call: try again".to_string(),
            "CALL_PROTOCOL_FLAGS_INVALID" | "CALL_PROTOCOL_LAYER_INVALID" | "CALL_PROTOCOL_COMPAT_LAYER_INVALID" => format!("{name}'s Telegram app cannot hold a call with moho"),
            _ => explain(error),
        },
        _ => explain(error),
    }
}

fn snapshot(held: &Held) -> Value {
    let c = &held.call;
    json!({
        "id": c.id.to_string(),
        "userId": c.user_id.to_string(),
        "name": held.name,
        "avatarUrl": held.avatar,
        "bufferId": held.buffer_id,
        "outgoing": c.outgoing,
        "video": c.video,
        "state": c.stage.word(),
        "emojis": c.emojis,
        "p2p": c.p2p,
        "iceServers": c.servers,
        "connectedAt": c.connected_at,
        "reason": c.reason.map(Reason::word),
        "words": c.words,
        "duration": c.duration,
        "needsRating": c.needs_rating,
    })
}

fn show(state: &AppState, account_id: &str, held: &Held) {
    tracing::info!("telegram[{account_id}]: call {} is {}{}", held.call.id, held.call.stage.word(), held.call.reason.map(|r| format!(" ({})", r.word())).unwrap_or_default());
    state.events.emit("telegramCall", json!({ "accountId": account_id, "kind": "state", "call": snapshot(held) }));
}

/// Telegram's prime, generator and some of its randomness, checked where they are used (`Exchange`).
async fn dh_config(handle: &Handle) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    match handle.client.invoke(&tl::functions::messages::GetDhConfig { version: 0, random_length: 256 }).await.map_err(|e| explain(&e))? {
        tl::enums::messages::DhConfig::Config(c) => Ok((c.g, c.p, c.random)),
        tl::enums::messages::DhConfig::NotModified(_) => Err("Telegram did not send its key-exchange numbers".to_string()),
    }
}

/// Asked of Telegram once per account and kept.
async fn settings(handle: &Handle, account_id: &str) -> Settings {
    static KNOWN: OnceLock<std::sync::Mutex<HashMap<String, Settings>>> = OnceLock::new();
    let known = KNOWN.get_or_init(Default::default);
    if let Some(s) = known.lock().unwrap_or_else(|e| e.into_inner()).get(account_id) {
        return *s;
    }
    let (config, framing) = tokio::join!(handle.client.invoke(&tl::functions::help::GetConfig {}), handle.client.invoke(&tl::functions::phone::GetCallConfig {}));
    let (Ok(tl::enums::Config::Config(config)), Ok(framing)) = (config, framing) else { return DEFAULTS };
    let ms = |n: i32, or: u64| u64::try_from(n).ok().filter(|n| *n > 0).unwrap_or(or);
    let s = Settings {
        receive_ms: ms(config.call_receive_timeout_ms, DEFAULTS.receive_ms),
        ring_ms: ms(config.call_ring_timeout_ms, DEFAULTS.ring_ms),
        connect_ms: ms(config.call_connect_timeout_ms, DEFAULTS.connect_ms),
        sctp: calls::uses_sctp(&framing).unwrap_or(true),
    };
    known.lock().unwrap_or_else(|e| e.into_inner()).insert(account_id.to_string(), s);
    s
}

/// Tells Telegram the call is over. That it knows already is as good.
async fn discard(handle: &Handle, call: &Call, reason: Reason) {
    let duration = call.connected_at.map(|t| (now() - t).max(0) as i32).unwrap_or(0);
    let done = handle.client.invoke(&tl::functions::phone::DiscardCall { video: call.video, peer: call.input(), duration, reason: reason.tl(), connection_id: 0 }).await;
    if let Err(e) = done {
        tracing::info!("telegram: ending call {}: {}", call.id, explain(&e));
    }
}

/// Does what the call asks for, and what that leads to.
async fn perform(state: &AppState, account_id: &str, handle: &Handle, held: &mut Held, todo: Vec<Do>) {
    let mut queue: VecDeque<Do> = todo.into();
    while let Some(next) = queue.pop_front() {
        match next {
            Do::Show => show(state, account_id, held),
            Do::Send(data) => {
                let _ = held.out.send(data);
            }
            Do::Message(message) => state.events.emit("telegramCall", json!({ "accountId": account_id, "kind": "signal", "callId": held.call.id.to_string(), "message": message })),
            Do::Discard(reason) => discard(handle, &held.call, reason).await,
            Do::Confirm { g_a, fingerprint } => {
                let done = handle.client.invoke(&tl::functions::phone::ConfirmCall { peer: held.call.input(), g_a, key_fingerprint: fingerprint, protocol: calls::protocol() }).await;
                match done {
                    Ok(tl::enums::phone::PhoneCall::Call(now)) => queue.extend(held.call.update(&now.phone_call, ticks())),
                    Err(e) => {
                        let why = explain_call(&e, &held.name);
                        held.call.end(Reason::Disconnect, &why);
                        queue.extend([Do::Discard(Reason::Disconnect), Do::Show]);
                    }
                }
            }
        }
    }
}

/// What a stage's clock running out means, if it has.
fn overdue(call: &Call, settings: &Settings, spent_ms: u64) -> Option<(Reason, &'static str)> {
    match call.stage {
        Stage::Requesting if spent_ms > settings.receive_ms => Some((Reason::Missed, "None of their devices could be reached")),
        Stage::Ringing if spent_ms > settings.ring_ms => Some((Reason::Missed, "Nobody answered")),
        // Left a moment longer than the caller's own clock, which is what should end it.
        Stage::Incoming if spent_ms > settings.ring_ms + 5000 => Some((Reason::Missed, "Missed call")),
        Stage::Exchanging if spent_ms > settings.connect_ms => Some((Reason::Disconnect, "The call could not be connected")),
        Stage::Active if call.connected_at.is_none() && spent_ms > settings.connect_ms => Some((Reason::Disconnect, "The call could not be connected")),
        _ => None,
    }
}

/// Looks after a call until it ends: sends again what was lost, and gives up when a stage has lasted too long.
fn watch(state: &AppState, account_id: &str, slot: Slot, id: i64) {
    let (state, account_id) = (state.clone(), account_id.to_string());
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_millis(500));
        loop {
            every.tick().await;
            let mut guard = slot.lock().await;
            let Some(held) = guard.as_mut().filter(|h| h.call.id == id && !h.call.over()) else { return };
            for d in held.call.again(ticks()) {
                if let Do::Send(data) = d {
                    let _ = held.out.send(data);
                }
            }
            if held.clock.0 != held.call.stage {
                held.clock = (held.call.stage, Instant::now());
            }
            let Some((reason, words)) = overdue(&held.call, &held.settings, held.clock.1.elapsed().as_millis() as u64) else { continue };
            // A call that rang here and was not taken is the caller's to end: ending it from here would stop the
            // account's other devices ringing.
            let tell = held.call.stage != Stage::Incoming;
            held.call.end(reason, words);
            show(&state, &account_id, held);
            if let (true, Ok(handle)) = (tell, handle_of(&state, &account_id)) {
                discard(&handle, &held.call, reason).await;
            }
            return;
        }
    });
}

/// The task that hands Telegram a call's signaling, in order.
fn sender(state: &AppState, account_id: &str, peer: tl::enums::InputPhoneCall) -> UnboundedSender<Vec<u8>> {
    let (tx, mut rx) = unbounded_channel::<Vec<u8>>();
    let (state, account_id) = (state.clone(), account_id.to_string());
    tokio::spawn(async move {
        while let Some(data) = rx.recv().await {
            // The connection may have been made again since the call began.
            let Ok(handle) = handle_of(&state, &account_id) else { continue };
            if let Err(e) = handle.client.invoke(&tl::functions::phone::SendSignalingData { peer: peer.clone(), data }).await {
                tracing::debug!("telegram[{account_id}]: signaling: {}", explain(&e));
            }
        }
    });
    tx
}

const BUSY: &str = "You are in a Telegram call already: hang up first";

/// Whether the person a conversation is with can be called.
pub async fn info(state: &AppState, buffer: &Buffer) -> Result<Value, String> {
    let (handle, peer) = peer_for(state, buffer).await?;
    if peer.id.kind() != PeerKind::User || peer.id.bare_id() == Some(handle.own.user_id) {
        return Ok(json!({ "available": false, "video": false, "private": false }));
    }
    let tl::enums::users::UserFull::Full(full) = handle.client.invoke(&tl::functions::users::GetFullUser { id: peer.into() }).await.map_err(|e| explain(&e))?;
    let tl::enums::UserFull::Full(full) = full.full_user;
    Ok(json!({ "available": full.phone_calls_available, "video": full.video_calls_available, "private": full.phone_calls_private }))
}

/// Calls the person a conversation is with.
pub async fn start(state: &AppState, buffer: &Buffer, video: bool) -> Result<Value, String> {
    let account_id = buffer.account_id.as_str();
    if let Some(why) = crate::net::route::router().call_refusal(account_id) {
        return Err(why);
    }
    let (handle, peer) = peer_for(state, buffer).await?;
    if peer.id.kind() != PeerKind::User {
        return Err("A call is with one person: a group has a voice chat".to_string());
    }
    let slot = slot_of(account_id);
    let mut guard = slot.lock().await;
    if guard.as_ref().is_some_and(|h| !h.call.over()) {
        return Err(BUSY.to_string());
    }
    let settings = settings(&handle, account_id).await;
    let (g, p, random) = dh_config(&handle).await?;
    let exchange = Exchange::calling(&p, g, &random)?;
    let asked = tl::functions::phone::RequestCall { video, user_id: peer.into(), random_id: rand::random(), g_a_hash: exchange.commitment().to_vec(), protocol: calls::protocol() };
    let tl::enums::phone::PhoneCall::Call(answer) = handle.client.invoke(&asked).await.map_err(|e| explain_call(&e, &buffer.name))?;
    let mut call = Call::placed(&answer.phone_call, exchange).ok_or("Telegram did not place the call")?;
    call.sctp = settings.sctp;
    let (id, out) = (call.id, sender(state, account_id, call.input()));
    let held = Held { clock: (call.stage, Instant::now()), call, name: buffer.name.clone(), avatar: buffer.avatar_url.clone(), buffer_id: Some(buffer.id.clone()), settings, out };
    show(state, account_id, &held);
    let answer = snapshot(&held);
    *guard = Some(held);
    drop(guard);
    watch(state, account_id, slot, id);
    Ok(answer)
}

/// Runs something on the account's call, if it is the one meant.
async fn with_call<T>(account_id: &str, call_id: &str, over_too: bool, f: impl AsyncFnOnce(&mut Held) -> Result<T, String>) -> Result<T, String> {
    let slot = slot_of(account_id);
    let mut guard = slot.lock().await;
    let held = guard.as_mut().filter(|h| h.call.id.to_string() == call_id && (over_too || !h.call.over())).ok_or("That call is over")?;
    f(held).await
}

/// Picks up.
pub async fn answer(state: &AppState, account_id: &str, call_id: &str) -> Result<Value, String> {
    if let Some(why) = crate::net::route::router().call_refusal(account_id) {
        return Err(why);
    }
    let handle = handle_of(state, account_id)?;
    with_call(account_id, call_id, false, async |held| {
        let (g, p, random) = dh_config(&handle).await?;
        let g_b = held.call.answer(&p, g, &random)?;
        let done = handle.client.invoke(&tl::functions::phone::AcceptCall { peer: held.call.input(), g_b, protocol: calls::protocol() }).await;
        match done {
            Ok(tl::enums::phone::PhoneCall::Call(now)) => {
                let mut todo = vec![Do::Show];
                todo.extend(held.call.update(&now.phone_call, ticks()));
                perform(state, account_id, &handle, held, todo).await;
                Ok(snapshot(held))
            }
            Err(e) => {
                let why = explain_call(&e, &held.name);
                let taken = matches!(&e, InvocationError::Rpc(r) if r.name == "CALL_ALREADY_ACCEPTED");
                held.call.end(if taken { Reason::Elsewhere } else { Reason::Disconnect }, &why);
                show(state, account_id, held);
                if !taken {
                    discard(&handle, &held.call, Reason::Disconnect).await;
                }
                Err(why)
            }
        }
    })
    .await
}

/// Ends the call, turns it down, or gives up on it. A call that is over already is what was asked for.
pub async fn hang_up(state: &AppState, account_id: &str, call_id: &str, lost: bool) -> Result<(), String> {
    let slot = slot_of(account_id);
    let mut guard = slot.lock().await;
    let Some(held) = guard.as_mut().filter(|h| h.call.id.to_string() == call_id && !h.call.over()) else { return Ok(()) };
    let reason = if lost { Reason::Disconnect } else { held.call.hang_up_reason() };
    held.call.duration = held.call.connected_at.map(|t| (now() - t).max(0) as i32).unwrap_or(0);
    held.call.end(reason, if lost { "The connection was lost" } else { "Call ended" });
    show(state, account_id, held);
    // Disconnected from Telegram, the call ends here all the same; its own clock ends it for the other side.
    if let Ok(handle) = handle_of(state, account_id) {
        discard(&handle, &held.call, reason).await;
    }
    Ok(())
}

/// Something the window's WebRTC says to the other app.
pub async fn signal(account_id: &str, call_id: &str, message: &Value) -> Result<(), String> {
    with_call(account_id, call_id, false, async |held| {
        for d in held.call.say(message, ticks())? {
            if let Do::Send(data) = d {
                let _ = held.out.send(data);
            }
        }
        Ok(())
    })
    .await
}

/// The media connected: the call's length counts from now.
pub async fn connected(state: &AppState, account_id: &str, call_id: &str) -> Result<(), String> {
    with_call(account_id, call_id, false, async |held| {
        if held.call.stage == Stage::Active && held.call.connected_at.is_none() {
            held.call.connected_at = Some(now());
            show(state, account_id, held);
        }
        Ok(())
    })
    .await
}

/// How the call was, when Telegram asked.
pub async fn rate(state: &AppState, account_id: &str, call_id: &str, rating: i64, comment: &str) -> Result<(), String> {
    if !(1..=5).contains(&rating) {
        return Err("a rating is from 1 to 5".to_string());
    }
    let handle = handle_of(state, account_id)?;
    with_call(account_id, call_id, true, async |held| {
        let asked = tl::functions::phone::SetCallRating { user_initiative: false, peer: held.call.input(), rating: rating as i32, comment: comment.to_string() };
        handle.client.invoke(&asked).await.map_err(|e| explain(&e))?;
        held.call.needs_rating = false;
        Ok(())
    })
    .await
}

/// The account's call as it is now, or null.
pub async fn current(account_id: &str) -> Value {
    let slot = slot_of(account_id);
    let guard = slot.lock().await;
    guard.as_ref().filter(|h| !h.call.over()).map(snapshot).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------------------------------------------
// What Telegram sends, in order.

type Job = (Handle, tl::enums::Update);

/// Takes an update about a call, to be handled after the ones before it.
pub fn update(state: &AppState, account_id: &str, handle: &Handle, update: &tl::enums::Update) {
    use tl::enums::Update as U;
    if !matches!(update, U::PhoneCall(_) | U::PhoneCallSignalingData(_)) {
        return;
    }
    static WORKERS: OnceLock<std::sync::Mutex<HashMap<String, UnboundedSender<Job>>>> = OnceLock::new();
    let mut all = WORKERS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let worker = all.entry(account_id.to_string()).or_insert_with(|| {
        let (tx, mut rx) = unbounded_channel::<Job>();
        let (state, account_id) = (state.clone(), account_id.to_string());
        tokio::spawn(async move {
            while let Some((handle, update)) = rx.recv().await {
                handle_one(&state, &account_id, &handle, update).await;
            }
        });
        tx
    });
    let _ = worker.send((handle.clone(), update.clone()));
}

fn id_of(call: &tl::enums::PhoneCall) -> i64 {
    use tl::enums::PhoneCall as P;
    match call {
        P::Empty(c) => c.id,
        P::Waiting(c) => c.id,
        P::Requested(c) => c.id,
        P::Accepted(c) => c.id,
        P::Call(c) => c.id,
        P::Discarded(c) => c.id,
    }
}

async fn handle_one(state: &AppState, account_id: &str, handle: &Handle, update: tl::enums::Update) {
    use tl::enums::Update as U;
    let slot = slot_of(account_id);
    match update {
        U::PhoneCall(u) => {
            if let tl::enums::PhoneCall::Requested(asked) = &u.phone_call {
                return called(state, account_id, handle, slot, asked).await;
            }
            let mut guard = slot.lock().await;
            // Another device's call says nothing here.
            let Some(held) = guard.as_mut().filter(|h| h.call.id == id_of(&u.phone_call)) else { return };
            let todo = held.call.update(&u.phone_call, ticks());
            perform(state, account_id, handle, held, todo).await;
        }
        U::PhoneCallSignalingData(u) => {
            let mut guard = slot.lock().await;
            let Some(held) = guard.as_mut().filter(|h| h.call.id == u.phone_call_id) else { return };
            let todo = held.call.heard(&u.data, ticks());
            perform(state, account_id, handle, held, todo).await;
        }
        _ => {}
    }
}

/// Somebody is calling.
async fn called(state: &AppState, account_id: &str, handle: &Handle, slot: Slot, asked: &tl::types::PhoneCallRequested) {
    let mut guard = slot.lock().await;
    if guard.as_ref().is_some_and(|h| h.call.id == asked.id) || asked.participant_id != handle.own.user_id {
        return;
    }
    // One from before this end was connected is long over.
    if now() - i64::from(asked.date) > (DEFAULTS.ring_ms / 1000) as i64 {
        return;
    }
    let call = Call::arrived(asked);
    let buffer = super::people::open_dm(state, account_id, &asked.admin_id.to_string()).await.ok().and_then(|id| state.runtime.get_buffer(&id));
    let name = buffer.as_ref().map(|b| b.name.clone()).unwrap_or_else(|| format!("Telegram user {}", asked.admin_id));
    if crate::net::route::router().call_refusal(account_id).is_some() {
        if let Some(b) = buffer {
            let words = format!("{name} called, and it did not ring here. {}", crate::net::route::CALLS_REFUSED);
            state.runtime.record_message_at(state, account_id, &b.name, &b.kind, "Telegram", &words, false, "system", None, Some(format!("call-off:{}", asked.id)), false, None, Vec::new(), Vec::new(), None, Some(now()), None, None);
        }
        return;
    }
    if guard.as_ref().is_some_and(|h| !h.call.over()) {
        // In a call already: the caller is told so, and the history keeps the call.
        return discard(handle, &call, Reason::Busy).await;
    }
    let (id, input) = (call.id, call.input());
    let out = sender(state, account_id, input.clone());
    let held = Held { clock: (call.stage, Instant::now()), call, name, avatar: buffer.as_ref().and_then(|b| b.avatar_url.clone()), buffer_id: buffer.map(|b| b.id), settings: DEFAULTS, out };
    show(state, account_id, &held);
    let held = guard.insert(held);
    // Which is what makes it ring at the caller's end.
    if let Err(e) = handle.client.invoke(&tl::functions::phone::ReceivedCall { peer: input }).await {
        tracing::info!("telegram[{account_id}]: a call that was over before it rang: {}", explain(&e));
    }
    held.settings = settings(handle, account_id).await;
    held.call.sctp = held.settings.sctp;
    drop(guard);
    watch(state, account_id, slot, id);
}

#[cfg(test)]
mod tests {
    use super::super::calls::tests as ends;
    use super::*;

    fn refusal(name: &str) -> InvocationError {
        InvocationError::Rpc(grammers_mtsender::RpcError { code: 400, name: name.to_string(), value: None, caused_by: None })
    }

    #[test]
    fn telegrams_refusals_are_said_in_words() {
        assert_eq!(explain_call(&refusal("USER_PRIVACY_RESTRICTED"), "Ada"), "Ada's privacy settings do not let you call them");
        assert_eq!(explain_call(&refusal("PARTICIPANT_VERSION_OUTDATED"), "Ada"), "Ada's Telegram app is too old to take a call");
        assert_eq!(explain_call(&refusal("CALL_ALREADY_ACCEPTED"), "Ada"), "Another of your devices picked up already");
        assert_eq!(explain_call(&refusal("SOMETHING_ELSE"), "Ada"), "Telegram refused: something else");
    }

    #[test]
    fn each_stage_has_its_own_limit() {
        let (mut a, _) = ends::connected(false, true);
        assert_eq!(overdue(&a, &DEFAULTS, 29_000), None);
        assert_eq!(overdue(&a, &DEFAULTS, 31_000).map(|o| o.0), Some(Reason::Disconnect));
        a.connected_at = Some(1);
        assert_eq!(overdue(&a, &DEFAULTS, 10_000_000), None);
        for (stage, ok, late, reason) in [(Stage::Requesting, 19_000, 21_000, Reason::Missed), (Stage::Ringing, 89_000, 91_000, Reason::Missed), (Stage::Incoming, 94_000, 96_000, Reason::Missed), (Stage::Exchanging, 29_000, 31_000, Reason::Disconnect)] {
            a.stage = stage;
            assert_eq!(overdue(&a, &DEFAULTS, ok), None, "{stage:?}");
            assert_eq!(overdue(&a, &DEFAULTS, late).map(|o| o.0), Some(reason), "{stage:?}");
        }
        a.stage = Stage::Ended;
        assert_eq!(overdue(&a, &DEFAULTS, 10_000_000), None);
    }

    #[test]
    fn the_window_is_told_of_the_call_and_never_its_key() {
        let (call, _) = ends::connected(true, false);
        let (out, _rx) = unbounded_channel();
        let held = Held { clock: (call.stage, Instant::now()), call, name: "Ada".into(), avatar: None, buffer_id: Some("telegram:1|ada".into()), settings: DEFAULTS, out };
        let told = snapshot(&held);
        assert_eq!((told["state"].as_str(), told["outgoing"].as_bool(), told["p2p"].as_bool()), (Some("active"), Some(true), Some(false)));
        assert_eq!(told["emojis"].as_array().map(Vec::len), Some(4));
        let fields: Vec<&String> = told.as_object().unwrap().keys().collect();
        assert!(!fields.iter().any(|f| f.to_lowercase().contains("key") || f.contains("secret")), "{fields:?}");
    }
}
