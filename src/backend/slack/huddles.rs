//! Huddles: who is in one, and where it is.
//!
//! Slack says a huddle started, changed and ended over the websocket (`sh_room_join`, `sh_room_update`,
//! `sh_room_leave`), each with the room: its conversations, who is in it, whose camera and screen are on, and the thread
//! its chat is kept in. That is drawn as the conversation's call (the window's list of who is in a call beside it).
//! Its sound and pictures are an Amazon Chime meeting: `rooms.join` hands out the meeting and this account's place in it,
//! and the window joins with Amazon's own client library (`lib/slackhuddle.ts`). A huddle in a direct message rings. A
//! call made with another app (Zoom, Meet, Teams) is a card with its link.

use crate::net::body::Bounded as _;
use super::{media, messages, Handle};
use crate::model::{Embed, EmbedLink};
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// A huddle as last heard.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Room {
    pub id: String,
    pub participants: Vec<String>,
    pub camera: Vec<String>,
    pub screen: Vec<String>,
    /// The thread its chat is kept in.
    pub thread: String,
    pub started: i64,
}

pub fn parse_room(v: &Value) -> Option<Room> {
    let list = |k: &str| v[k].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(str::to_string)).collect::<Vec<_>>();
    Some(Room {
        id: v["id"].as_str()?.to_string(),
        participants: list("participants"),
        camera: list("participants_camera_on"),
        screen: list("participants_screenshare_on"),
        thread: v["thread_root_ts"].as_str().unwrap_or("").to_string(),
        started: v["date_start"].as_i64().unwrap_or(0),
    })
}

/// Every account's huddles, by conversation.
fn rooms() -> &'static Mutex<HashMap<String, HashMap<String, Room>>> {
    static R: OnceLock<Mutex<HashMap<String, HashMap<String, Room>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// Who is in a conversation's huddle, as the window's call list reads them.
pub fn members(handle: &Handle, channel: &str) -> Vec<Value> {
    let room = rooms().lock().unwrap_or_else(|e| e.into_inner()).get(&handle.account_id).and_then(|r| r.get(channel).cloned());
    let Some(room) = room else { return Vec::new() };
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    room.participants
        .iter()
        .map(|u| {
            let user = world.users.get(u);
            json!({
                "userId": u,
                "name": world.name_of(u),
                "avatarUrl": user.and_then(|x| x.image.as_deref()).and_then(|i| media::public(&handle.account_id, media::AVATARS, i)),
                "camera": room.camera.contains(u),
                "screen": room.screen.contains(u),
                "muted": false,
                "isSelf": *u == world.own_id,
            })
        })
        .collect()
}

/// Every conversation of the account with a huddle going, for a window that opens in the middle of one.
pub fn all_members(state: &AppState, handle: &Handle) -> Vec<(String, Value)> {
    let channels: Vec<String> = rooms().lock().unwrap_or_else(|e| e.into_inner()).get(&handle.account_id).map(|r| r.keys().cloned().collect()).unwrap_or_default();
    channels.into_iter().filter_map(|c| messages::buffer_of(state, &handle.account_id, &c).map(|b| (b.id, Value::Array(members(handle, &c))))).collect()
}

/// How long a direct message's huddle rings before it is only shown.
const RINGS_FOR: i64 = 45;

/// The conversations ringing now, by account.
fn ringing_set() -> &'static Mutex<std::collections::HashSet<(String, String)>> {
    static R: OnceLock<Mutex<std::collections::HashSet<(String, String)>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

/// The conversations ringing now, for a window that opens in the middle of it.
pub fn ringing(state: &AppState, handle: &Handle) -> Vec<Value> {
    let all: Vec<String> = ringing_set().lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(a, _)| *a == handle.account_id).map(|(_, c)| c.clone()).collect();
    all.into_iter().filter_map(|c| messages::buffer_of(state, &handle.account_id, &c).map(|b| json!({ "accountId": handle.account_id, "bufferId": b.id, "channelId": c, "ringing": true }))).collect()
}

