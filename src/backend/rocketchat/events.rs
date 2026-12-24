//! Rocket.Chat DDP realtime event dispatch and server rail / buffer mapping.

use super::ddp::DdpMessage;
use super::messages;
use super::world::{Room, RoomKind};
use super::Handle;
use crate::model::BufferGroup;
use crate::state::AppState;
use serde_json::json;

const TYPING_FOR_MS: u64 = 8_000;

/// Rail group ID for a Rocket.Chat server.
pub fn server_rail_id(account_id: &str) -> String {
    format!("{account_id}|server")
}

/// Register the Rocket.Chat server on moho's server rail.
pub fn register_server_rail(state: &AppState, handle: &Handle) {
    state.runtime.upsert_buffer_group(
        state,
        BufferGroup {
            id: server_rail_id(&handle.account_id),
            account_id: handle.account_id.clone(),
            service: "rocketchat".to_string(),
            kind: "guild".to_string(),
            name: handle.server.site_name.clone(),
            icon_url: None,
            position: 0,
            pending: false,
        },
    );
}

/// Register or update a single Rocket.Chat room as a moho buffer.
pub fn register_room(state: &AppState, handle: &Handle, room: &Room) {
    if !room.open && room.kind != RoomKind::Direct {
        return;
    }
    let account_id = &handle.account_id;
    let (title, is_muted) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let muted = room.muted_usernames.iter().any(|u| u == &world.own_username);
        (world.room_title(room), muted)
    };
    let kind = if room.kind == RoomKind::Direct { "dm" } else { "channel" };

    let existing = state
        .runtime
        .list_buffers()
        .into_iter()
        .find(|b| b.account_id == *account_id && b.remote_id.as_deref() == Some(room.id.as_str()));
    let fresh = existing.is_none();

    let buffer = match existing {
        Some(found) if found.name == title => state.runtime.ensure_buffer(state, account_id, &title, kind),
        Some(found) => {
            state.runtime.rename_buffer(state, account_id, &found.name, &title, kind);
            state
                .runtime
                .get_buffer(&crate::model::buffer_id(account_id, &title))
                .unwrap_or(found)
        }
        None => state.runtime.ensure_buffer(state, account_id, &title, kind),
    };

    state.runtime.set_buffer_remote_id(state, &buffer.id, &room.id);

    if room.kind == RoomKind::Direct {
        state
            .runtime
            .set_buffer_category(state, &buffer.id, Some("Direct Messages"), 0);
    } else {
        state
            .runtime
            .set_buffer_group(state, &buffer.id, &server_rail_id(account_id));
        let (category, rank) = if room.team_main {
            ("Teams", 100)
        } else if room.prid.is_some() {
            ("Discussions", 300)
        } else if room.kind == RoomKind::Livechat {
            ("Omnichannel", 500)
        } else if room.kind == RoomKind::Group {
            ("Private Groups", 200)
        } else {
            ("Channels", 150)
        };
        state
            .runtime
            .set_buffer_category(state, &buffer.id, Some(category), rank);
    }

    // Topic + announcement banner
    let topic_banner = match (
        room.announcement.as_deref().filter(|s| !s.is_empty()),
        room.topic.as_deref().filter(|s| !s.is_empty()),
        room.description.as_deref().filter(|s| !s.is_empty()),
    ) {
        (Some(ann), Some(top), _) => Some(format!("[Announcement] {ann} — {top}")),
        (Some(ann), None, _) => Some(format!("[Announcement] {ann}")),
        (None, Some(top), _) => Some(top.to_string()),
        (None, None, Some(desc)) => Some(desc.to_string()),
        _ => None,
    };
    if let Some(t) = topic_banner {
        state.runtime.set_buffer_topic(state, &buffer.id, &t);
    }

    // Read-only or archived or muted reason
    let ro_reason = if room.archived {
        Some("This room is archived.".to_string())
    } else if is_muted {
        Some("You are muted in this room.".to_string())
    } else if room.read_only && !room.roles.iter().any(|r| r == "owner" || r == "moderator") {
        Some("This room is read-only.".to_string())
    } else {
        None
    };
    state.runtime.set_buffer_read_only(state, &buffer.id, ro_reason.as_deref());

    // Encryption badge
    if room.encrypted {
        state.runtime.set_buffer_encrypted(state, &buffer.id, true);
    }

    // Icon for Teams / Discussions / Private Groups / Federated
    let icon = if room.team_main {
        Some("groups")
    } else if room.prid.is_some() {
        Some("forum")
    } else if room.federated {
        Some("public")
    } else if room.kind == RoomKind::Group {
        Some("lock")
    } else {
        None
    };
    state.runtime.set_buffer_name_icon(state, &buffer.id, icon);

    // Unread & mention badges
    if fresh && (room.unread > 0 || room.alert) {
        let mentions = room.user_mentions.saturating_add(room.group_mentions);
        state
            .runtime
            .set_buffer_unread(state, &buffer.id, room.unread.max(1), mentions);
    }
}

