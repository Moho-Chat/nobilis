//! Finding, joining, leaving and making channels; and looking after one the account may look after.
//!
//! A channel is joined by its name (`#general`, `general`), its id, or a link to it (`https://acme.slack.com/archives/C...`).
//! The directory is the workspace's public channels (`conversations.list`), searched by name and description.

use super::world::{self, Kind};
use super::{events, features, messages, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

/// The channel id a link or a typed name stands for, where it is said outright.
pub fn id_in(text: &str) -> Option<String> {
    let t = text.trim();
    if world::is_slack_id(t) {
        return Some(t.to_string());
    }
    // `https://<workspace>.slack.com/archives/C.../p...`, or the app's `/client/T.../C...`.
    let url = url::Url::parse(t).ok()?;
    let parts: Vec<&str> = url.path_segments()?.collect();
    parts.iter().skip_while(|p| **p != "archives" && **p != "client").skip(1).find(|p| world::is_slack_id(p) && !p.starts_with('T')).map(|p| p.to_string())
}

/// The workspace's public channels, matched by name and description where `query` says something.
pub async fn directory(handle: &Handle, query: &str) -> Result<Vec<Value>> {
    let list = handle.api.paged("conversations.list", &[("types", "public_channel".into()), ("exclude_archived", "true".into()), ("limit", "1000".into())], "channels", 10_000).await.map_err(|e| anyhow!("{e}"))?;
    let q = query.trim().trim_start_matches('#').to_lowercase();
    let joined: std::collections::HashSet<String> = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.keys().cloned().collect();
    let mut rows: Vec<Value> = list
        .iter()
        .filter_map(world::parse_conversation)
        .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q) || c.purpose.to_lowercase().contains(&q) || c.topic.to_lowercase().contains(&q))
        .map(|c| json!({ "id": c.id, "name": c.name, "topic": if c.purpose.is_empty() { c.topic.clone() } else { c.purpose.clone() }, "members": c.members, "joined": joined.contains(&c.id), "shared": c.ext_shared }))
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r["members"].as_i64().unwrap_or(0)));
    Ok(rows)
}

/// Finds a public channel by name.
async fn find_by_name(handle: &Handle, name: &str) -> Result<String> {
    let wanted = name.trim().trim_start_matches('#').to_lowercase();
    if let Some(id) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.values().find(|c| !c.is_personal() && c.name == wanted).map(|c| c.id.clone()) {
        return Ok(id);
    }
    let list = handle.api.paged("conversations.list", &[("types", "public_channel".into()), ("exclude_archived", "true".into()), ("limit", "1000".into())], "channels", 20_000).await.map_err(|e| anyhow!("{e}"))?;
    list.iter().find(|c| c["name"].as_str() == Some(wanted.as_str())).and_then(|c| c["id"].as_str().map(str::to_string)).ok_or_else(|| anyhow!("there is no public channel called #{wanted} in this workspace"))
}

/// Joins a channel by its name, id or a link to it.
pub async fn join(state: &AppState, handle: &Handle, what: &str) -> Result<()> {
    if let Some((sig, direct)) = super::shared::link_of(what) {
        return super::shared::join(state, handle, &sig, direct).await;
    }
    let id = match id_in(what) {
        Some(id) => id,
        None => find_by_name(handle, what).await?,
    };
    let joined = handle.api.call("conversations.join", &[("channel", id.clone())]).await.map_err(|e| anyhow!("{e}"))?;
    if joined["channel"].is_object() {
        events::fetch_conversation(state, handle, &id).await;
    }
    Ok(())
}