/// Rings for a direct message's huddle just begun by the other person, or stops.
fn ring(state: &AppState, handle: &Handle, channel: &str) {
    let room = rooms().lock().unwrap_or_else(|e| e.into_inner()).get(&handle.account_id).and_then(|r| r.get(channel).cloned());
    let wanted = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let personal = world.conversations.get(channel).is_some_and(|c| c.is_personal());
        personal && room.is_some_and(|r| !r.participants.contains(&world.own_id) && chrono::Utc::now().timestamp() - r.started < RINGS_FOR)
    };
    let key = (handle.account_id.clone(), channel.to_string());
    let changed = {
        let mut set = ringing_set().lock().unwrap_or_else(|e| e.into_inner());
        if wanted { set.insert(key) } else { set.remove(&key) }
    };
    if !changed {
        return;
    }
    if let Some(buffer) = messages::buffer_of(state, &handle.account_id, channel) {
        state.events.emit("incomingCall", json!({ "accountId": handle.account_id, "bufferId": buffer.id, "channelId": channel, "ringing": wanted }));
    }
    if wanted {
        let (state, handle, channel) = (state.clone(), handle.clone(), channel.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(RINGS_FOR as u64 + 1)).await;
            ring(&state, &handle, &channel);
        });
    }
}

/// Where the nearest of Amazon's media servers is, as its own client asks; nothing where it does not say.
async fn region(handle: &Handle) -> String {
    let router = crate::net::route::router();
    let client = router.client_if("slack", router.routed(&handle.account_id), |b| b.user_agent(concat!("moho/", env!("CARGO_PKG_VERSION"))).timeout(std::time::Duration::from_secs(60)));
    let asked = client.get("https://nearest-media-region.l.chime.aws").timeout(std::time::Duration::from_secs(4)).send().await;
    let Ok(answer) = asked else { return String::new() };
    let said: Value = answer.read_json().await.unwrap_or(Value::Null);
    said["region"].as_str().filter(|r| r.len() < 20 && r.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')).unwrap_or("").to_string()
}

/// Joins a conversation's huddle, starting one where there is none: the meeting, and this account's place in it.
pub async fn join(handle: &Handle, buffer: &crate::model::Buffer) -> Result<Value> {
    // A call's media goes straight to Amazon, around Tor: refused, as every service's calls are.
    if let Some(why) = crate::net::route::router().call_refusal(&handle.account_id) {
        bail!("{why}");
    }
    let channel = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        if world.conversations.get(&channel).is_some_and(|c| c.no_huddles) {
            bail!("Huddles are turned off in this channel");
        }
        let inside = rooms().lock().unwrap_or_else(|e| e.into_inner()).get(&handle.account_id).and_then(|r| r.get(&channel)).map(|r| r.participants.clone()).unwrap_or_default();
        if world.features.pairs_only && inside.len() >= 2 && !inside.contains(&world.own_id) {
            bail!("On this workspace's plan a huddle holds two people, and two are in it");
        }
    }
    // Slack seats an account once, so joining here takes the huddle over from its other device. The probe, which may
    // have one account only, asks for a seat beside the other.
    let beside = std::env::var_os("NOBILIS_HUDDLE_BESIDE").is_some();
    let v = handle.api.call("rooms.join", &[("channel_id", channel), ("regions", region(handle).await), ("multidevice", beside.to_string())]).await.map_err(|e| anyhow!("{e}"))?;
    let mut meeting = v["call"]["free_willy"]["meeting"].clone();
    let attendee = v["call"]["free_willy"]["attendee"].clone();
    if !meeting.is_object() || !attendee.is_object() {
        bail!("Slack did not say how to join the huddle");
    }
    // Where the library would send Amazon a record of the call (devices, timings): with no address, it sends none.
    if let Some(place) = meeting["MediaPlacement"].as_object_mut() {
        place.remove("EventIngestionUrl");
    }
    Ok(json!({ "meeting": meeting, "attendee": attendee, "roomId": v["call"]["call_id"] }))
}

/// Says this account left. The meeting itself says so too, and a workspace may not take this: no failure is one.
pub async fn leave(handle: &Handle, buffer: &crate::model::Buffer, room: &str, attendee: &str) {
    let Some(channel) = buffer.remote_id.clone() else { return };
    if let Err(e) = handle.api.call("rooms.leave", &[("channel_id", channel), ("call_id", room.to_string()), ("attendee_id", attendee.to_string()), ("reason", "user_initiated".into())]).await {
        tracing::debug!("slack[{}]: leaving a huddle: {e}", handle.account_id);
    }
}

