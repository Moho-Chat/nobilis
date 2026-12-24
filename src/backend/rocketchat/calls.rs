//! Rocket.Chat's conference calls. The call itself is held by a provider the server's admin installed (Jitsi,
//! BigBlueButton, Google Meet, Pexip...) on a page of its own, which the window opens in the browser; what is done here is
//! starting, ringing, answering and saying how it stands.
//!
//! Written from Rocket.Chat's own source: `apps/meteor/client/lib/VideoConfManager.ts` (the ringing between two clients),
//! `apps/meteor/server/services/video-conference/service.ts` and `server/api/v1/videoConference.ts` (the server's side),
//! `packages/streamer/src/notifications.module.ts` (who may send what), and `VideoConferenceBlock.tsx` (the message). The
//! same steps and times are in 7.10 and 9.1.
//!
//! In a direct message the *clients* ring each other; the server only passes it on, over `<user>/video-conference`:
//!  - the caller sends `call` every 3 seconds, ten times, then `canceled`, and asks the server to cancel the call;
//!  - who is called rings for 10 seconds after each `call`, and sends `accepted` or `rejected`;
//!  - the caller answers `accepted` with `confirmed`, and only then do both join. Without it, who accepted gives up after 5
//!    seconds;
//!  - the server says `join` when one of them has joined (to the one who joined as well: that is how their other devices
//!    learn the call was taken) and `end` when it ended the call.
//!
//! On a server with the conference window (9.1, `VideoConf_Conference_Window_Enabled`) the server rings instead: a `ring`,
//! once, when the caller has joined. There is nobody to confirm with, so answering is joining. Elsewhere `ring` is sent for
//! group messages and no client rings with it.

use super::api::ApiError;
use super::messages;
use super::world::{RoomKind, World};
use super::{ddp, Handle};
use crate::model::{Embed, EmbedLink};
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const CALL_EVERY: Duration = Duration::from_secs(3);
const CALLS_AT_MOST: u32 = 10;
const RINGS_FOR: Duration = Duration::from_secs(10);
const CONFIRMED_WITHIN: Duration = Duration::from_secs(5);
/// How long a call turned down stays quiet, whatever the caller still sends (the web client's `CALL_TIMEOUT * 20`).
const QUIET_FOR: Duration = Duration::from_secs(200);
/// How long the answer about the server's provider is good for.
const PROVIDER_FOR: Duration = Duration::from_secs(60);

/// Where who answered hears whether the caller confirmed, or why not.
type GoAhead = oneshot::Receiver<Result<(), String>>;

/// A call ringing here.
struct Ring {
    uid: String,
    rid: String,
    until: Instant,
    /// Whether the caller's client has to confirm before the call is joined.
    handshake: bool,
    /// Whether a window was told: a conversation begun with the call may not be in the list yet.
    shown: bool,
    /// Set while an answer waits for the caller's `confirmed`.
    answering: Option<oneshot::Sender<Result<(), String>>>,
}

/// The call being placed from here.
#[derive(Clone, PartialEq, Debug)]
struct Placed {
    call: String,
    rid: String,
    callee: String,
    /// This account is in the call already, from somewhere else: giving up then does not end it.
    joined: bool,
}

/// The account's calls, as long as it is connected.
#[derive(Default)]
pub struct Calls {
    rings: HashMap<String, Ring>,
    quiet: HashMap<String, Instant>,
    placed: Option<Placed>,
    /// Calls whose message is about to be looked at again, so that several changes at once ask once.
    looking: HashSet<String>,
    provider: Option<(Instant, Option<Value>)>,
    /// Which roles have each permission.
    permissions: Option<HashMap<String, Vec<String>>>,
}

/// What a `video-conference` notice says: who it is from and which call it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub action: String,
    pub uid: String,
    pub rid: String,
    pub call: String,
}