/// Leaves a channel (or closes a direct message: Slack keeps it, the sidebar does not show it).
pub async fn leave(state: &AppState, handle: &Handle, buffer: &Buffer) -> Result<()> {
    let id = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let (kind, general) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.get(&id).map(|c| (c.kind, c.general)).unwrap_or_default();
    if general {
        bail!("nobody can leave the workspace's general channel");
    }
    match kind {
        Kind::Im | Kind::Mpim => {
            handle.api.call("conversations.close", &[("channel", id.clone())]).await.map_err(|e| anyhow!("{e}"))?;
        }
        _ => {
            handle.api.call("conversations.leave", &[("channel", id.clone())]).await.map_err(|e| anyhow!("{e}"))?;
        }
    }
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.remove(&id);
    if let Some(b) = messages::buffer_of(state, &handle.account_id, &id) {
        state.runtime.remove_buffer(state, &b.id);
    }
    Ok(())
}

/// Slack's rule for a channel's name: lowercase letters, numbers, `-` and `_`, at most 80. What was typed is made into
/// one (spaces to `-`), or refused saying why.
pub fn channel_name(typed: &str) -> Result<String> {
    let name: String = typed.trim().trim_start_matches('#').to_lowercase().chars().map(|c| if c.is_whitespace() { '-' } else { c }).collect();
    if name.is_empty() {
        bail!("a channel needs a name");
    }
    if name.chars().count() > 80 {
        bail!("a channel's name is at most 80 characters");
    }
    if let Some(bad) = name.chars().find(|c| !(c.is_alphanumeric() || *c == '-' || *c == '_')) {
        bail!("a channel's name cannot have '{bad}' in it (letters, numbers, - and _)");
    }
    Ok(name)
}

/// Makes a channel, public or private, and opens it.
pub async fn create(state: &AppState, handle: &Handle, name: &str, private: bool) -> Result<String> {
    let name = channel_name(name)?;
    let made = handle.api.call("conversations.create", &[("name", name), ("is_private", private.to_string())]).await.map_err(|e| anyhow!("{e}"))?;
    let id = made["channel"]["id"].as_str().ok_or_else(|| anyhow!("Slack did not say what it made"))?.to_string();
    events::fetch_conversation(state, handle, &id).await;
    messages::buffer_of(state, &handle.account_id, &id).map(|b| b.id).ok_or_else(|| anyhow!("the channel did not come up"))
}

/// A conversation's settings, read fresh: what it is called and says, what it is, who made it, how many are in it, and
/// what the account may try (Slack has the last word, and says no in words).
pub async fn settings(handle: &Handle, buffer: &Buffer) -> Result<Value> {
    let id = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let v = handle.api.call("conversations.info", &[("channel", id.clone()), ("include_num_members", "true".into())]).await.map_err(|e| anyhow!("{e}"))?;
    let c = &v["channel"];
    let parsed = world::parse_conversation(c).ok_or_else(|| anyhow!("Slack did not describe it"))?;
    let (me, creator, can) = {
        let w = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        (w.me().cloned().unwrap_or_default(), c["creator"].as_str().map(|u| w.name_of(u)), w.features.clone())
    };
    let admin = me.admin || me.owner || me.primary_owner;
    let guest = me.restricted || me.ultra_restricted;
    let channel = !parsed.is_personal();
    let made_it = c["creator"].as_str() == Some(me.id.as_str());
    let paid = can.paid();
    let managers = if channel && paid { managers(handle, &id).await } else { Vec::new() };
    // A channel's managers look after it as an admin does.
    let keeper = admin || managers.contains(&me.id);
    let retention = if channel && keeper && can.may(features::RETENTION) { retention(handle, &id).await } else { None };
    let huddles = if channel && keeper && !can.through_app { handle.api.call("channels.prefs.get", &[("channel_id", id.clone()), ("pref_name", "can_huddle".into())]).await.ok().map(|v| v["pref_value"]["enabled"].as_bool().or(v["pref_value"].as_bool()).unwrap_or(true)) } else { None };
    Ok(json!({
        "managers": managers,
        "retention": retention,
        "huddles": huddles,
        "id": id,
        "name": parsed.name,
        "topic": parsed.topic,
        "purpose": parsed.purpose,
        "kind": match parsed.kind { Kind::Public => "public", Kind::Private => "private", Kind::Im => "im", Kind::Mpim => "mpim" },
        "archived": parsed.archived,
        "general": parsed.general,
        "shared": parsed.ext_shared,
        "orgWide": parsed.org_shared,
        "members": c["num_members"].as_i64(),
        "creator": creator,
        "created": parsed.created,
        "posting": posting_of(c),
        "powers": {
            "convert": channel && !parsed.general && keeper && !parsed.archived && !can.through_app,
            "managers": channel && keeper && paid && !parsed.archived,
            "inviteNew": !guest && !can.through_app,
            "inviteGuests": admin && paid,
            "posting": channel && keeper && !parsed.archived && (can.may(features::POSTING) || parsed.general && !can.through_app),
            "share": channel && !guest && !parsed.general && !parsed.archived && can.may(features::SHARE_CHANNEL),
            "rename": channel && !guest && !parsed.general || admin && channel,
            "topic": !guest,
            "archive": channel && !parsed.general && (keeper || made_it),
            "invite": channel && !guest && !parsed.archived,
            "remove": channel && !parsed.general && (admin || made_it || parsed.kind == Kind::Private && !guest),
        },
    }))
}

