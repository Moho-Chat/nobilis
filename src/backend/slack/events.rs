//! The first load, which makes the rail and the conversations, and what the websocket says after it: messages, edits,
//! deletions, reactions, conversations joined, left and renamed, people's presence, somebody typing, a conversation read
//! elsewhere.
//!
//! The workspace is a group on the rail; its channels are filed under the person's own sidebar sections, in their order
//! (`users.channelSections.list`, which Slack's own apps read); direct and group messages are under headings of their own.
//! What is unread is what the account's other apps say (`client.counts`), so a conversation read on the phone is read
//! here too.

use super::world::{self, Conversation, Kind};
use super::{media, messages, people, Handle};
use crate::model::BufferGroup;
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashSet;

/// How long somebody's "typing" lasts without another: Slack sends one every few seconds while they type.
const TYPING_FOR_MS: u64 = 6000;

/// The most conversations read at load.
const MOST_CONVERSATIONS: usize = 5000;

/// What an event means for the connection.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Carry,
    /// The session was ended.
    SignedOut,
}

/// The rail entry for the workspace.
pub fn rail_id(account_id: &str, team_id: &str) -> String {
    format!("{account_id}|team:{team_id}")
}

/// The workspace on the rail, with its name and icon.
fn register_team(state: &AppState, handle: &Handle) {
    let team = handle.world.lock().unwrap_or_else(|e| e.into_inner()).team.clone();
    if team.id.is_empty() {
        return;
    }
    state.runtime.upsert_buffer_group(
        state,
        BufferGroup {
            id: rail_id(&handle.account_id, &team.id),
            account_id: handle.account_id.clone(),
            service: "slack".to_string(),
            kind: "guild".to_string(),
            name: team.name.clone(),
            icon_url: team.icon.as_deref().and_then(|u| media::public(&handle.account_id, media::AVATARS, u)),
            position: 0,
            pending: false,
        },
    );
}

/// What a name is in the list: the title, told apart by the end of its id where another conversation already has it.
fn unique_name(state: &AppState, account_id: &str, wanted: &str, id: &str) -> String {
    let taken = state.runtime.list_buffers().into_iter().any(|b| b.account_id == account_id && b.name == wanted && b.remote_id.as_deref() != Some(id));
    if taken {
        format!("{wanted} ({})", &id[id.len().saturating_sub(4)..])
    } else {
        wanted.to_string()
    }
}