/// What a notice, a press or the passing of time leads to.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Rings in the windows.
    Ring { rid: String, call: String },
    /// Stops ringing in the windows.
    Quiet { rid: String, call: String },
    /// Tells another person's client.
    Tell { to: String, action: &'static str, rid: String, call: String },
    /// The call placed here was answered: to be joined, unless this account is in it already.
    Answered { rid: String, call: String, joined: bool },
    /// The call placed here came to nothing, in the window's word for it; `cancel` where the server has to be told.
    Failed { rid: String, call: String, how: &'static str, cancel: bool },
}

/// Reads a notice, `[{action, params: {uid, rid, callId}}]`.
pub fn notice_of(args: &[Value]) -> Option<Notice> {
    let v = args.first()?;
    let word = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let p = &v["params"];
    Some(Notice { action: word(&v["action"])?, uid: word(&p["uid"])?, rid: word(&p["rid"])?, call: word(&p["callId"])? })
}

impl Calls {
    fn is_quiet(&self, call: &str, now: Instant) -> bool {
        self.quiet.get(call).is_some_and(|until| *until > now)
    }

    fn quieten(&mut self, call: &str, now: Instant) {
        self.quiet.retain(|_, until| *until > now);
        self.quiet.insert(call.to_string(), now + QUIET_FOR);
    }

    /// Takes a ringing call off, telling whoever waits to have answered it why.
    fn stop(&mut self, call: &str, why: &str) -> Vec<Step> {
        let Some(ring) = self.rings.remove(call) else { return Vec::new() };
        if let Some(answering) = ring.answering {
            let _ = answering.send(Err(why.to_string()));
        }
        vec![Step::Quiet { rid: ring.rid, call: call.to_string() }]
    }

    /// Turns a call down.
    pub fn decline(&mut self, call: &str, now: Instant) -> Vec<Step> {
        self.quieten(call, now);
        let tell = self.rings.get(call).filter(|r| r.handshake).map(|r| Step::Tell { to: r.uid.clone(), action: "rejected", rid: r.rid.clone(), call: call.to_string() });
        let mut steps: Vec<Step> = tell.into_iter().collect();
        steps.extend(self.stop(call, "The call was turned down."));
        steps
    }

    fn ringing(&mut self, n: &Notice, handshake: bool, now: Instant) -> Vec<Step> {
        if let Some(ring) = self.rings.get_mut(&n.call) {
            if ring.answering.is_none() {
                ring.until = now + RINGS_FOR;
            }
            // Said again only when no window could be told before.
            return if ring.shown || ring.answering.is_some() { Vec::new() } else { vec![Step::Ring { rid: ring.rid.clone(), call: n.call.clone() }] };
        }
        if self.is_quiet(&n.call, now) {
            return Vec::new();
        }
        // Somebody calling again has given the call before up.
        let before: Vec<String> = self.rings.iter().filter(|(_, r)| r.uid == n.uid).map(|(call, _)| call.clone()).collect();
        let mut steps: Vec<Step> = before.iter().flat_map(|call| self.decline(call, now)).collect();
        self.rings.insert(n.call.clone(), Ring { uid: n.uid.clone(), rid: n.rid.clone(), until: now + RINGS_FOR, handshake, shown: false, answering: None });
        steps.push(Step::Ring { rid: n.rid.clone(), call: n.call.clone() });
        steps
    }

    /// What one notice leads to. `window`: the server has the conference window on.
    pub fn notice(&mut self, own: &str, window: bool, now: Instant, n: &Notice) -> Vec<Step> {
        let placed = self.placed.clone().filter(|p| p.call == n.call);
        let same = |p: &Placed| (p.rid.clone(), p.call.clone());
        match n.action.as_str() {
            "call" if n.uid != own => self.ringing(n, true, now),
            "ring" if window && n.uid != own => {
                // The server rings on purpose, once: a call turned down before may ring again.
                self.quiet.remove(&n.call);
                self.ringing(n, false, now)
            }
            "canceled" => self.stop(&n.call, "The caller hung up before the call was answered here."),
            "accepted" | "join" => {
                if n.action == "join" && n.uid == own {
                    if placed.is_some() {
                        if let Some(p) = self.placed.as_mut() {
                            p.joined = true;
                        }
                        return Vec::new();
                    }
                    self.quieten(&n.call, now);
                    return self.stop(&n.call, "The call was answered on another device.");
                }
                let Some(p) = placed else { return Vec::new() };
                self.placed = None;
                let (rid, call) = same(&p);
                let mut steps = Vec::new();
                if n.action == "accepted" {
                    steps.push(Step::Tell { to: p.callee.clone(), action: "confirmed", rid: rid.clone(), call: call.clone() });
                }
                steps.push(Step::Answered { rid, call, joined: p.joined });
                steps
            }
            "rejected" => {
                let Some(p) = placed else { return Vec::new() };
                self.placed = None;
                let (rid, call) = same(&p);
                vec![Step::Failed { rid, call, how: "declined", cancel: !p.joined }]
            }
            "confirmed" => {
                if let Some(answering) = self.rings.get_mut(&n.call).and_then(|r| r.answering.take()) {
                    self.rings.remove(&n.call);
                    let _ = answering.send(Ok(()));
                }
                Vec::new()
            }
            "end" => {
                if self.rings.contains_key(&n.call) {
                    return self.stop(&n.call, "The server ended the call before it was answered here.");
                }
                let Some(p) = placed else { return Vec::new() };
                self.placed = None;
                let (rid, call) = same(&p);
                vec![Step::Failed { rid, call, how: "ended", cancel: false }]
            }
            _ => Vec::new(),
        }
    }

    /// Stops a ring nobody has refreshed.
    fn expire(&mut self, call: &str, now: Instant) -> Vec<Step> {
        match self.rings.get(call) {
            Some(r) if r.answering.is_none() && r.until <= now => self.stop(call, "The call stopped ringing."),
            _ => Vec::new(),
        }
    }

    /// Answers a call: what to send, and where to wait for the caller's go-ahead if there has to be one.
    fn answer(&mut self, call: &str, now: Instant) -> Result<(Vec<Step>, Option<GoAhead>)> {
        let Some(ring) = self.rings.get_mut(call) else { bail!("That call is no longer ringing.") };
        if ring.answering.is_some() {
            bail!("That call is being answered already.");
        }
        let quiet = Step::Quiet { rid: ring.rid.clone(), call: call.to_string() };
        let waits = ring.handshake.then(oneshot::channel);
        let mut steps = vec![quiet];
        let waiting = match waits {
            Some((tx, rx)) => {
                ring.answering = Some(tx);
                steps.push(Step::Tell { to: ring.uid.clone(), action: "accepted", rid: ring.rid.clone(), call: call.to_string() });
                Some(rx)
            }
            None => {
                self.rings.remove(call);
                None
            }
        };
        self.quieten(call, now);
        Ok((steps, waiting))
    }

    /// Gives up the call being placed, because nobody answered or because it was hung up here.
    fn give_up(&mut self, call: &str, how: &'static str) -> Vec<Step> {
        let Some(p) = self.placed.take_if(|p| p.call == call) else { return Vec::new() };
        vec![
            Step::Tell { to: p.callee, action: "canceled", rid: p.rid.clone(), call: p.call.clone() },
            Step::Failed { rid: p.rid, call: p.call, how, cancel: !p.joined },
        ]
    }
}

fn calls(handle: &Handle) -> std::sync::MutexGuard<'_, Calls> {
    handle.calls.lock().unwrap_or_else(|e| e.into_inner())
}