/// Slack's own name for a channel manager.
const MANAGER: &str = "Rl0A";

/// A channel's managers.
async fn managers(handle: &Handle, id: &str) -> Vec<String> {
    let Ok(v) = handle.api.call("admin.roles.entity.listAssignments", &[("entity_id", id.to_string())]).await else { return Vec::new() };
    v["role_assignments"].as_array().into_iter().flatten().filter(|r| r["role_id"].as_str() == Some(MANAGER)).flat_map(|r| r["users"].as_array().cloned().unwrap_or_default()).filter_map(|u| u.as_str().map(str::to_string)).collect()
}

/// How long a channel keeps its messages: `type` 0 as the workspace does, 1 for `days` days.
async fn retention(handle: &Handle, id: &str) -> Option<Value> {
    let v = handle.api.call("conversations.getRetention", &[("channel", id.to_string())]).await.ok()?;
    let number = |k: &str| v["retention"][k].as_i64().or(v["retention"][k].as_str().and_then(|s| s.parse().ok())).unwrap_or(0);
    Some(json!({ "type": number("retention_type"), "days": number("retention_duration") }))
}

/// Invites somebody new to the workspace by email: a `member`, a `guest` of this channel and any added later, or a guest
/// `here` only. Slack writes to them.
pub async fn invite_new(handle: &Handle, buffer: &Buffer, email: &str, what: &str) -> Result<()> {
    let id = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let email = email.trim();
    if !email.contains('@') || email.contains(char::is_whitespace) {
        bail!("that is not an email address");
    }
    let (kind, flag) = match what {
        "member" => ("regular", None),
        "guest" => ("restricted", Some("restricted")),
        "here" => ("ultra_restricted", Some("ultra_restricted")),
        _ => bail!("say whether they are a member or a guest"),
    };
    let mut args = vec![("invites", json!([{ "email": email, "type": kind, "mode": "manual" }]).to_string()), ("source", "invite_modal".into()), ("channels", id)];
    if let Some(f) = flag {
        args.push((f, "true".into()));
    }
    let v = handle.api.call("users.admin.inviteBulk", &args).await.map_err(|e| anyhow!("{e}"))?;
    match v["invites"][0]["ok"].as_bool() {
        Some(true) => Ok(()),
        _ => bail!("Slack did not invite them: {}", v["invites"][0]["error"].as_str().unwrap_or("no reason given").replace('_', " ")),
    }
}