/// Turns a huddle's captions on for everybody in it, or off: Slack has Amazon write down what is said.
pub async fn captions(handle: &Handle, room: &str, on: bool) -> Result<()> {
    let method = if on { "rooms.startTranscription" } else { "rooms.stopTranscription" };
    handle.api.call(method, &[("call_id", room.to_string())]).await.map(|_| ()).map_err(|e| anyhow!("{e}"))
}

/// `sh_room_join`, `sh_room_update`, `sh_room_leave`: the room as it now is, in each of its conversations.
pub fn event(state: &AppState, handle: &Handle, event: &Value) {
    note(state, handle, &event["room"]);
}

/// A room as Slack describes it now - in an event, or in the huddle's own message read from history.
pub fn note(state: &AppState, handle: &Handle, v: &Value) {
    let Some(room) = parse_room(v) else { return };
    let ended = v["has_ended"].as_bool().unwrap_or(false) || room.participants.is_empty();
    let channels: Vec<String> = v["channels"].as_array().into_iter().flatten().filter_map(|c| c.as_str().map(str::to_string)).collect();
    // People in it not known yet are learned, then it is said again.
    let unknown: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        room.participants.iter().filter(|u| !world.users.contains_key(*u)).cloned().collect()
    };
    let mut was_going = false;
    {
        let mut all = rooms().lock().unwrap_or_else(|e| e.into_inner());
        let mine = all.entry(handle.account_id.clone()).or_default();
        for c in &channels {
            if ended {
                // Only this huddle: an old one read from history does not end the one going on now.
                if mine.get(c).is_some_and(|r| r.id == room.id) {
                    was_going = true;
                    mine.remove(c);
                }
            } else {
                mine.insert(c.clone(), room.clone());
            }
        }
    }
    tell(state, handle, &channels);
    // Everybody has left: its message says so now, where Slack changes it only some minutes later.
    if was_going && !room.thread.is_empty() {
        let (state, handle, ts) = (state.clone(), handle.clone(), room.thread.clone());
        let channels = channels.clone();
        tokio::spawn(async move {
            for channel in channels {
                let Ok(page) = handle.api.call("conversations.history", &[("channel", channel.clone()), ("latest", ts.clone()), ("inclusive", "true".into()), ("limit", "1".into())]).await else { continue };
                let mut m = page["messages"][0].clone();
                if m["ts"].as_str() == Some(ts.as_str()) && m["room"].is_object() {
                    m["room"]["has_ended"] = json!(true);
                    messages::update(&state, &handle, &channel, &m);
                }
            }
        });
    }
    if !unknown.is_empty() {
        let (state, handle) = (state.clone(), handle.clone());
        tokio::spawn(async move {
            super::people::learn(&handle, unknown).await;
            tell(&state, &handle, &channels);
        });
    }
}

/// The title of a huddle's card while it goes.
const GOING_ON: &str = "Huddle going on";

/// On connecting: the huddles last heard of are forgotten, and those whose message still says they are going on are read
/// again - so one that began or ended while this was away is shown as it is.
pub async fn refresh(state: &AppState, handle: &Handle) {
    let before: Vec<String> = rooms().lock().unwrap_or_else(|e| e.into_inner()).remove(&handle.account_id).map(|r| r.into_keys().collect()).unwrap_or_default();
    tell(state, handle, &before);
    for buffer in state.runtime.list_buffers().into_iter().filter(|b| b.account_id == handle.account_id) {
        let Some(channel) = buffer.remote_id.clone() else { continue };
        let kept = state.store.get_backlog(&buffer.id, 0, 300).unwrap_or_default();
        for m in kept.iter().filter(|m| m.embeds.iter().any(|e| e.title.as_deref() == Some(GOING_ON))) {
            let Ok(page) = handle.api.call("conversations.history", &[("channel", channel.clone()), ("latest", m.id.clone()), ("inclusive", "true".into()), ("limit", "1".into())]).await else { continue };
            if page["messages"][0]["ts"].as_str() == Some(m.id.as_str()) {
                messages::update(state, handle, &channel, &page["messages"][0]);
            }
        }
    }
}

fn tell(state: &AppState, handle: &Handle, channels: &[String]) {
    for c in channels {
        if let Some(buffer) = messages::buffer_of(state, &handle.account_id, c) {
            state.events.emit("stoatVoice", json!({ "accountId": handle.account_id, "bufferId": buffer.id, "members": members(handle, c) }));
        }
        ring(state, handle, c);
    }
}