/// Dispatch an incoming DDP `changed` event from Rocket.Chat streams.
pub fn handle_ddp(state: &AppState, handle: &Handle, msg: DdpMessage) {
    let DdpMessage::Changed {
        collection,
        event_name,
        args,
        ..
    } = msg
    else {
        return;
    };

    match collection.as_str() {
        "stream-room-messages" => {
            for arg in &args {
                messages::record(state, handle, arg);
            }
        }
        "stream-notify-user" => {
            let suffix = event_name.split('/').nth(1).unwrap_or("");
            match suffix {
                "rooms-changed" => {
                    if let (Some(action), Some(room_val)) = (args.first().and_then(|v| v.as_str()), args.get(1)) {
                        if action == "removed" {
                            if let Some(rid) = room_val["_id"].as_str() {
                                handle.world.lock().unwrap_or_else(|e| e.into_inner()).rooms.remove(rid);
                            }
                        } else {
                            let room = {
                                let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                                world.merge_room_json(room_val).and_then(|rid| world.rooms.get(&rid).cloned())
                            };
                            if let Some(room) = room {
                                // Auto-unwrap newly received E2EKey if user's E2EE keypair is already unlocked.
                                if let Some(enc_key) = room.e2e_key.as_deref() {
                                    let mut e2ee = handle.e2ee.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(priv_key) = e2ee.private_key.as_ref() {
                                        if let Ok((kid, ks)) = super::e2ee::unwrap_room_key(enc_key, priv_key) {
                                            e2ee.room_keys.insert(room.id.clone(), (kid, ks));
                                        }
                                    }
                                }
                                register_room(state, handle, &room);
                                super::connect::subscribe_room(handle, &room.id);
                            }
                        }
                    }
                }
                "subscriptions-changed" => {
                    if let (Some(action), Some(sub_val)) = (args.first().and_then(|v| v.as_str()), args.get(1)) {
                        if action == "removed" {
                            if let Some(rid) = sub_val["rid"].as_str() {
                                handle.world.lock().unwrap_or_else(|e| e.into_inner()).rooms.remove(rid);
                            }
                        } else {
                            let room = {
                                let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                                world.merge_subscription_json(sub_val).and_then(|rid| world.rooms.get(&rid).cloned())
                            };
                            if let Some(room) = room {
                                // Auto-unwrap newly received E2EKey if user's E2EE keypair is already unlocked.
                                if let Some(enc_key) = room.e2e_key.as_deref() {
                                    let mut e2ee = handle.e2ee.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(priv_key) = e2ee.private_key.as_ref() {
                                        if let Ok((kid, ks)) = super::e2ee::unwrap_room_key(enc_key, priv_key) {
                                            e2ee.room_keys.insert(room.id.clone(), (kid, ks));
                                        }
                                    }
                                }
                                register_room(state, handle, &room);
                                super::connect::subscribe_room(handle, &room.id);
                                if room.unread == 0 && !room.alert {
                                    if let Some(buf) = messages::buffer_of(state, &handle.account_id, &room.id) {
                                        state.runtime.set_buffer_unread(state, &buf.id, 0, 0);
                                    }
                                }
                            }
                        }
                    }
                }
                "e2ekeyRequest" => {
                    // args: [rid, keyId] — distribute Ks to members without key in background
                    if let Some(rid) = args.first().and_then(|v| v.as_str()).map(str::to_string) {
                        let h = handle.clone();
                        tokio::spawn(async move {
                            let _ = h.distribute_room_keys(&rid).await;
                        });
                    }
                }
                "webrtc" => {
                    // Native 1:1 WebRTC signaling (SDP offer/answer, ICE candidate)
                    state.events.emit(
                        "rocketchatWebrtcSignal",
                        json!({
                            "accountId": handle.account_id,
                            "payload": args,
                        }),
                    );
                }
                "video-conference" => super::calls::heard(state, handle, &args),
                "otr" => {
                    // Legacy OTR handshake / notice
                    state.events.emit(
                        "rocketchatOtrNotice",
                        json!({
                            "accountId": handle.account_id,
                            "payload": args,
                        }),
                    );
                }
                "message" => {
                    // Ephemeral / system message directed to the user
                    for arg in &args {
                        messages::record(state, handle, arg);
                    }
                }
                _ => {}
            }
        }
        "stream-notify-room" => {
            let mut parts = event_name.split('/');
            let rid = parts.next().unwrap_or("");
            let kind = parts.next().unwrap_or("");
            match kind {
                "typing" | "user-activity" => {
                    let username = args.first().and_then(|v| v.as_str()).unwrap_or("");
                    let own = handle.world.lock().unwrap_or_else(|e| e.into_inner()).own_username.clone();
                    if username.is_empty() || username == own {
                        return;
                    }
                    let is_typing = args
                        .get(1)
                        .and_then(|v| {
                            v.as_bool().or_else(|| {
                                v.as_array()
                                    .map(|a| a.iter().any(|x| x.as_str() == Some("user-typing")))
                            })
                        })
                        .unwrap_or(false);
                    if let Some(buf) = messages::buffer_of(state, &handle.account_id, rid) {
                        if is_typing {
                            state.events.emit(
                                "typing",
                                json!({ "accountId": handle.account_id, "bufferId": buf.id, "nicks": [username], "expiresInMs": TYPING_FOR_MS }),
                            );
                        } else {
                            state.events.emit(
                                "typing",
                                json!({ "accountId": handle.account_id, "bufferId": buf.id, "nicks": [], "expiresInMs": 0 }),
                            );
                        }
                    }
                }
                "deleteMessage" => {
                    if let (Some(mid), Some(buf)) = (
                        args.first().and_then(|v| v["_id"].as_str()),
                        messages::buffer_of(state, &handle.account_id, rid),
                    ) {
                        let _ = state.store.delete_message(&buf.id, mid);
                        state.events.emit(
                            "messageDeleted",
                            json!({ "bufferId": buf.id, "id": mid }),
                        );
                    }
                }
                // A conference call of this room changed: somebody joined, it was answered, it is over.
                "videoconf" => super::calls::changed(state, handle, args.first().and_then(|v| v.as_str()).unwrap_or("")),
                "deleteMessageBulk" => {
                    if let Some(buf) = messages::buffer_of(state, &handle.account_id, rid) {
                        delete_in_bulk(state, handle, &buf.id, args.first().unwrap_or(&serde_json::Value::Null));
                    }
                }
                _ => {}
            }
        }
        "stream-notify-logged" => match event_name.as_str() {
            "user-status" => {
                // args: [[uid, username, status_num, statusText, ...]]
                if let Some(arr) = args.first().and_then(|v| v.as_array()) {
                    let uid = arr.first().and_then(|v| v.as_str()).unwrap_or("");
                    let username = arr.get(1).and_then(|v| v.as_str()).unwrap_or("");
                    let status_num = arr.get(2).and_then(|v| v.as_i64()).unwrap_or(0);
                    let status_text = arr.get(3).and_then(|v| v.as_str()).unwrap_or("");
                    let status = match status_num {
                        1 => "online",
                        2 => "away",
                        3 => "busy",
                        _ => "offline",
                    };
                    let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                    if !uid.is_empty() {
                        let entry = world.users.entry(uid.to_string()).or_default();
                        entry.id = uid.to_string();
                        if !username.is_empty() {
                            entry.username = username.to_string();
                        }
                        entry.status = status.to_string();
                        entry.status_text = status_text.to_string();
                    }
                }
            }
            "Users:NameChanged" => {
                if let Some(u) = args.first() {
                    if let (Some(uid), Some(name)) = (u["_id"].as_str(), u["name"].as_str()) {
                        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = world.users.get_mut(uid) {
                            entry.name = Some(name.to_string());
                        }
                    }
                }
            }
            "updateEmojiCustom" => {
                // Refresh custom emoji source in background
                let s = state.clone();
                let h = handle.clone();
                tokio::spawn(async move {
                    let _ = super::media::sync_custom_emoji(&s, &h).await;
                });
            }
            "roles-change" => {
                if let Some(ev) = args.first() {
                    let _ = ev; // Roles updated on next member fetch or room-change
                }
            }
            _ => {}
        },
        _ => {}
    }
}

