//! People: who they are (learned as messages and lists name them), who is in a conversation, who is here (presence),
//! the card for a person, the account's own status, and a direct message opened with somebody.
//!
//! Slack's presence is `active` or `away`; the websocket tells a client of the people it subscribed to
//! (`presence_sub`, which names them all at once and replaces the last list) as they change, several at once
//! (`batch_presence_aware`). The people subscribed to are those of the direct messages and of the member list the window
//! opened last. Beside presence somebody may put an emoji and a few words, for a while (a custom status), and may have
//! paused notifications (do not disturb).

use super::world::{self, User};
use super::{events, media, messages, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, Result};
use futures::StreamExt;
use serde_json::{json, Value};

/// A presence as the window's words have it.
pub fn status_word(presence: &str) -> &'static str {
    match presence {
        "active" => "online",
        "away" => "idle",
        _ => "offline",
    }
}

/// Keeps people Slack described.
pub fn absorb(handle: &Handle, users: &[Value]) {
    let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    for u in users {
        if let Some(user) = world::parse_user(u) {
            let presence = world.users.get(&user.id).map(|u| u.presence.clone()).filter(|p| !p.is_empty()).unwrap_or(user.presence.clone());
            world.users.insert(user.id.clone(), User { presence, ..user });
        }
    }
}

/// Learns people not known yet, eight at a time (`users.info` is one person; Slack's own app asks the same way).
pub async fn learn(handle: &Handle, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let found: Vec<Value> = futures::stream::iter(ids)
        .map(|id| {
            let api = handle.api.clone();
            async move { api.call("users.info", &[("user", id)]).await.ok().map(|v| v["user"].clone()) }
        })
        .buffer_unordered(8)
        .filter_map(|v| async move { v })
        .collect()
        .await;
    absorb(handle, &found);
}

/// Who the account knows, read at load: the workspace's people, as far as a sensible list goes (a big organisation's
/// are learned as they come up instead).
pub async fn load_people(handle: &Handle) {
    match handle.api.paged("users.list", &[("limit", "200".into())], "members", 2000).await {
        Ok(list) => absorb(handle, &list),
        Err(e) => tracing::debug!("slack[{}]: the list of people: {e}", handle.account_id),
    }
}

/// The people whose presence the window shows: the other person of every direct message, and the member list opened
/// last.
fn shown_people(state: &AppState, handle: &Handle) -> Vec<String> {
    let own = handle.own_id();
    let mut ids: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.conversations.values().filter(|c| c.kind == world::Kind::Im).map(|c| c.user.clone()).collect()
    };
    let watched = WATCHED.lock().unwrap_or_else(|e| e.into_inner()).get(&handle.account_id).cloned();
    if let Some(list) = watched.and_then(|b| state.runtime.get_presence(&b)) {
        ids.extend(list.as_array().into_iter().flatten().take(500).filter_map(|m| m["userId"].as_str().map(str::to_string)));
    }
    ids.push(own);
    ids.sort();
    ids.dedup();
    ids
}

static WATCHED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, String>>> = std::sync::LazyLock::new(Default::default);

/// The most people asked after at once where Slack does not send presence (it answers fifty such questions a minute).
const ASKED_AFTER: usize = 40;

/// Tells the websocket whose presence to send. An account connected through a Slack app is sent none, and asks.
pub fn subscribe_presence(state: &AppState, handle: &Handle) {
    let ids = shown_people(state, handle);
    if handle.api.session().cookie.is_empty() {
        let (state, handle) = (state.clone(), handle.clone());
        tokio::spawn(async move {
            for id in ids.into_iter().take(ASKED_AFTER) {
                let Ok(v) = handle.api.call("users.getPresence", &[("user", id.clone())]).await else { return };
                let known = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get(&id).map(|u| u.presence.clone());
                if known.as_deref() != v["presence"].as_str() {
                    presence_event(&state, &handle, &json!({ "user": id, "presence": v["presence"] }));
                }
            }
        });
        return;
    }
    let _ = handle.socket.send(json!({ "type": "presence_sub", "ids": ids }).to_string());
}

/// The window opened this conversation's member list: its people are the ones whose presence is sent.
pub fn watch_members(state: &AppState, handle: &Handle, buffer_id: &str) {
    WATCHED.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.account_id.clone(), buffer_id.to_string());
    subscribe_presence(state, handle);
}

/// The window opened this conversation before the account was connected.
pub fn opened_early(buffer: &crate::model::Buffer) {
    WATCHED.lock().unwrap_or_else(|e| e.into_inner()).insert(buffer.account_id.clone(), buffer.id.clone());
}