/// Where a conversation's huddle is in Slack's web app.
pub fn web_address(team: &str, channel: &str) -> String {
    format!("https://app.slack.com/huddle/{team}/{channel}")
}

/// The card of a huddle's message (`huddle_thread`): who was in it and for how long, and the way to it while it goes.
pub fn huddle_card(handle: &Handle, channel: &str, m: &Value) -> Option<Embed> {
    let room = &m["room"];
    if room.is_null() {
        return None;
    }
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    // Slack leaves a room everybody left unended for a while: with nobody in it, it is over - but it says so too of one
    // begun this moment.
    let begun = room["date_start"].as_i64().unwrap_or(0);
    let deserted = room["participants"].as_array().is_some_and(|p| p.is_empty()) && chrono::Utc::now().timestamp() - begun > 60;
    let ended = deserted || room["has_ended"].as_bool().unwrap_or(false) || room["date_end"].as_i64().unwrap_or(0) > 0;
    let who: Vec<String> = room["participant_history"].as_array().or(room["participants"].as_array()).into_iter().flatten().filter_map(|u| u.as_str()).map(|u| world.name_of(u)).collect();
    let length = match (room["date_start"].as_i64(), room["date_end"].as_i64()) {
        (Some(a), Some(b)) if b > a => Some(format!("{} min", ((b - a) + 59) / 60)),
        _ => None,
    };
    let mut description = if who.is_empty() { String::new() } else { format!("With {}", who.join(", ")) };
    if let Some(l) = length.filter(|_| ended) {
        description = format!("{description} · {l}").trim_start_matches(" · ").to_string();
    }
    Some(Embed {
        kind: Some("call".into()),
        title: Some(if ended { "Huddle ended".into() } else { GOING_ON.into() }),
        description: (!description.is_empty()).then_some(description),
        cta: (!ended).then(|| EmbedLink { label: "Open the huddle in Slack".into(), url: Some(web_address(&world.team.id, channel)) }),
        ..Default::default()
    })
}

/// A call made with another app (`blocks` of type `call`, from `calls.add`): its name and the link to join it.
pub fn call_card(block: &Value) -> Option<Embed> {
    let call = &block["call"]["v1"];
    if call.is_null() {
        return None;
    }
    let url = call["join_url"].as_str().filter(|u| u.starts_with("https://")).map(str::to_string);
    let ended = call["date_end"].as_i64().unwrap_or(0) > 0;
    let app = call["app_icon_urls"].is_object().then(|| block["app_name"].as_str().or(call["app_name"].as_str()).unwrap_or("").to_string()).filter(|a| !a.is_empty());
    Some(Embed {
        kind: Some("call".into()),
        title: Some(call["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("A call").to_string()),
        provider: app,
        description: Some(if ended { "The call has ended".into() } else { "A call going on".into() }),
        cta: url.filter(|_| !ended).map(|u| EmbedLink { label: "Join the call".into(), url: Some(u) }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huddle_room_is_read() {
        let r = parse_room(&json!({ "id": "R1", "participants": ["U1", "U2"], "participants_camera_on": ["U2"], "participants_screenshare_on": [], "thread_root_ts": "1.2", "date_start": 5, "channels": ["C1"] })).unwrap();
        assert_eq!((r.participants.len(), r.camera.clone(), r.thread.as_str()), (2, vec!["U2".to_string()], "1.2"));
        assert!(parse_room(&json!({})).is_none());
    }

    #[test]
    fn a_call_from_another_app_is_a_card_with_its_link() {
        let card = call_card(&json!({ "type": "call", "call": { "v1": { "name": "Standup", "join_url": "https://zoom.us/j/123", "date_end": 0 } } })).unwrap();
        assert_eq!(card.title.as_deref(), Some("Standup"));
        assert_eq!(card.cta.and_then(|c| c.url).as_deref(), Some("https://zoom.us/j/123"));
        let ended = call_card(&json!({ "type": "call", "call": { "v1": { "name": "x", "join_url": "https://zoom.us/j/1", "date_end": 9 } } })).unwrap();
        assert!(ended.cta.is_none());
        let unsafe_link = call_card(&json!({ "type": "call", "call": { "v1": { "join_url": "javascript:x" } } })).unwrap();
        assert!(unsafe_link.cta.is_none());
    }

    #[test]
    fn a_huddle_opens_in_slacks_web_app() {
        assert_eq!(web_address("T1", "C1"), "https://app.slack.com/huddle/T1/C1");
    }
}