/// A conversation's buffer: made if it is not there, renamed if it was called something else, filed under the workspace
/// and its section, and told whether the account may write in it and what is unread.
pub fn register_conversation(state: &AppState, handle: &Handle, c: &Conversation) {
    let account_id = &handle.account_id;
    let (wanted, read_only, filed, avatar, count, muted, team_id) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let title = world.title_of(c).replace('/', "∕");
        let avatar = (c.kind == Kind::Im).then(|| world.users.get(&c.user).and_then(|u| u.image.clone())).flatten();
        (title, world.read_only(c), world.filed(&c.id), avatar, world.counts.get(&c.id).cloned(), (world.muted.contains(&c.id), super::own::level_of(world.loudness.get(&c.id))), world.team.id.clone())
    };
    let kind = if c.kind == Kind::Im { "dm" } else { "channel" };
    let existing = messages::buffer_of(state, account_id, &c.id);
    let name = unique_name(state, account_id, &wanted, &c.id);
    let buffer = match existing {
        // Through ensure_buffer even when it is there: that is what confirms a conversation put back from the last run.
        Some(found) if found.name == name => state.runtime.ensure_buffer(state, account_id, &name, kind),
        Some(found) => {
            state.runtime.rename_buffer(state, account_id, &found.name, &name, kind);
            state.runtime.get_buffer(&crate::model::buffer_id(account_id, &name)).unwrap_or(found)
        }
        None => state.runtime.ensure_buffer(state, account_id, &name, kind),
    };
    state.runtime.set_buffer_remote_id(state, &buffer.id, &c.id);
    let latest = world::ts_seconds(&c.latest).unwrap_or(c.created);
    // Under the workspace, as Slack's sidebar has everything; a direct message is on the shared page as well.
    state.runtime.set_buffer_group(state, &buffer.id, &rail_id(account_id, &team_id));
    if c.is_personal() {
        let heading = if c.kind == Kind::Mpim { "Group Messages" } else { "Direct Messages" };
        state.runtime.set_buffer_category(state, &buffer.id, Some(heading), -latest);
    } else {
        match &filed {
            Some((heading, place)) => state.runtime.set_buffer_category(state, &buffer.id, Some(heading), *place),
            None => state.runtime.set_buffer_category(state, &buffer.id, Some("Channels"), 900_000),
        }
    }
    state.runtime.set_buffer_read_only(state, &buffer.id, read_only);
    let (muted, level) = muted;
    // Announced in one of the organisation's workspaces, not in each.
    let level = if c.org_shared && elsewhere(state, handle, &c.id) { crate::notify::NotifyLevel::Mute } else { level };
    state.runtime.set_notify_level(state, &buffer.id, level, level);
    let topic = if c.topic.is_empty() { &c.purpose } else { &c.topic };
    let topic = handle.world.lock().map(|w| super::mrkdwn::to_markdown(topic, &super::Named(&w))).unwrap_or_default();
    state.runtime.set_buffer_topic(state, &buffer.id, &topic);
    // A private channel is marked with a lock, as Slack's sidebar marks it; an archived one with a box; one shared with
    // another organisation with Slack Connect's two squares.
    let icon = if c.archived {
        Some("inventory_2")
    } else if c.ext_shared || c.pending_shared {
        Some("share")
    } else if c.kind == Kind::Private {
        Some("lock")
    } else {
        None
    };
    state.runtime.set_buffer_name_icon(state, &buffer.id, icon);
    if let Some(url) = avatar.and_then(|u| media::public(account_id, media::AVATARS, &u)) {
        state.runtime.set_buffer_avatar(state, &buffer.id, &url);
    }
    if c.kind == Kind::Im {
        people::set_dm_presence(state, handle, &buffer.id, &c.user);
    }
    // What the account's other apps say is unread is the truth at load; a muted conversation counts only mentions.
    if let Some(count) = count {
        let mentions = count.mentions.max(0) as u32;
        let unread = if count.has_unreads && !muted { mentions.max(1) } else { 0 };
        state.runtime.set_buffer_unread(state, &buffer.id, unread.max(mentions), mentions);
    }
}