fn own_id(handle: &Handle) -> String {
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).own_id.clone()
}

/// The frame that passes a step on to another person's client (`stream-notify-user`, which the server lets through for
/// people who are both in the room, while the call has not ended).
pub fn tell_frame(own: &str, to: &str, action: &str, rid: &str, call: &str) -> String {
    ddp::method_frame(
        &ddp::next_id("call"),
        "stream-notify-user",
        json!([format!("{to}/video-conference"), { "action": action, "params": { "callId": call, "uid": own, "rid": rid } }]),
    )
}

fn say(state: &AppState, handle: &Handle, rid: &str, call: &str, how: &str) {
    if let Some(buffer) = messages::buffer_of(state, &handle.account_id, rid) {
        state.events.emit("rocketchatCall", json!({ "accountId": handle.account_id, "bufferId": buffer.id, "callId": call, "state": how }));
    }
}

fn ring_json(handle: &Handle, buffer_id: &str, rid: &str, call: &str, ringing: bool, camera: bool) -> Value {
    json!({ "accountId": handle.account_id, "bufferId": buffer_id, "channelId": rid, "ringing": ringing, "callId": call, "video": camera })
}

/// Whether the provider takes the camera's state along: then a call can be answered with it on or off.
fn camera(calls: &Calls) -> bool {
    calls.provider.as_ref().and_then(|(_, p)| p.as_ref()).is_some_and(|p| p["capabilities"]["cam"].as_bool() == Some(true))
}