/// On connecting: the conversation the window has open gets its people and what was said in it.
pub fn fill_open(state: &AppState, handle: &Handle) {
    let watched = WATCHED.lock().unwrap_or_else(|e| e.into_inner()).get(&handle.account_id).cloned();
    let Some(buffer) = watched.and_then(|b| state.runtime.get_buffer(&b)) else { return };
    let (state, handle) = (state.clone(), handle.clone());
    tokio::spawn(async move {
        if let Err(e) = refresh_members(&state, &handle, &buffer).await {
            tracing::debug!("slack members: {e}");
        }
        subscribe_presence(&state, &handle);
        if super::messages::first_opened(&handle, &buffer.id) {
            if let Err(e) = super::messages::history(&state, &handle, &buffer, None).await {
                tracing::debug!("slack history: {e:#}");
            }
        }
    });
}

fn activity(user: &User) -> Value {
    if user.status_text.is_empty() && user.status_emoji.is_empty() {
        return Value::Null;
    }
    if user.status_expiration > 0 && user.status_expiration < chrono::Utc::now().timestamp() {
        return Value::Null;
    }
    let shown = super::emoji::char_of(user.status_emoji.trim_matches(':')).unwrap_or_default();
    json!({ "kind": "custom", "text": format!("{shown} {}", user.status_text).trim() })
}

/// What role somebody holds in the workspace, as Slack names it.
pub fn role_of(user: &User) -> Option<&'static str> {
    if user.primary_owner {
        Some("Primary Owner")
    } else if user.owner {
        Some("Workspace Owner")
    } else if user.admin {
        Some("Workspace Admin")
    } else if user.ultra_restricted {
        Some("Single-channel guest")
    } else if user.restricted {
        Some("Multi-channel guest")
    } else if user.bot || user.app_user {
        Some("App")
    } else {
        None
    }
}

/// One person as a member-list entry.
pub fn entry(handle: &Handle, user: &User) -> Value {
    let dnd = super::own::in_dnd(&handle.world.lock().unwrap_or_else(|e| e.into_inner()), &user.id);
    let status = if dnd { "dnd" } else { status_word(&user.presence) };
    let role = role_of(user);
    json!({
        "nick": user.shown(),
        "username": user.name,
        "userId": user.id,
        "prefix": if user.admin || user.owner { "@" } else { "" },
        "away": status == "offline",
        "status": status,
        "activity": activity(user),
        "bot": user.bot,
        "avatarUrl": user.image.as_deref().and_then(|u| media::public(&handle.account_id, media::AVATARS, u)),
        "roles": role.map(|r| vec![r]).unwrap_or_default(),
    })
}

/// The most people drawn in one list.
const LISTED: usize = 1000;

/// Lists the people of a conversation and tells the window.
pub async fn refresh_members(state: &AppState, handle: &Handle, buffer: &Buffer) -> Result<usize> {
    let channel = buffer.remote_id.as_deref().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let ids: Vec<String> = handle.api.paged("conversations.members", &[("channel", channel.to_string()), ("limit", "200".into())], "members", LISTED).await.map_err(|e| anyhow!("{e}"))?.into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
    let missing: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        ids.iter().filter(|id| !world.users.contains_key(*id)).cloned().collect()
    };
    learn(handle, missing).await;
    let total = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.conversations.get(channel).map(|c| c.members as usize).filter(|n| *n >= ids.len()).unwrap_or(ids.len())
    };
    let users: Vec<User> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        ids.iter().filter_map(|id| world.users.get(id).cloned()).filter(|u| !u.deleted).collect()
    };
    let list = Value::Array(users.iter().map(|u| entry(handle, u)).collect());
    state.runtime.set_presence(&buffer.id, list.clone());
    state.runtime.set_presence_total(&buffer.id, total);
    state.events.emit("presenceChange", json!({ "bufferId": buffer.id, "members": list, "total": total }));
    Ok(total)
}

