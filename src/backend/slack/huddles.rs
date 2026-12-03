//! Huddles: who is in one, and where it is.
//!
//! Slack says a huddle started, changed and ended over the websocket (`sh_room_join`, `sh_room_update`,
//! `sh_room_leave`), each with the room: its conversations, who is in it, whose camera and screen are on, and the thread
//! its chat is kept in. That is drawn as the conversation's call (the window's list of who is in a call beside it).
//! Joining one with sound and pictures is Slack's own media service (its "free_willy" backend), which moho does not
//! speak; the huddle opens in Slack's web app instead. A call made with another app (Zoom, Meet, Teams) is a card with
//! its link.

use super::{media, messages, Handle};
use crate::model::{Embed, EmbedLink};
use crate::state::AppState;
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
    {
        let mut all = rooms().lock().unwrap_or_else(|e| e.into_inner());
        let mine = all.entry(handle.account_id.clone()).or_default();
        for c in &channels {
            if ended {
                // Only this huddle: an old one read from history does not end the one going on now.
                if mine.get(c).is_some_and(|r| r.id == room.id) {
                    mine.remove(c);
                }
            } else {
                mine.insert(c.clone(), room.clone());
            }
        }
    }
    tell(state, handle, &channels);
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
    let ended = room["has_ended"].as_bool().unwrap_or(false) || room["date_end"].as_i64().unwrap_or(0) > 0;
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