/// Who may post in a channel, and whether everybody may reply in its threads and call the whole channel (`@channel`).
fn posting_of(c: &Value) -> Value {
    let p = &c["properties"];
    let kinds: Vec<&str> = p["posting_restricted_to"]["type"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let who = if kinds.is_empty() || kinds.contains(&"ra") { "ra" } else if kinds.contains(&"regular") { "regular" } else { "admin" };
    let threads: Vec<&str> = p["threads_restricted_to"]["type"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    json!({
        "who": who,
        "people": p["posting_restricted_to"]["user"].as_array().cloned().unwrap_or_default(),
        "threads": who == "ra" || threads.contains(&"ra"),
        "mentions": !p["at_channel_restricted"].as_bool().unwrap_or(false),
    })
}

/// One change to a conversation's settings: `rename`, `topic`, `purpose`, `archive`, `unarchive`, `private`, `public`,
/// `posting` (what `posting_of` says, changed), `invite` (people by id or handle, comma-separated) or `remove` (one
/// person).
pub async fn change(state: &AppState, handle: &Handle, buffer: &Buffer, what: &str, value: &str) -> Result<()> {
    let id = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let call = |method: &'static str, args: Vec<(&'static str, String)>| async move { handle.api.call(method, &args).await.map_err(|e| anyhow!("{e}")) };
    match what {
        "rename" => {
            call("conversations.rename", vec![("channel", id.clone()), ("name", channel_name(value)?)]).await?;
        }
        "topic" => {
            call("conversations.setTopic", vec![("channel", id.clone()), ("topic", value.chars().take(250).collect())]).await?;
        }
        "purpose" => {
            call("conversations.setPurpose", vec![("channel", id.clone()), ("purpose", value.chars().take(250).collect())]).await?;
        }
        "archive" => {
            call("conversations.archive", vec![("channel", id.clone())]).await?;
        }
        "unarchive" => {
            call("conversations.unarchive", vec![("channel", id.clone())]).await?;
        }
        "private" | "public" => {
            let method = if what == "private" { "conversations.convertToPrivate" } else { "conversations.convertToPublic" };
            call(method, vec![("channel", id.clone())]).await?;
            // Slack says yes at once and does it a moment later.
            for _ in 0..12 {
                let now = call("conversations.info", vec![("channel", id.clone())]).await?;
                if now["channel"]["is_private"].as_bool() == Some(what == "private") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            }
        }
        "posting" => {
            let v: Value = serde_json::from_str(value)?;
            let who = v["who"].as_str().filter(|w| ["ra", "regular", "admin"].contains(w)).ok_or_else(|| anyhow!("say who may post"))?;
            // The people named beside a role are kept; "everyone" names nobody.
            let named: String = v["people"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|u| who != "ra" && world::is_slack_id(u)).map(|u| format!(",user:{u}")).collect();
            let rule = format!("type:{who}{named}");
            let threads = if v["threads"].as_bool().unwrap_or(true) { "type:ra".to_string() } else { rule.clone() };
            let mentions = v["mentions"].as_bool().unwrap_or(true).to_string();
            let prefs = json!({ "who_can_post": rule, "can_thread": threads, "enable_at_here": mentions, "enable_at_channel": mentions });
            call("admin.conversations.setConversationPrefs", vec![("channel_id", id.clone()), ("prefs", prefs.to_string())]).await?;
        }
        "huddles" => {
            call("channels.prefs.set", vec![("channel_id", id.clone()), ("prefs", json!({ "can_huddle": value == "true" }).to_string())]).await?;
        }
        "retention" => {
            let v: Value = serde_json::from_str(value)?;
            let kind = v["type"].as_i64().filter(|k| (0..=1).contains(k)).ok_or_else(|| anyhow!("say how long to keep messages"))?;
            let mut args = vec![("channel", id.clone()), ("retention_type", kind.to_string())];
            if kind == 1 {
                let days = v["days"].as_i64().filter(|d| (1..36_500).contains(d)).ok_or_else(|| anyhow!("say for how many days"))?;
                args.push(("retention_duration", days.to_string()));
            }
            call("conversations.setRetention", args).await?;
        }
        "manager" | "notManager" => {
            let user = user_id_of(handle, value).await?;
            let method = if what == "manager" { "admin.roles.addMembers" } else { "admin.roles.removeMembers" };
            call(method, vec![("role_id", MANAGER.into()), ("role_scopes", json!([id]).to_string()), ("user_ids", json!([user]).to_string())]).await?;
        }
        "invite" => {
            let mut ids = Vec::new();
            for who in value.split(',').map(str::trim).filter(|w| !w.is_empty()) {
                ids.push(user_id_of(handle, who).await?);
            }
            if ids.is_empty() {
                bail!("name somebody to invite");
            }
            call("conversations.invite", vec![("channel", id.clone()), ("users", ids.join(","))]).await?;
        }
        "remove" => {
            let user = user_id_of(handle, value).await?;
            call("conversations.kick", vec![("channel", id.clone()), ("user", user)]).await?;
        }
        other => bail!("there is no Slack setting called {other}"),
    }
    // Read back, so the sidebar and header say what Slack now has.
    events::fetch_conversation(state, handle, &id).await;
    Ok(())
}

/// Somebody by id, handle, display name or email.
async fn user_id_of(handle: &Handle, who: &str) -> Result<String> {
    let who = who.trim().trim_start_matches('@');
    if world::is_slack_id(who) {
        return Ok(who.to_string());
    }
    let lower = who.to_lowercase();
    let found = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.values().find(|u| !u.deleted && (u.name.to_lowercase() == lower || u.display_name.to_lowercase() == lower || u.real_name.to_lowercase() == lower)).map(|u| u.id.clone());
    if let Some(id) = found {
        return Ok(id);
    }
    if who.contains('@') {
        let v = handle.api.call("users.lookupByEmail", &[("email", who.to_string())]).await.map_err(|e| anyhow!("{e}"))?;
        return v["user"]["id"].as_str().map(str::to_string).ok_or_else(|| anyhow!("nobody in this workspace has that email"));
    }
    bail!("nobody in this workspace is called {who}")
}

/// The workspace's user groups (`@designers`), disabled ones too, with their people.
pub async fn groups(handle: &Handle) -> Result<Value> {
    let v = handle.api.call("usergroups.list", &[("include_users", "true".into()), ("include_disabled", "true".into()), ("include_count", "true".into())]).await.map_err(|e| anyhow!("{e}"))?;
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    let list: Vec<Value> = v["usergroups"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|g| {
            let people: Vec<Value> = g["users"].as_array().into_iter().flatten().filter_map(|u| u.as_str()).map(|u| json!({ "id": u, "name": world.name_of(u) })).collect();
            json!({ "id": g["id"], "name": g["name"], "handle": g["handle"], "description": g["description"], "disabled": g["date_delete"].as_i64().unwrap_or(0) > 0, "people": people })
        })
        .collect();
    Ok(json!({ "groups": list }))
}

/// Makes a user group, changes one, turns one off or on, or sets who is in it. `what` is `create`, `update`,
/// `disable`, `enable` or `people` (ids, handles or names, comma-separated).
pub async fn change_group(handle: &Handle, what: &str, id: &str, fields: &Value) -> Result<()> {
    let text = |k: &str| fields[k].as_str().unwrap_or("").trim().to_string();
    let call = |method: &'static str, args: Vec<(&'static str, String)>| async move { handle.api.call(method, &args).await.map_err(|e| anyhow!("{e}")) };
    match what {
        "create" => {
            if text("name").is_empty() {
                bail!("a group needs a name");
            }
            let mut args = vec![("name", text("name"))];
            if !text("handle").is_empty() {
                args.push(("handle", text("handle").trim_start_matches('@').to_string()));
            }
            if !text("description").is_empty() {
                args.push(("description", text("description")));
            }
            call("usergroups.create", args).await?;
        }
        "update" => {
            let mut args = vec![("usergroup", id.to_string())];
            for k in ["name", "handle", "description"] {
                if fields[k].is_string() {
                    args.push((if k == "name" { "name" } else if k == "handle" { "handle" } else { "description" }, text(k).trim_start_matches('@').to_string()));
                }
            }
            call("usergroups.update", args).await?;
        }
        "disable" => {
            call("usergroups.disable", vec![("usergroup", id.to_string())]).await?;
        }
        "enable" => {
            call("usergroups.enable", vec![("usergroup", id.to_string())]).await?;
        }
        "people" => {
            let mut ids = Vec::new();
            for who in text("people").split(',').map(str::trim).filter(|w| !w.is_empty()) {
                ids.push(user_id_of(handle, who).await?);
            }
            if ids.is_empty() {
                bail!("a group needs somebody in it (Slack will not leave one empty)");
            }
            call("usergroups.users.update", vec![("usergroup", id.to_string()), ("users", ids.join(","))]).await?;
        }
        other => bail!("there is no group change called {other}"),
    }
    Ok(())
}