fn take(state: &AppState, handle: &Handle, steps: Vec<Step>) {
    for step in steps {
        match step {
            Step::Ring { rid, call } => {
                if let Some(buffer) = messages::buffer_of(state, &handle.account_id, &rid) {
                    let with_camera = {
                        let mut held = calls(handle);
                        if let Some(ring) = held.rings.get_mut(&call) {
                            ring.shown = true;
                        }
                        camera(&held)
                    };
                    state.events.emit("incomingCall", ring_json(handle, &buffer.id, &rid, &call, true, with_camera));
                }
                watch_ring(state, handle, call);
            }
            Step::Quiet { rid, call } => {
                if let Some(buffer) = messages::buffer_of(state, &handle.account_id, &rid) {
                    state.events.emit("incomingCall", ring_json(handle, &buffer.id, &rid, &call, false, false));
                }
            }
            Step::Tell { to, action, rid, call } => {
                let _ = handle.ddp.send(tell_frame(&own_id(handle), &to, action, &rid, &call));
            }
            Step::Answered { rid, call, joined } => say(state, handle, &rid, &call, if joined { "joined" } else { "answered" }),
            Step::Failed { rid, call, how, cancel } => {
                say(state, handle, &rid, &call, how);
                if cancel {
                    let (state, handle) = (state.clone(), handle.clone());
                    tokio::spawn(async move {
                        if let Err(e) = handle.api.post("/api/v1/video-conference.cancel", &json!({ "callId": call })).await {
                            tracing::debug!("rocketchat[{}]: cancelling a call: {e}", handle.account_id);
                        }
                        refresh(&state, &handle, &call).await;
                    });
                }
            }
        }
    }
}

/// Stops the ring once 10 seconds have passed since the caller last called.
fn watch_ring(state: &AppState, handle: &Handle, call: String) {
    let (state, handle) = (state.clone(), handle.clone());
    tokio::spawn(async move {
        loop {
            let Some(until) = calls(&handle).rings.get(&call).filter(|r| r.answering.is_none()).map(|r| r.until) else { return };
            let now = Instant::now();
            if until <= now {
                let steps = calls(&handle).expire(&call, now);
                take(&state, &handle, steps);
                return;
            }
            tokio::time::sleep(until - now).await;
        }
    });
}

/// A `video-conference` notice to this account.
pub fn heard(state: &AppState, handle: &Handle, args: &[Value]) {
    let Some(n) = notice_of(args) else { return };
    let own = own_id(handle);
    // An answered call never gets here again: the ring's end is told by whoever answered it.
    let steps = calls(handle).notice(&own, handle.server.conference_window, Instant::now(), &n);
    take(state, handle, steps);
}

/// What rings now, for a window that opens in the middle of it.
pub fn ringing(state: &AppState, handle: &Handle) -> Vec<Value> {
    let held = calls(handle);
    let with_camera = camera(&held);
    let rings: Vec<(String, String)> = held.rings.iter().filter(|(_, r)| r.answering.is_none()).map(|(call, r)| (call.clone(), r.rid.clone())).collect();
    drop(held);
    rings.into_iter().filter_map(|(call, rid)| messages::buffer_of(state, &handle.account_id, &rid).map(|b| ring_json(handle, &b.id, &rid, &call, true, with_camera))).collect()
}

/// The connection is gone, and with it everything said over it: nothing rings on, and the call being placed is off.
pub fn disconnected(state: &AppState, handle: &Handle) {
    let steps = {
        let mut held = calls(handle);
        let ringing: Vec<String> = held.rings.keys().cloned().collect();
        let mut steps: Vec<Step> = ringing.iter().flat_map(|call| held.stop(call, "The connection to Rocket.Chat was lost.")).collect();
        if let Some(p) = held.placed.take() {
            steps.push(Step::Failed { rid: p.rid, call: p.call, how: "lost", cancel: false });
        }
        steps
    };
    take(state, handle, steps);
}

/// What the server refused, in words.
fn in_words(e: ApiError) -> anyhow::Error {
    let ApiError::Refused { error_type, message, .. } = &e else { return anyhow!("{e}") };
    let code = if message.is_empty() { error_type } else { message };
    let code = code.split(" [").next().unwrap_or(code);
    anyhow!(match code {
        "no-videoconf-provider-app" | "no-active-video-conf-provider" => "This server has no conference calls: an administrator has to set up a provider first.".to_string(),
        "video-conf-provider-not-configured" | "video-conf-provider-unavailable" => "This server's conference provider is not set up completely: an administrator has to finish it.".to_string(),
        "invalid-call" | "invalid-params" => "That call is over, or this account may not join it.".to_string(),
        "invalid-call-status" => "That call was answered or is over already.".to_string(),
        "invalid-call-target" => "There is nobody else in this conversation to call.".to_string(),
        "failed-to-get-url" | "error-videoconf-missing-url" => "The conference provider gave no address for the call.".to_string(),
        "User cannot send messages in this room" => "This account cannot write in this room, so it cannot start a call here.".to_string(),
        "User does not have the permissions required for this action" => "This account may not start calls in this room.".to_string(),
        "error-videoconf-federation-disabled" => "Calls are not turned on for federated rooms on this server.".to_string(),
        "error-videoconf-federation-non-member" => "Only people who have joined this federated room can be in its calls.".to_string(),
        "" => "The server could not do that with the call, and did not say why.".to_string(),
        other if !other.contains(' ') => format!("The server refused the call ({other})."),
        other => other.to_string(),
    })
}

