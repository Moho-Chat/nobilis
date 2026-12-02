//! Finding, joining, leaving and making channels; and looking after one the account may look after.
//!
//! A channel is joined by its name (`#general`, `general`), its id, or a link to it (`https://acme.slack.com/archives/C...`).
//! The directory is the workspace's public channels (`conversations.list`), searched by name and description.

use super::world::{self, Kind};
use super::{events, messages, Handle};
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
    fn a_channel_name_is_made_slacks_way_or_refused() {
        assert_eq!(channel_name("#My Project").unwrap(), "my-project");
        assert_eq!(channel_name("ops_2").unwrap(), "ops_2");
        assert!(channel_name("a.b").unwrap_err().to_string().contains("'.'"));
        assert!(channel_name("").is_err());
        assert!(channel_name(&"a".repeat(81)).is_err());
    }
}