/// Somebody joined or left a conversation whose member list the window holds: they are added or taken off it (and
/// learned first, where not known yet).
pub fn member_moved(state: &AppState, handle: &Handle, buffer_id: &str, user_id: &str, joined: bool) {
    let Some(existing) = state.runtime.get_presence(buffer_id) else { return };
    let mut members: Vec<Value> = existing.as_array().cloned().unwrap_or_default();
    let total = state.runtime.get_presence_total(buffer_id).unwrap_or(members.len());
    let had = members.iter().any(|m| m["userId"].as_str() == Some(user_id));
    if joined == had {
        return;
    }
    let total = if joined { total + 1 } else { total.saturating_sub(1) };
    if !joined {
        members.retain(|m| m["userId"].as_str() != Some(user_id));
        let list = Value::Array(members);
        state.runtime.set_presence(buffer_id, list.clone());
        state.runtime.set_presence_total(buffer_id, total);
        state.events.emit("presenceChange", json!({ "bufferId": buffer_id, "members": list, "total": total }));
        return;
    }
    let (state, handle, buffer_id, user_id) = (state.clone(), handle.clone(), buffer_id.to_string(), user_id.to_string());
    tokio::spawn(async move {
        let known = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.contains_key(&user_id);
        if !known {
            learn(&handle, vec![user_id.clone()]).await;
        }
        let Some(user) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get(&user_id).cloned() else { return };
        let mut members: Vec<Value> = state.runtime.get_presence(&buffer_id).and_then(|v| v.as_array().cloned()).unwrap_or_default();
        if members.iter().any(|m| m["userId"].as_str() == Some(user_id.as_str())) {
            return;
        }
        members.push(entry(&handle, &user));
        let list = Value::Array(members);
        state.runtime.set_presence(&buffer_id, list.clone());
        state.runtime.set_presence_total(&buffer_id, total);
        state.events.emit("presenceChange", json!({ "bufferId": buffer_id, "members": list, "total": total }));
    });
}

/// Somebody's presence or profile changed: wherever they are listed, so they are now.
pub fn person_changed(state: &AppState, handle: &Handle, user_id: &str) {
    let Some(user) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get(user_id).cloned() else { return };
    if user_id == handle.own_id() {
        let dnd = super::own::in_dnd(&handle.world.lock().unwrap_or_else(|e| e.into_inner()), user_id);
        state.runtime.set_account_status(&handle.account_id, chosen_status(dnd, handle.world.lock().unwrap_or_else(|e| e.into_inner()).manual_away));
        state.runtime.set_account_status_text(&handle.account_id, &user.status_text);
    }
    for buffer in state.runtime.list_buffers() {
        if buffer.account_id != handle.account_id {
            continue;
        }
        let Some(existing) = state.runtime.get_presence(&buffer.id) else { continue };
        let Some(members) = existing.as_array() else { continue };
        if !members.iter().any(|m| m["userId"].as_str() == Some(user_id)) {
            continue;
        }
        let updated: Vec<Value> = members.iter().map(|m| if m["userId"].as_str() == Some(user_id) { entry(handle, &user) } else { m.clone() }).collect();
        let list = json!(updated);
        state.runtime.set_presence(&buffer.id, list.clone());
        state.events.emit("presenceChange", json!({ "bufferId": buffer.id, "members": list }));
    }
    // A direct message with them that has no list yet gets one.
    let dms: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.conversations.values().filter(|c| c.kind == world::Kind::Im && c.user == user_id).map(|c| c.id.clone()).collect()
    };
    for c in dms {
        if let Some(b) = messages::buffer_of(state, &handle.account_id, &c).filter(|b| state.runtime.get_presence(&b.id).is_none()) {
            set_dm_presence(state, handle, &b.id, user_id);
        }
    }
}

/// A direct message's own member list is its other person, so the window can draw their presence beside it.
pub fn set_dm_presence(state: &AppState, handle: &Handle, buffer_id: &str, user_id: &str) {
    let Some(user) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get(user_id).cloned() else { return };
    let list = json!([entry(handle, &user)]);
    state.runtime.set_presence(buffer_id, list.clone());
    state.runtime.set_presence_total(buffer_id, 1);
    state.events.emit("presenceChange", json!({ "bufferId": buffer_id, "members": list, "total": 1 }));
}

/// The websocket said somebody's presence changed (one, or several at once).
pub fn presence_event(state: &AppState, handle: &Handle, event: &Value) {
    let presence = event["presence"].as_str().unwrap_or("");
    let mut ids: Vec<String> = event["users"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(str::to_string)).collect();
    if let Some(u) = event["user"].as_str() {
        ids.push(u.to_string());
    }
    for id in &ids {
        if let Some(u) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get_mut(id) {
            u.presence = presence.to_string();
        }
        person_changed(state, handle, id);
    }
}