/// The server's provider, or nothing where it has none that works.
async fn provider(handle: &Handle) -> Result<Option<Value>> {
    if let Some((at, held)) = &calls(handle).provider {
        if at.elapsed() < PROVIDER_FOR {
            return Ok(held.clone());
        }
    }
    let answer = match handle.api.get("/api/v1/video-conference.capabilities", &[]).await {
        Ok(v) if v["providerName"].as_str().is_some_and(|p| !p.is_empty()) => Some(json!({ "providerName": v["providerName"], "capabilities": v["capabilities"] })),
        Ok(_) | Err(ApiError::Refused { .. }) => None,
        Err(e) => return Err(in_words(e)),
    };
    calls(handle).provider = Some((Instant::now(), answer.clone()));
    Ok(answer)
}

/// Asked once the account is connected, so that the first ring knows whether it can be answered with the camera.
pub async fn learn_provider(handle: &Handle) {
    let _ = provider(handle).await;
}

async fn learn_permissions(handle: &Handle) {
    if calls(handle).permissions.is_some() {
        return;
    }
    let Ok(v) = handle.api.get("/api/v1/permissions.listAll", &[]).await else { return };
    let table = v["update"].as_array().into_iter().flatten().filter_map(|p| {
        let roles = p["roles"].as_array()?.iter().filter_map(|r| r.as_str().map(str::to_string)).collect();
        Some((p["_id"].as_str()?.to_string(), roles))
    });
    calls(handle).permissions = Some(table.collect());
}

/// Whether this account can start a call in a room, as the web client decides it (`useVideoCallRoomAction.ts`). With no
/// table of permissions the server is left to say.
pub fn can_start(world: &World, server: &super::discovery::ServerInfo, permissions: Option<&HashMap<String, Vec<String>>>, rid: &str) -> bool {
    let Some(room) = world.rooms.get(rid) else { return false };
    let may = |what: &str| permissions.is_none_or(|table| table.get(what).is_some_and(|roles| roles.iter().any(|r| world.own_roles.contains(r) || room.roles.contains(r))));
    let turned_on = match room.kind {
        RoomKind::Direct => server.calls_in_dms,
        _ if room.team_main => server.calls_in_teams,
        RoomKind::Group => server.calls_in_groups,
        RoomKind::Livechat => server.calls_in_livechat,
        RoomKind::Channel => server.calls_in_channels,
    };
    let alone = room.kind == RoomKind::Direct && !room.uids.is_empty() && room.uids.iter().all(|u| *u == world.own_id);
    turned_on
        && !alone
        && may("call-management")
        && !room.muted_usernames.contains(&world.own_username)
        && !room.archived
        && (!room.read_only || may("post-readonly"))
        && (!room.federated || (server.federated_calls && server.conference_window))
}

/// What the window needs for its call button: the provider and what it takes along (nothing where there is none), and
/// whether this account may start a call in the room.
pub async fn capabilities(handle: &Handle, room_id: Option<&str>) -> Result<Value> {
    let Some(found) = provider(handle).await? else {
        return Ok(json!({ "providerName": null, "name": null, "capabilities": {}, "canStart": false, "calling": null }));
    };
    let can = match room_id {
        Some(rid) => {
            learn_permissions(handle).await;
            let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
            can_start(&world, &handle.server, calls(handle).permissions.as_ref(), rid)
        }
        None => false,
    };
    let calling = calls(handle).placed.as_ref().filter(|p| Some(p.rid.as_str()) == room_id).map(|p| p.call.clone());
    let name = provider_name(found["providerName"].as_str().unwrap_or(""));
    Ok(json!({ "providerName": found["providerName"], "name": name, "capabilities": found["capabilities"], "canStart": can, "calling": calling }))
}