/// Reads the account's conversations, people, sections and what is unread, and makes the rail from them; and reads back
/// what was said while away in the conversations already held (on a first connection as much as on a later one).
pub async fn load(state: &AppState, handle: &Handle, _again: bool) {
    let account_id = &handle.account_id;
    let api = &handle.api;
    if let Ok(t) = api.call("team.info", &[]).await {
        if let Some(team) = world::parse_team(&t["team"]) {
            handle.world.lock().unwrap_or_else(|e| e.into_inner()).team = team;
        }
    }
    let list = api.paged("users.conversations", &[("types", "public_channel,private_channel,mpim,im".into()), ("exclude_archived", "true".into()), ("limit", "200".into())], "channels", MOST_CONVERSATIONS).await;
    let conversations: Vec<Conversation> = match list {
        Ok(l) => l.iter().filter_map(world::parse_conversation).collect(),
        Err(e) => {
            tracing::warn!("slack[{account_id}]: listing the conversations: {e}");
            Vec::new()
        }
    };
    // A direct message with somebody whose account is gone is left out, as Slack's sidebar leaves it.
    let mut seen = HashSet::new();
    let conversations: Vec<Conversation> = conversations.into_iter().filter(|c| seen.insert(c.id.clone())).collect();
    people::load_people(handle).await;
    // The people of direct messages the list did not hold (another organisation's, a big workspace's).
    let missing: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        conversations.iter().filter(|c| c.kind == Kind::Im && !world.users.contains_key(&c.user)).map(|c| c.user.clone()).chain(std::iter::once(world.own_id.clone()).filter(|o| !world.users.contains_key(o))).collect()
    };
    people::learn(handle, missing).await;
    let counts = api.call("client.counts", &[("thread_counts_by_channel", "false".into()), ("org_wide_aware", "true".into())]).await.map(|v| world::parse_counts(&v)).unwrap_or_default();
    let sections = api.call("users.channelSections.list", &[]).await.map(|v| world::parse_sections(&v)).unwrap_or_default();
    super::own::load_notifications(handle).await;
    let groups = api.call("usergroups.list", &[("include_users", "true".into())]).await.map(|v| {
        v["usergroups"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                Some(world::UserGroup {
                    id: g["id"].as_str()?.to_string(),
                    handle: g["handle"].as_str().unwrap_or("").to_string(),
                    users: g["users"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(str::to_string)).collect(),
                })
            })
            .map(|g| (g.id.clone(), g))
            .collect()
    });
    {
        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        // The latest message and the read position, where the count knows them and the list did not say.
        let mut conversations = conversations.clone();
        for c in conversations.iter_mut() {
            if let Some(count) = counts.get(&c.id) {
                if c.latest.is_empty() {
                    c.latest = count.latest.clone();
                }
                if c.last_read.is_empty() {
                    c.last_read = count.last_read.clone();
                }
            }
        }
        world.limit_asked.clear();
        world.opened.clear();
        world.conversations = conversations.into_iter().map(|c| (c.id.clone(), c)).collect();
        world.counts = counts;
        world.sections = sections;
        if let Ok(groups) = groups {
            world.groups = groups;
        }
    }
    register_all(state, handle);
    // What another of the organisation's workspaces shares with this one is now announced once.
    for other in siblings(state, handle) {
        register_all(state, &other);
    }
    super::emoji::load(state, handle).await;
    super::own::load_dnd(state, handle).await;
    people::load_own_presence(state, handle).await;
    super::drafts::load(handle).await;
    super::features::load(state, handle).await;
    // What was said while this was away (closed, or between connections) in the conversations already held: read back
    // now, so the history kept has no hole for paging back to step over.
    let (state, handle) = (state.clone(), handle.clone());
    tokio::spawn(async move {
        if let Err(e) = super::shared::refresh(&state, &handle).await {
            tracing::debug!("slack[{}]: invitations: {e}", handle.account_id);
        }
        super::huddles::refresh(&state, &handle).await;
        catch_up(&state, &handle).await;
    });
    tracing::info!("slack[{account_id}]: {} conversations", seen.len());
}

/// After a reconnect: what was said meanwhile in the conversations already held, where Slack says there is something
/// newer than the newest kept.
async fn catch_up(state: &AppState, handle: &Handle) {
    let conversations: Vec<Conversation> = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.values().cloned().collect();
    for c in conversations {
        let Some(buffer) = messages::buffer_of(state, &handle.account_id, &c.id) else { continue };
        let newest = state.store.newest_message_id(&buffer.id).ok().flatten().filter(|id| id.contains('.'));
        let Some(newest) = newest else { continue };
        // Nothing said since the newest kept. Not by `latest`, which passes over what does not make a channel unread.
        let updated = handle.world.lock().unwrap_or_else(|e| e.into_inner()).counts.get(&c.id).map(|n| n.updated.clone()).unwrap_or_default();
        if !updated.is_empty() && !world::ts_after(&updated, &newest) {
            continue;
        }
        if let Err(e) = messages::catch_up(state, handle, &buffer, &newest).await {
            tracing::debug!("slack[{}]: catching up: {e}", handle.account_id);
        }
    }
}

/// What the workspace is and offers, as the window reads it.
pub fn workspace_facts(handle: &Handle) -> Value {
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    let me = world.me().cloned().unwrap_or_default();
    json!({
        "accountId": handle.account_id,
        "teamId": world.team.id,
        "name": world.team.name,
        "domain": world.team.domain,
        "url": handle.api.base(),
        "plan": world.team.plan,
        "enterprise": (!world.team.enterprise_id.is_empty()).then(|| json!({ "id": world.team.enterprise_id, "name": world.team.enterprise_name })),
        "can": world.features.facts(),
        "role": people::role_of(&me),
        "admin": me.admin || me.owner || me.primary_owner,
        "conversations": world.conversations.len(),
        "sections": world.sections.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
    })
}

/// Tells the window what the workspace is and offers.
pub fn tell_workspace(state: &AppState, handle: &Handle) {
    state.events.emit("slackWorkspace", workspace_facts(handle));
}