/// Takes off what a prune or the room's retention rule deleted, each message told like any other deletion.
fn delete_in_bulk(state: &AppState, handle: &Handle, buffer_id: &str, detail: &serde_json::Value) {
    let gone = match bulk_of(detail) {
        Bulk::Nothing => return,
        Bulk::Ids(ids) => ids,
        Bulk::Span { after, until, users, keep_system } => {
            let Ok(held) = state.store.messages_between(buffer_id, after, until, i64::MAX) else { return };
            let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
            held.into_iter()
                .filter(|m| !(keep_system && m.kind == "system"))
                .filter(|m| users.is_empty() || m.sender_id.as_deref().and_then(|id| world.users.get(id)).is_some_and(|u| users.contains(&u.username)))
                .map(|m| m.id)
                .collect()
        }
    };
    for id in gone {
        let _ = state.store.delete_message(buffer_id, &id);
        state.events.emit("messageDeleted", json!({ "bufferId": buffer_id, "id": id }));
    }
}

/// What a `deleteMessageBulk` notice says is gone.
#[derive(Debug, PartialEq)]
pub enum Bulk {
    /// Nothing this end can be sure of.
    Nothing,
    Ids(Vec<String>),
    /// Everything after one second up to another, by these usernames (none named: by anybody).
    Span { after: i64, until: i64, users: Vec<String>, keep_system: bool },
}