/// A provider's name as people know it (the server has only the app's key for it).
fn provider_name(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "jitsi" => "Jitsi".into(),
        "googlemeet" | "google-meet" => "Google Meet".into(),
        "bigbluebutton" | "bbb" => "BigBlueButton".into(),
        "pexip" => "Pexip".into(),
        "livekit" => "Rocket.Chat".into(),
        _ => key.to_string(),
    }
}

fn embedded(found: &Option<Value>) -> bool {
    found.as_ref().is_some_and(|p| p["capabilities"]["embedded"].as_bool() == Some(true))
}

/// A call's page in the browser is outside Tor or the proxy: only for who has been told so and still wants it.
fn may_leave_route(handle: &Handle, agreed: bool) -> Result<()> {
    if !agreed && crate::net::route::router().routed(&handle.account_id) {
        bail!("This account goes through Tor or a proxy, and the call's page opens in your browser, which does not: it would show your real IP address.");
    }
    Ok(())
}

/// Which devices a call begins with, and whether leaving Tor or the proxy for it was agreed to.
#[derive(Clone, Copy)]
pub struct With {
    pub mic: bool,
    pub cam: bool,
    pub leave_route: bool,
}

/// Starts a call in a room. In a direct message on a server that rings, it rings there until it is answered and the answer
/// has no address yet (`rings`); anything else is joined straight away.
pub async fn start(state: &AppState, handle: &Handle, room_id: &str, title: Option<&str>, with: With) -> Result<Value> {
    may_leave_route(handle, with.leave_route)?;
    if calls(handle).placed.is_some() {
        bail!("This account is calling somebody already.");
    }
    let mut body = json!({ "roomId": room_id, "allowRinging": true });
    if let Some(t) = title.filter(|s| !s.is_empty()) {
        body["title"] = json!(t);
    }
    let answer = handle.api.post("/api/v1/video-conference.start", &body).await.map_err(in_words)?;
    let data = &answer["data"];
    let call = data["callId"].as_str().filter(|c| !c.is_empty()).ok_or_else(|| anyhow!("The server started no call."))?.to_string();
    let callee = data["calleeId"].as_str().filter(|_| data["type"] == "direct" && !handle.server.conference_window);
    if let Some(callee) = callee {
        let placed = Placed { call: call.clone(), rid: room_id.to_string(), callee: callee.to_string(), joined: false };
        {
            let mut held = calls(handle);
            if held.placed.is_some() {
                bail!("This account is calling somebody already.");
            }
            held.placed = Some(placed.clone());
        }
        say(state, handle, room_id, &call, "calling");
        keep_calling(state, handle, placed, CALL_EVERY);
        return Ok(json!({ "callId": call, "rings": true, "url": null }));
    }
    let joined = join(handle, &call, with).await?;
    Ok(json!({ "callId": call, "rings": false, "url": joined["url"] }))
}

/// Calls every 3 seconds until there is an answer, and gives up after the tenth.
fn keep_calling(state: &AppState, handle: &Handle, placed: Placed, every: Duration) {
    let (state, handle) = (state.clone(), handle.clone());
    tokio::spawn(async move {
        for _ in 0..CALLS_AT_MOST {
            if calls(&handle).placed.as_ref().is_none_or(|p| p.call != placed.call) {
                return;
            }
            take(&state, &handle, vec![Step::Tell { to: placed.callee.clone(), action: "call", rid: placed.rid.clone(), call: placed.call.clone() }]);
            tokio::time::sleep(every).await;
        }
        let steps = calls(&handle).give_up(&placed.call, "unanswered");
        take(&state, &handle, steps);
    });
}

/// Hangs up the call being placed.
pub fn cancel(state: &AppState, handle: &Handle, call: &str) -> Result<Value> {
    let steps = calls(handle).give_up(call, "cancelled");
    if steps.is_empty() {
        bail!("That call is not being placed from here any more.");
    }
    take(state, handle, steps);
    Ok(json!({ "ok": true }))
}