/// Sets the account's presence (`auto` or `away`) and, with `text`, its custom status (an empty text clears it). Do
/// not disturb is Slack's snooze, for a day; any other status ends a snooze.
pub async fn apply_status(state: &AppState, handle: &Handle, status: &str, text: Option<&str>) -> Result<()> {
    if status == "dnd" {
        let minutes = state.accounts.get_slack(&handle.account_id).map(|a| a.dnd_minutes).filter(|m| *m > 0).unwrap_or(24 * 60);
        super::own::snooze(state, handle, minutes).await?;
    } else if matches!(status, "online" | "idle" | "away" | "offline" | "invisible") {
        let snoozing = {
            let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
            world.dnd.get(&world.own_id).is_some_and(|d| d.snooze_until > chrono::Utc::now().timestamp())
        };
        if snoozing {
            super::own::end_dnd(state, handle, false).await?;
        }
    }
    let presence = match status {
        "online" | "dnd" => Some("auto"),
        "idle" | "away" | "offline" | "invisible" => Some("away"),
        _ => None,
    };
    if let Some(p) = presence {
        handle.api.call("users.setPresence", &[("presence", p.into())]).await.map_err(|e| anyhow!("{e}"))?;
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).manual_away = p == "away";
        here(state, handle);
    }
    if let Some(text) = text {
        set_custom_status(handle, if text.trim().is_empty() { "" } else { ":speech_balloon:" }, text, 0).await?;
    }
    Ok(())
}

/// What the person chose to be, as far as Slack knows: being found quiet is not a choice, and must not be kept as one.
fn chosen_status(dnd: bool, manual_away: bool) -> &'static str {
    match (dnd, manual_away) {
        (true, _) => "dnd",
        (_, true) => "idle",
        _ => "online",
    }
}

/// Whether the person set themselves away before this connection.
pub async fn load_own_presence(state: &AppState, handle: &Handle) {
    let Ok(v) = handle.api.call("users.getPresence", &[]).await else { return };
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).manual_away = v["manual_away"].as_bool().unwrap_or(false);
    person_changed(state, handle, &handle.own_id());
}

/// Says the person is here, as Slack's own apps do while they are used: without it Slack shows them away. Nothing is
/// said while they are not, and Slack finds that out for itself - setting them away would stay until they undid it.
pub fn here(state: &AppState, handle: &Handle) {
    if !state.runtime.user_idle() && !handle.world.lock().unwrap_or_else(|e| e.into_inner()).manual_away {
        let _ = handle.socket.send(json!({ "type": "tickle" }).to_string());
    }
}