/// Reads a `deleteMessageBulk` notice (Rocket.Chat's `StreamerEvents`: ids go before the time span). A prune of files
/// only leaves the messages, and one that spares pinned messages does not say which those are, so neither deletes
/// here. The marker of a discussion is a system line, so one that spares discussions leaves those lines.
pub fn bulk_of(detail: &serde_json::Value) -> Bulk {
    let words = |key: &str| -> Vec<String> { detail[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect() };
    if detail["filesOnly"].as_bool() == Some(true) {
        return Bulk::Nothing;
    }
    let ids = words("ids");
    if !ids.is_empty() {
        return Bulk::Ids(ids);
    }
    let millis = |key: &str| {
        let v = &detail["ts"][key];
        v["$date"].as_i64().or_else(|| v.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|t| t.timestamp_millis()))
    };
    // Messages are held by the second: one at the edge of the span is deleted only when its whole second is inside.
    let from = millis("$gte").or_else(|| millis("$gt").map(|t| t + 1)).map(|t| t.div_euclid(1000) + i64::from(t.rem_euclid(1000) != 0));
    let to = millis("$lte").or_else(|| millis("$lt").map(|t| t - 1)).map(|t| (t + 1).div_euclid(1000) - 1);
    let Some(until) = to.filter(|_| detail["excludePinned"].as_bool() != Some(true)) else { return Bulk::Nothing };
    Bulk::Span { after: from.unwrap_or(0) - 1, until, users: words("users"), keep_system: detail["ignoreDiscussion"].as_bool() == Some(true) }
}