/// Joins a call: the address of its page.
pub async fn join(handle: &Handle, call: &str, with: With) -> Result<Value> {
    may_leave_route(handle, with.leave_route)?;
    // A provider inside Rocket.Chat itself has no address: its call is held on the server's own page (`/conference/:id`),
    // which joins by itself once it is open there and the person is signed in.
    if embedded(&provider(handle).await?) {
        return Ok(json!({ "callId": call, "url": format!("{}/conference/{}", handle.api.base(), url::form_urlencoded::byte_serialize(call.as_bytes()).collect::<String>()) }));
    }
    let answer = handle.api.post("/api/v1/video-conference.join", &json!({ "callId": call, "state": { "mic": with.mic, "cam": with.cam } })).await.map_err(in_words)?;
    let url = answer["url"].as_str().filter(|u| url::Url::parse(u).is_ok_and(|u| matches!(u.scheme(), "http" | "https")));
    let Some(url) = url else { bail!("The conference provider gave no address for the call.") };
    Ok(json!({ "callId": call, "url": url }))
}

/// Answers a call ringing here: tells the caller, waits for their go-ahead, and joins.
pub async fn answer(state: &AppState, handle: &Handle, call: &str, with: With) -> Result<Value> {
    may_leave_route(handle, with.leave_route)?;
    accept(state, handle, call, CONFIRMED_WITHIN).await?;
    join(handle, call, with).await
}

/// The first half of answering: until the caller said yes, where they have to.
async fn accept(state: &AppState, handle: &Handle, call: &str, within: Duration) -> Result<()> {
    let (steps, waiting) = calls(handle).answer(call, Instant::now())?;
    take(state, handle, steps);
    let Some(waiting) = waiting else { return Ok(()) };
    match tokio::time::timeout(within, waiting).await {
        Ok(Ok(answered)) => answered.map_err(|why| anyhow!(why)),
        Ok(Err(_)) | Err(_) => {
            calls(handle).rings.remove(call);
            bail!("The caller did not respond after the call was answered.")
        }
    }
}

/// Turns down a call ringing here.
pub async fn decline(state: &AppState, handle: &Handle, call: &str) -> Result<Value> {
    let steps = calls(handle).decline(call, Instant::now());
    take(state, handle, steps);
    if handle.server.conference_window {
        // Where the server rings, it also keeps who turned the call down.
        handle.api.post("/api/v1/video-conference.decline", &json!({ "callId": call })).await.map_err(in_words)?;
    }
    Ok(json!({ "ok": true }))
}

/// How a call stands.
#[derive(Debug, Clone, PartialEq)]
pub struct Standing {
    pub call: String,
    pub rid: String,
    /// The conversation's message about it.
    pub message: Option<String>,
    pub direct: bool,
    /// "calling", "ongoing", "ended" or "unanswered".
    pub state: &'static str,
    /// Placed by this account.
    pub mine: bool,
    pub by: String,
    pub joined: Vec<String>,
    /// This account turned it down, here or elsewhere.
    pub declined: bool,
}

/// Reads `video-conference.info` as the message block does (`VideoConferenceStatus`: 0 calling, 1 started, 2 expired,
/// 3 ended, 4 declined). A member without `joined` is from before there was such a mark, and did join.
pub fn standing(v: &Value, own: &str) -> Option<Standing> {
    let name = |u: &Value| u["name"].as_str().filter(|n| !n.is_empty()).or(u["username"].as_str()).unwrap_or("").to_string();
    let users: Vec<&Value> = v["users"].as_array().into_iter().flatten().collect();
    let joined: Vec<String> = users.iter().filter(|u| u["joined"].as_bool() != Some(false)).map(|u| name(u)).filter(|n| !n.is_empty()).collect();
    let direct = v["type"] == "direct";
    let status = v["status"].as_i64().unwrap_or(1);
    let state = if !v["endedAt"].is_null() {
        if matches!(status, 2 | 4) && (direct || joined.is_empty()) { "unanswered" } else { "ended" }
    } else if direct && status == 0 {
        "calling"
    } else {
        "ongoing"
    };
    Some(Standing {
        call: v["_id"].as_str()?.to_string(),
        rid: v["rid"].as_str()?.to_string(),
        message: v["messages"]["started"].as_str().map(str::to_string),
        direct,
        state,
        mine: v["createdBy"]["_id"].as_str() == Some(own),
        by: name(&v["createdBy"]),
        joined,
        declined: users.iter().any(|u| u["_id"].as_str() == Some(own) && u["declined"].as_bool() == Some(true)),
    })
}

/// "Ada", "Ada and Bo", "Ada, Bo and 3 more".
fn people(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => format!("{first} and {second}"),
        [first, second, third] => format!("{first}, {second} and {third}"),
        [first, second, rest @ ..] => format!("{first}, {second} and {} more", rest.len()),
    }
}