/// The person's other accounts in the same Enterprise Grid organisation (Slack gives one person one id across it).
fn siblings(state: &AppState, handle: &Handle) -> Vec<Handle> {
    let of = |h: &Handle| {
        let w = h.world.lock().unwrap_or_else(|e| e.into_inner());
        (w.own_id.clone(), w.team.enterprise_id.clone())
    };
    let me = of(handle);
    if me.1.is_empty() {
        return Vec::new();
    }
    state.runtime.all_slack_handles().into_iter().filter(|h| h.account_id != handle.account_id && of(h) == me).collect()
}

/// Whether a conversation is also in another of the organisation's workspaces, one that comes before this.
fn elsewhere(state: &AppState, handle: &Handle, id: &str) -> bool {
    siblings(state, handle).iter().any(|h| h.account_id < handle.account_id && h.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.contains_key(id))
}

/// The rail and every conversation, from what the world holds; and anything the account no longer has, taken away.
pub fn register_all(state: &AppState, handle: &Handle) {
    let account_id = &handle.account_id;
    let (conversations, own_name, team_id) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let list: Vec<Conversation> = world.conversations.values().filter(|c| !c.archived || c.kind != Kind::Im).cloned().collect();
        (list, world.me().map(|u| u.shown()).unwrap_or_default(), world.team.id.clone())
    };
    if !own_name.is_empty() {
        state.runtime.set_own_identity(account_id, &own_name);
    }
    register_team(state, handle);
    tell_workspace(state, handle);
    for c in &conversations {
        register_conversation(state, handle, c);
    }
    let present: HashSet<String> = conversations.iter().map(|c| c.id.clone()).collect();
    for buffer in state.runtime.list_buffers() {
        if buffer.account_id == *account_id && buffer.remote_id.as_ref().is_some_and(|r| !present.contains(r)) {
            state.runtime.remove_buffer(state, &buffer.id);
        }
    }
    let rail = rail_id(account_id, &team_id);
    for group in state.runtime.list_buffer_groups() {
        if group.account_id == *account_id && group.service == "slack" && group.id != rail {
            state.runtime.remove_buffer_group(state, &group.id);
        }
    }
}

/// A conversation the account has just come to see (joined, invited to, a new direct message): read and registered.
pub async fn fetch_conversation(state: &AppState, handle: &Handle, id: &str) {
    let Ok(v) = handle.api.call("conversations.info", &[("channel", id.to_string())]).await else { return };
    adopt(state, handle, &v["channel"]).await;
}

/// A conversation as Slack described it, kept and registered (its person learned first).
async fn adopt(state: &AppState, handle: &Handle, v: &Value) {
    let Some(c) = world::parse_conversation(v) else { return };
    if handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.get(&c.id).is_some_and(|kept| kept.updated > c.updated) {
        return;
    }
    let missing: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        (c.kind == Kind::Im && !world.users.contains_key(&c.user)).then(|| c.user.clone()).into_iter().collect()
    };
    people::learn(handle, missing).await;
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.insert(c.id.clone(), c.clone());
    register_conversation(state, handle, &c);
    super::emoji::publish(state, handle);
}

/// A conversation the account left or lost.
fn drop_conversation(state: &AppState, handle: &Handle, id: &str) {
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.remove(id);
    if let Some(buffer) = messages::buffer_of(state, &handle.account_id, id) {
        state.runtime.remove_buffer(state, &buffer.id);
    }
}

/// The sidebar sections read again, and the channels filed again.
async fn refile(state: &AppState, handle: &Handle) {
    let Ok(v) = handle.api.call("users.channelSections.list", &[]).await else { return };
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).sections = world::parse_sections(&v);
    register_all(state, handle);
}

fn typing(state: &AppState, handle: &Handle, channel: &str, user: &str) {
    let (own, name) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        (world.own_id.clone(), world.name_of(user))
    };
    if user == own {
        return;
    }
    if let Some(buffer) = messages::buffer_of(state, &handle.account_id, channel) {
        state.events.emit("typing", json!({ "accountId": handle.account_id, "bufferId": buffer.id, "nicks": [name], "expiresInMs": TYPING_FOR_MS }));
    }
}