/// Who and what an `@` or `#` being typed could name: people (by handle, display or full name), the workspace's user
/// groups, and channels.
pub fn complete(handle: &Handle, query: &str, channels: bool) -> Value {
    let q = query.trim_start_matches(['@', '#']).to_lowercase();
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    if channels {
        let mut list: Vec<Value> = world.conversations.values().filter(|c| !c.is_personal() && c.name.contains(&q)).map(|c| json!({ "id": c.id, "name": c.name, "kind": "channel" })).collect();
        list.truncate(20);
        return json!(list);
    }
    let mut people: Vec<&world::User> = world.users.values().filter(|u| !u.deleted && [&u.name, &u.display_name, &u.real_name].iter().any(|n| n.to_lowercase().contains(&q))).collect();
    people.sort_by_key(|u| (!u.name.to_lowercase().starts_with(&q), u.shown().to_lowercase()));
    let mut list: Vec<Value> = people.into_iter().take(20).map(|u| json!({ "id": u.id, "username": u.name, "name": u.shown(), "kind": "user", "avatarUrl": u.image.as_deref().and_then(|i| super::media::public(&handle.account_id, super::media::AVATARS, i)) })).collect();
    list.extend(world.groups.values().filter(|g| g.handle.contains(&q)).take(10).map(|g| json!({ "id": g.id, "username": g.handle, "name": format!("@{} (group of {})", g.handle, g.users.len()), "kind": "group" })));
    json!(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_is_found_in_a_link_or_its_id() {
        assert_eq!(id_in("C024BE91L").as_deref(), Some("C024BE91L"));
        assert_eq!(id_in("https://acme.slack.com/archives/C024BE91L/p1700000000000100").as_deref(), Some("C024BE91L"));
        assert_eq!(id_in("https://app.slack.com/client/T024BE7LD/C024BE91L").as_deref(), Some("C024BE91L"));
        assert_eq!(id_in("general"), None);
    }

    #[test]
    fn who_may_post_is_read() {
        let all = posting_of(&json!({}));
        assert_eq!((all["who"].as_str(), all["threads"].as_bool(), all["mentions"].as_bool()), (Some("ra"), Some(true), Some(true)));
        let admins = posting_of(&json!({ "properties": { "posting_restricted_to": { "type": ["admin"] }, "threads_restricted_to": { "type": ["ra"] }, "at_channel_restricted": true } }));
        assert_eq!((admins["who"].as_str(), admins["threads"].as_bool(), admins["mentions"].as_bool()), (Some("admin"), Some(true), Some(false)));
    }

    #[test]
    fn a_channel_name_is_made_slacks_way_or_refused() {
        assert_eq!(channel_name("#My Project").unwrap(), "my-project");
        assert_eq!(channel_name("ops_2").unwrap(), "ops_2");
        assert!(channel_name("a.b").unwrap_err().to_string().contains("'.'"));
        assert!(channel_name("").is_err());
        assert!(channel_name(&"a".repeat(81)).is_err());
    }
}