/// The card a call's message is drawn as. Its button has no address: "Join" joins the call named by `target`, and the
/// others start a new one.
pub fn card(s: &Standing) -> Embed {
    let by = if s.mine { "Started by you".to_string() } else if s.by.is_empty() { String::new() } else { format!("Started by {}", s.by) };
    let who = if s.joined.is_empty() { by } else { format!("{} joined", people(&s.joined)) };
    let (title, description, icon) = match s.state {
        "calling" => ("Calling", "Waiting for an answer".to_string(), "call"),
        "ongoing" => ("Call going on", who, "videocam"),
        "unanswered" => ("Call ended", "Nobody answered".to_string(), "phone_missed"),
        _ => ("Call ended", who, "call_end"),
    };
    let button = match s.state {
        "ongoing" => Some("Join"),
        "calling" => None,
        _ if s.direct => Some(if s.mine { "Call again" } else { "Call back" }),
        _ => None,
    };
    Embed {
        kind: Some("call".into()),
        title: Some(title.into()),
        description: Some(description).filter(|d| !d.is_empty()),
        icon: Some(icon.into()),
        target: Some(s.call.clone()),
        cta: button.map(|label| EmbedLink { label: label.into(), url: None }),
        ..Default::default()
    }
}

/// The call a message is about (`blocks: [{type: "video_conf", callId}]`).
pub fn call_of(msg: &Value) -> Option<&str> {
    msg["blocks"].as_array()?.iter().find(|b| b["type"] == "video_conf")?["callId"].as_str().filter(|c| !c.is_empty())
}

/// The card before the server has said how the call stands.
pub fn first_card(call: &str) -> Embed {
    Embed { kind: Some("call".into()), title: Some("Video call".into()), icon: Some("videocam".into()), target: Some(call.to_string()), ..Default::default() }
}

/// How a call stands now; its message is brought up to date with it.
pub async fn info(state: &AppState, handle: &Handle, call: &str) -> Result<Value> {
    let v = handle.api.get("/api/v1/video-conference.info", &[("callId", call.to_string())]).await.map_err(in_words)?;
    let own = own_id(handle);
    let s = standing(&v, &own).ok_or_else(|| anyhow!("The server did not say how the call stands."))?;
    if let (Some(message), Some(buffer)) = (&s.message, messages::buffer_of(state, &handle.account_id, &s.rid)) {
        let cards = vec![card(&s)];
        if state.store.get_message(&buffer.id, message).ok().flatten().is_some_and(|m| m.embeds != cards) {
            state.runtime.set_message_embeds(state, &buffer.id, message, &cards);
        }
    }
    // A ring turned down on another device, or given up without a word: only the call's own record says so.
    if matches!(s.state, "ended" | "unanswered") || s.declined {
        let steps = calls(handle).stop(call, "The call is over.");
        take(state, handle, steps);
    }
    Ok(json!({ "callId": s.call, "state": s.state, "direct": s.direct, "mine": s.mine, "by": s.by, "joined": s.joined }))
}

async fn refresh(state: &AppState, handle: &Handle, call: &str) {
    if let Err(e) = info(state, handle, call).await {
        tracing::debug!("rocketchat[{}]: looking at a call: {e:#}", handle.account_id);
    }
}

/// A call changed, or its message has just arrived: looked at in a moment, once for several changes together.
pub fn changed(state: &AppState, handle: &Handle, call: &str) {
    if call.is_empty() || !calls(handle).looking.insert(call.to_string()) {
        return;
    }
    let (state, handle, call) = (state.clone(), handle.clone(), call.to_string());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        calls(&handle).looking.remove(&call);
        refresh(&state, &handle, &call).await;
    });
}

/// Send a native 1:1 WebRTC signaling message (`offer`, `answer`, `candidate`, `call`, `join`, `hangup`)
/// over DDP `stream-notify-user` (`{targetUserId}/webrtc`).
pub fn send_webrtc_signal(handle: &Handle, target_user_id: &str, signal_type: &str, payload: Value) -> Result<()> {
    let id = ddp::next_id("webrtc");
    let frame = ddp::method_frame(
        &id,
        "stream-notify-user",
        json!([format!("{target_user_id}/webrtc"), signal_type, payload]),
    );
    handle
        .ddp
        .send(frame)
        .map_err(|e| anyhow!("failed to send Rocket.Chat WebRTC signal: {e}"))
}

#[cfg(test)]
#[path = "calls_tests.rs"]
mod tests;