/// A conversation read up to `ts` on another app: unread no more, if that is as far as it goes.
fn read_elsewhere(state: &AppState, handle: &Handle, channel: &str, ts: &str, unread_left: i64) {
    let caught_up = {
        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let c = world.conversations.get_mut(channel);
        let latest = c.as_ref().map(|c| c.latest.clone()).unwrap_or_default();
        if let Some(c) = c {
            c.last_read = ts.to_string();
        }
        unread_left == 0 || latest.is_empty() || !world::ts_after(&latest, ts)
    };
    if !caught_up {
        return;
    }
    if let Some(buffer) = messages::buffer_of(state, &handle.account_id, channel) {
        state.runtime.set_buffer_unread(state, &buffer.id, 0, 0);
        state.events.emit("bufferRead", json!({ "accountId": handle.account_id, "bufferId": buffer.id }));
    }
}

/// Runs something that asks Slack, apart from the websocket's reading (which must never wait on a request).
fn later<F>(state: &AppState, handle: &Handle, work: impl FnOnce(AppState, Handle) -> F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(work(state.clone(), handle.clone()));
}

/// A message event, by its subtype.
fn message(state: &AppState, handle: &Handle, event: &Value) {
    let account_id = &handle.account_id;
    let channel = event["channel"].as_str().unwrap_or("").to_string();
    match event["subtype"].as_str() {
        // An edit, a reply's count, a link's preview arriving, a thread's first message deleted while its replies stay.
        Some("message_changed") => messages::update(state, handle, &channel, &event["message"]),
        Some("message_deleted") => {
            if let (Some(ts), Some(buffer)) = (event["deleted_ts"].as_str(), messages::buffer_of(state, account_id, &channel)) {
                state.runtime.delete_message(state, &buffer.id, ts);
            }
        }
        Some("message_replied") => messages::update(state, handle, &channel, &event["message"]),
        _ if event["hidden"].as_bool() == Some(true) => {}
        _ => {
            let m = event.clone();
            // Slack says over its websocket that an invitation came only by having Slackbot say so.
            if m["user"].as_str() == Some("USLACKBOT") && channel.starts_with('D') {
                later(state, handle, |state, handle| async move {
                    let _ = super::shared::refresh(&state, &handle).await;
                });
            }
            // The newest message, for what is unread and the order of direct messages.
            if let Some(ts) = m["ts"].as_str() {
                if let Some(c) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.get_mut(&channel) {
                    c.latest = ts.to_string();
                }
            }
            let known_author = m["user"].as_str().is_none_or(|u| handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.contains_key(u));
            let unknown_conversation = messages::buffer_of(state, account_id, &channel).is_none();
            if known_author && !unknown_conversation {
                messages::record(state, handle, &channel, &m);
                bump_reply_count(state, handle, &channel, &m);
            } else {
                // Its author (or its conversation: a direct message somebody just began) is learned first.
                later(state, handle, move |state, handle| async move {
                    if unknown_conversation {
                        fetch_conversation(&state, &handle, &channel).await;
                    }
                    messages::learn_people(&handle, std::slice::from_ref(&m)).await;
                    messages::record(&state, &handle, &channel, &m);
                    bump_reply_count(&state, &handle, &channel, &m);
                });
            }
        }
    }
}

/// A reply heard live moves its thread's count on.
fn bump_reply_count(state: &AppState, handle: &Handle, channel: &str, m: &Value) {
    let (Some(ts), Some(root)) = (m["ts"].as_str(), m["thread_ts"].as_str()) else { return };
    if ts == root {
        return;
    }
    let Some(buffer) = messages::buffer_of(state, &handle.account_id, channel) else { return };
    let count = {
        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let (n, newest) = world.replies.entry(root.to_string()).or_default();
        // Slack may have counted it already, on the thread's first message.
        if !newest.is_empty() && !world::ts_after(ts, newest) {
            return;
        }
        *n += 1;
        *newest = ts.to_string();
        *n
    };
    state.events.emit("threadCount", json!({ "bufferId": buffer.id, "id": root, "count": count }));
}