/// Sets the account's custom status: an emoji (`:name:`), the words, and when it ends (unix seconds; 0 never).
pub async fn set_custom_status(handle: &Handle, emoji: &str, text: &str, until: i64) -> Result<()> {
    let profile = json!({ "status_text": text.chars().take(100).collect::<String>(), "status_emoji": if text.is_empty() && emoji.is_empty() { "" } else { emoji }, "status_expiration": until });
    handle.api.call("users.profile.set", &[("profile", profile.to_string())]).await.map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

/// The person a card is for: the id the window gave, somebody by handle, or the other person of a direct message.
fn target_of(state: &AppState, handle: &Handle, buffer_id: &str, user_id: &str) -> Option<String> {
    if world::is_slack_id(user_id) {
        return Some(user_id.to_string());
    }
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(u) = world.users.values().find(|u| u.name == user_id || u.shown() == user_id) {
        return Some(u.id.clone());
    }
    let buffer = state.runtime.get_buffer(buffer_id)?;
    let c = world.conversations.get(buffer.remote_id.as_deref()?)?;
    (c.kind == world::Kind::Im).then(|| c.user.clone())
}

/// The card for a person: their names, picture, presence, title, pronouns, local time, the workspace's own fields.
pub async fn profile(state: &AppState, account_id: &str, buffer_id: &str, who: &str, user_id: &str) -> Value {
    let mut card = crate::profile::pending("slack", account_id, who);
    card["pending"] = json!(false);
    let Some(handle) = state.runtime.slack_handle(account_id) else { return card };
    let Some(target) = target_of(state, &handle, buffer_id, user_id) else { return card };
    card["id"] = json!(target);
    let (one, two, three) = ([("user", target.clone())], [("user", target.clone())], [("user", target.clone()), ("include_labels", "true".to_string())]);
    let (info, presence, prof) = tokio::join!(handle.api.call("users.info", &one), handle.api.call("users.getPresence", &two), handle.api.call("users.profile.get", &three));
    if let Ok(info) = &info {
        absorb(&handle, &[info["user"].clone()]);
    }
    if let Ok(p) = &presence {
        if let Some(u) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get_mut(&target) {
            u.presence = p["presence"].as_str().unwrap_or("").to_string();
        }
    }
    let Some(user) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get(&target).cloned() else { return card };
    card["name"] = json!(user.shown());
    card["handle"] = json!(format!("@{}", user.name));
    card["status"] = json!(status_word(&user.presence));
    crate::profile::set(&mut card, "avatarUrl", user.image_big.as_deref().or(user.image.as_deref()).and_then(|u| media::public(account_id, media::AVATARS, u)).map(|u| json!(u)));
    crate::profile::set(&mut card, "activity", Some(activity(&user)).filter(|a| !a.is_null()));
    if !user.real_name.is_empty() && user.real_name != user.shown() {
        crate::profile::note(&mut card, "Full name", user.real_name.clone());
    }
    if !user.title.is_empty() {
        crate::profile::note(&mut card, "Title", user.title.clone());
    }
    if !user.pronouns.is_empty() {
        crate::profile::note(&mut card, "Pronouns", user.pronouns.clone());
    }
    if !user.tz.is_empty() {
        let label = if user.tz_label.is_empty() { user.tz.replace('_', " ") } else { format!("{} ({})", user.tz_label, user.tz.replace('_', " ")) };
        crate::profile::note(&mut card, "Time zone", label);
    }
    if !user.email.is_empty() {
        crate::profile::note(&mut card, "Email", user.email.clone());
    }
    if !user.phone.is_empty() {
        crate::profile::note(&mut card, "Phone", user.phone.clone());
    }
    if let Some(role) = role_of(&user) {
        crate::profile::note(&mut card, "Role", role);
    }
    if user.deleted {
        crate::profile::note(&mut card, "Account", "Deactivated");
    }
    // The workspace's own profile fields, labelled as it labels them.
    if let Ok(p) = prof {
        for (_, f) in p["profile"]["fields"].as_object().into_iter().flatten() {
            let value = f["alt"].as_str().filter(|a| !a.is_empty()).or(f["value"].as_str()).unwrap_or("");
            let label = f["label"].as_str().unwrap_or("");
            if !value.is_empty() && !label.is_empty() {
                crate::profile::note(&mut card, label, value.to_string());
            }
        }
    }
    card
}

/// Opens (or makes) the direct message with somebody (an id, or a handle), and answers its buffer.
pub async fn open_dm(state: &AppState, handle: &Handle, user: &str) -> Result<String> {
    let user = user.trim().trim_start_matches('@');
    let target = if world::is_slack_id(user) {
        user.to_string()
    } else {
        let known = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.values().find(|u| !u.deleted && (u.name == user || u.display_name == user || u.real_name == user)).map(|u| u.id.clone());
        match known {
            Some(id) => id,
            None if user.contains('@') => {
                let found = handle.api.call("users.lookupByEmail", &[("email", user.to_string())]).await.map_err(|e| anyhow!("{e}"))?;
                found["user"]["id"].as_str().ok_or_else(|| anyhow!("nobody in this workspace has that email"))?.to_string()
            }
            None => return Err(anyhow!("nobody in this workspace is called {user}")),
        }
    };
    open_with(state, handle, &[target]).await
}

/// Opens (or makes) a direct message with one person, or a group message with several.
pub async fn open_with(state: &AppState, handle: &Handle, users: &[String]) -> Result<String> {
    let opened = handle.api.call("conversations.open", &[("users", users.join(",")), ("return_im", "true".into())]).await.map_err(|e| anyhow!("{e}"))?;
    let id = opened["channel"]["id"].as_str().ok_or_else(|| anyhow!("Slack did not say where that conversation is"))?.to_string();
    events::fetch_conversation(state, handle, &id).await;
    messages::buffer_of(state, &handle.account_id, &id).map(|b| b.id).ok_or_else(|| anyhow!("the conversation did not come up"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn being_found_quiet_is_not_a_choice() {
        assert_eq!(chosen_status(false, false), "online");
        assert_eq!(chosen_status(false, true), "idle");
        assert_eq!(chosen_status(true, true), "dnd");
    }

    #[test]
    fn presence_is_said_in_the_windows_words() {
        assert_eq!(status_word("active"), "online");
        assert_eq!(status_word("away"), "idle");
        assert_eq!(status_word(""), "offline");
    }

    #[test]
    fn a_role_is_named_as_slack_names_it() {
        assert_eq!(role_of(&User { primary_owner: true, owner: true, admin: true, ..Default::default() }), Some("Primary Owner"));
        assert_eq!(role_of(&User { admin: true, ..Default::default() }), Some("Workspace Admin"));
        assert_eq!(role_of(&User { restricted: true, ultra_restricted: true, ..Default::default() }), Some("Single-channel guest"));
        assert_eq!(role_of(&User::default()), None);
    }
}