/// One event from the websocket.
pub fn handle(state: &AppState, handle: &Handle, event: &Value) -> Outcome {
    let Some(kind) = event["type"].as_str() else { return Outcome::Carry };
    let account_id = &handle.account_id;
    let channel_of = || event["channel"].as_str().or(event["channel"]["id"].as_str()).or(event["item"]["channel"].as_str()).unwrap_or("").to_string();
    match kind {
        "message" => message(state, handle, event),
        "reaction_added" | "reaction_removed" => {
            let item = &event["item"];
            if let (Some(ts), Some(name), Some(buffer)) = (item["ts"].as_str(), event["reaction"].as_str(), messages::buffer_of(state, account_id, item["channel"].as_str().unwrap_or(""))) {
                let me = event["user"].as_str() == Some(handle.own_id().as_str());
                let shown = super::emoji::shown(handle, name);
                state.runtime.update_reaction(state, &buffer.id, ts, &shown, me, kind == "reaction_added");
            }
        }
        "user_typing" => {
            if let Some(user) = event["user"].as_str() {
                typing(state, handle, &channel_of(), user);
            }
        }
        "channel_marked" | "im_marked" | "group_marked" | "mpim_marked" => {
            let left = event["unread_count_display"].as_i64().or(event["unread_count"].as_i64()).unwrap_or(0);
            read_elsewhere(state, handle, &channel_of(), event["ts"].as_str().unwrap_or(""), left);
        }
        "presence_change" => people::presence_event(state, handle, event),
        "manual_presence_change" => {
            let own = handle.own_id();
            let away = event["presence"].as_str() == Some("away");
            {
                let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                world.manual_away = away;
                if let Some(u) = world.users.get_mut(&own) {
                    u.presence = if away { "away".into() } else { "active".into() };
                }
            }
            people::person_changed(state, handle, &own);
        }
        "user_change" | "team_join" | "user_profile_changed" => {
            let user = event["user"].clone();
            if let Some(id) = user["id"].as_str().map(str::to_string) {
                people::absorb(handle, &[user]);
                people::person_changed(state, handle, &id);
                // A direct message is named by its person.
                let dms: Vec<Conversation> = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.values().filter(|c| c.kind == Kind::Im && c.user == id).cloned().collect();
                for c in dms {
                    register_conversation(state, handle, &c);
                }
            }
        }
        "channel_joined" | "group_joined" | "im_created" | "mpim_joined" => {
            let v = event["channel"].clone();
            if v.is_object() && v["id"].is_string() && !v["is_im"].as_bool().unwrap_or(false) {
                later(state, handle, move |state, handle| async move { adopt(&state, &handle, &v).await });
            } else {
                let id = channel_of();
                later(state, handle, move |state, handle| async move { fetch_conversation(&state, &handle, &id).await });
            }
        }
        "im_open" | "group_open" | "mpim_open" => {
            let id = channel_of();
            if messages::buffer_of(state, account_id, &id).is_none() {
                later(state, handle, move |state, handle| async move { fetch_conversation(&state, &handle, &id).await });
            }
        }
        "channel_left" | "group_left" | "im_close" | "group_close" | "mpim_close" | "channel_deleted" | "group_deleted" => drop_conversation(state, handle, &channel_of()),
        "member_joined_channel" | "member_left_channel" => {
            let channel = channel_of();
            let own = event["user"].as_str() == Some(handle.own_id().as_str());
            if own && kind == "member_left_channel" {
                drop_conversation(state, handle, &channel);
            } else if own {
                later(state, handle, move |state, handle| async move { fetch_conversation(&state, &handle, &channel).await });
            } else if let Some(buffer) = messages::buffer_of(state, account_id, &channel) {
                // Said from the event itself: Slack's own list of members lags it by a moment.
                if let Some(user) = event["user"].as_str() {
                    people::member_moved(state, handle, &buffer.id, user, kind == "member_joined_channel");
                }
            }
        }
        "channel_rename" | "group_rename" | "channel_archive" | "channel_unarchive" | "group_archive" | "group_unarchive" | "channel_convert_to_private" | "channel_convert_to_public" | "channel_updated" | "channel_shared" | "channel_unshared" => {
            let id = channel_of();
            let said = event["updates"].clone();
            if handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.contains_key(&id) {
                later(state, handle, move |state, handle| async move {
                    // What the event says is newer than what Slack may still answer just after it.
                    let Ok(mut v) = handle.api.call("conversations.info", &[("channel", id)]).await else { return };
                    for (k, value) in said.as_object().into_iter().flatten().filter(|(k, _)| ["is_private", "properties", "updated", "name"].contains(&k.as_str())) {
                        v["channel"][k] = value.clone();
                    }
                    adopt(&state, &handle, &v["channel"]).await;
                });
            }
        }
        "pin_added" | "pin_removed" => {
            if let Some(buffer) = messages::buffer_of(state, account_id, &channel_of()) {
                super::extra::announce_pins(state, handle, &buffer);
            }
        }
        "star_added" | "star_removed" | "saved_item_added" | "saved_item_removed" | "saved_item_changed" => {
            let ts = event["item"]["message"]["ts"].as_str().or(event["item"]["ts"].as_str()).or(event["ts"].as_str()).map(str::to_string);
            if let Some(ts) = ts {
                let added = kind.ends_with("added");
                {
                    let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                    if added {
                        world.saved.insert(ts);
                    } else if kind.ends_with("removed") {
                        world.saved.remove(&ts);
                    }
                }
                let ids: Vec<String> = handle.world.lock().unwrap_or_else(|e| e.into_inner()).saved.iter().cloned().collect();
                state.events.emit("slackSaved", json!({ "accountId": account_id, "ids": ids }));
            }
        }
        // Said from the event itself: `emoji.list` lags a new emoji by a while.
        "emoji_changed" => match event["subtype"].as_str() {
            Some("add") => {
                if let (Some(name), Some(value)) = (event["name"].as_str(), event["value"].as_str()) {
                    handle.world.lock().unwrap_or_else(|e| e.into_inner()).emoji.insert(name.to_string(), value.to_string());
                    super::emoji::publish(state, handle);
                }
            }
            Some("remove") => {
                {
                    let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                    for name in event["names"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                        world.emoji.remove(name);
                    }
                }
                super::emoji::publish(state, handle);
            }
            _ => later(state, handle, |state, handle| async move { super::emoji::load(&state, &handle).await }),
        },
        "pref_change" => {
            if event["name"].as_str() == Some("all_notifications_prefs") {
                let raw = match &event["value"] {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                super::own::apply_notifications(handle, &raw);
                register_all(state, handle);
            }
        }
        "sh_room_join" | "sh_room_update" | "sh_room_leave" => super::huddles::event(state, handle, event),
        "dnd_updated" | "dnd_updated_user" => super::own::dnd_event(state, handle, event),
        "subteam_created" | "subteam_updated" | "subteam_members_changed" => {
            let g = &event["subteam"];
            if let Some(id) = g["id"].as_str() {
                let group = world::UserGroup {
                    id: id.to_string(),
                    handle: g["handle"].as_str().unwrap_or("").to_string(),
                    users: g["users"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(str::to_string)).collect(),
                };
                handle.world.lock().unwrap_or_else(|e| e.into_inner()).groups.insert(id.to_string(), group);
            }
        }
        "feature_access_policies_updated" | "team_plan_change" | "team_pref_change" => super::features::event(state, handle, event),
        "draft_create" | "draft_update" | "draft_delete" | "draft_sent" => super::drafts::event(state, handle, event),
        "team_rename" | "team_icon_change" | "team_domain_change" => {
            later(state, handle, |state, handle| async move {
                if let Ok(t) = handle.api.call("team.info", &[]).await {
                    if let Some(team) = world::parse_team(&t["team"]) {
                        handle.world.lock().unwrap_or_else(|e| e.into_inner()).team = team;
                        register_team(&state, &handle);
                    }
                }
            });
        }
        other if other.starts_with("channel_section") || other.starts_with("channel_sections") => later(state, handle, |state, handle| async move { refile(&state, &handle).await }),
        _ => {}
    }
    Outcome::Carry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workspace_is_one_entry_on_the_rail() {
        assert_eq!(rail_id("slack:T1:U1", "T1"), "slack:T1:U1|team:T1");
    }
}
