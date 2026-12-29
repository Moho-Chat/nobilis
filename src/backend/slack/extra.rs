//! What a conversation has beyond its messages: pins, saved items, search, reading around one message, who reacted,
//! bookmarks, links to a message, and a file taken down.
//!
//! Search is Slack's own (`search.messages`), which reads its modifiers itself: `in:#channel`, `from:@somebody`,
//! `has:link`, `before:2026-01-01`, `after:`, `during:`. A search from inside a conversation is scoped to it with `in:`.

use super::world;
use super::{messages, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

fn channel_of(buffer: &Buffer) -> Result<String> {
    buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))
}

fn err(e: super::api::ApiError) -> anyhow::Error {
    anyhow!("{e}")
}

/// One message as the window reads a row of results, pins or saved items.
pub fn row(handle: &Handle, buffer_id: &str, m: &Value) -> Option<Value> {
    let ts = m["ts"].as_str()?;
    let shaped = messages::shape(handle, m);
    let body = if shaped.body.trim().is_empty() { if shaped.attachments.is_empty() { "(no text)".to_string() } else { "Attachment".to_string() } } else { shaped.body };
    Some(json!({
        "id": ts,
        "bufferId": buffer_id,
        "from": shaped.from,
        "body": body,
        "ts": world::ts_seconds(ts).unwrap_or(0),
        "kind": if shaped.system { "system" } else { "chat" },
        "isAction": shaped.action,
        "isHighlight": false,
        "edited": m["edited"].is_object(),
        "isOwn": m["user"].as_str() == Some(handle.own_id().as_str()),
    }))
}

/// How a search is scoped to a conversation: Slack's own `in:` - a channel by name, a direct message by the person's
/// handle.
pub fn scope_of(world: &world::World, channel: &str) -> Option<String> {
    let c = world.conversations.get(channel)?;
    match c.kind {
        world::Kind::Public | world::Kind::Private => Some(format!("in:#{}", c.name)),
        world::Kind::Im => world.users.get(&c.user).map(|u| format!("in:@{}", u.name)),
        world::Kind::Mpim => Some(format!("in:{}", c.name)),
    }
}

/// Slack's search, in one conversation or across the workspace.
pub async fn search(state: &AppState, handle: &Handle, buffer: Option<&Buffer>, query: &str, limit: usize) -> Result<Value> {
    let query = match buffer {
        Some(b) if !query.contains("in:") => {
            let scope = scope_of(&handle.world.lock().unwrap_or_else(|e| e.into_inner()), &channel_of(b)?);
            match scope {
                Some(s) => format!("{query} {s}"),
                None => query.to_string(),
            }
        }
        _ => query.to_string(),
    };
    let answer = handle.api.call("search.messages", &[("query", query), ("count", limit.clamp(1, 100).to_string()), ("sort", "timestamp".into()), ("sort_dir", "desc".into())]).await.map_err(err)?;
    let matches: Vec<Value> = answer["messages"]["matches"].as_array().cloned().unwrap_or_default();
    messages::learn_people(handle, &matches).await;
    let mut names = serde_json::Map::new();
    let mut results = Vec::new();
    for m in matches.iter().rev() {
        let Some(b) = m["channel"]["id"].as_str().and_then(|c| messages::buffer_of(state, &handle.account_id, c)) else { continue };
        names.insert(b.id.clone(), json!(b.name));
        results.extend(row(handle, &b.id, m));
    }
    let count = results.len();
    Ok(json!({ "results": results, "roomNames": names, "count": count, "total": answer["messages"]["total"] }))
}

/// Files found for some words, across the workspace.
pub async fn search_files(handle: &Handle, query: &str) -> Result<Value> {
    let answer = handle.api.call("search.files", &[("query", query.to_string()), ("count", "50".into())]).await.map_err(err)?;
    let files: Vec<Value> = answer["files"]["matches"].as_array().into_iter().flatten().filter_map(|f| messages::attachment_of(&handle.account_id, f).map(|a| json!({ "id": f["id"], "title": f["title"], "channels": f["channels"], "file": a }))).collect();
    Ok(json!({ "files": files }))
}

/// What a conversation has pinned, newest first.
pub async fn pins(handle: &Handle, buffer: &Buffer) -> Result<Value> {
    let channel = channel_of(buffer)?;
    let answer = handle.api.call("pins.list", &[("channel", channel)]).await.map_err(err)?;
    let list: Vec<Value> = answer["items"].as_array().into_iter().flatten().filter(|i| i["type"].as_str() == Some("message")).map(|i| i["message"].clone()).collect();
    messages::learn_people(handle, &list).await;
    let pinned: Vec<Value> = list.iter().filter_map(|m| row(handle, &buffer.id, m)).collect();
    Ok(json!({ "bufferId": buffer.id, "pinned": pinned }))
}

/// Pins a message, or takes the pin off.
pub async fn set_pinned(state: &AppState, handle: &Handle, buffer: &Buffer, ts: &str, pinned: bool) -> Result<()> {
    let channel = channel_of(buffer)?;
    handle.api.call(if pinned { "pins.add" } else { "pins.remove" }, &[("channel", channel), ("timestamp", ts.to_string())]).await.map_err(err)?;
    announce_pins(state, handle, buffer);
    Ok(())
}

/// Tells every window which messages a conversation has pinned, after one was pinned or unpinned (here or elsewhere).
pub fn announce_pins(state: &AppState, handle: &Handle, buffer: &Buffer) {
    let (state, handle, buffer) = (state.clone(), handle.clone(), buffer.clone());
    tokio::spawn(async move {
        if let Ok(answer) = pins(&handle, &buffer).await {
            let ids: Vec<String> = answer["pinned"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(str::to_string)).collect();
            state.events.emit("pinnedMessages", json!({ "bufferId": buffer.id, "pinned": ids }));
        }
    });
}

/// Saves a message for later (Slack's "Later"), or takes it off the list.
pub async fn set_saved(handle: &Handle, buffer: &Buffer, ts: &str, saved: bool) -> Result<()> {
    let channel = channel_of(buffer)?;
    let item = [("item_type", "message".to_string()), ("item_id", channel.clone()), ("ts", ts.to_string())];
    // Slack's apps keep "Later" with `saved.*`; the older `stars.*` say the same where a workspace still has them.
    let first = handle.api.call(if saved { "saved.add" } else { "saved.delete" }, &item).await;
    if first.is_err() {
        handle.api.call(if saved { "stars.add" } else { "stars.remove" }, &[("channel", channel), ("timestamp", ts.to_string())]).await.map_err(err)?;
    }
    if saved {
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).saved.insert(ts.to_string());
    } else {
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).saved.remove(ts);
    }
    Ok(())
}

/// The account's saved messages, from every conversation.
pub async fn saved(state: &AppState, handle: &Handle) -> Result<Value> {
    // Each item names its conversation and message; the messages themselves are read from their conversation.
    let items: Vec<(String, String)> = match super::later::saved_items(handle).await {
        Ok(a) => a.iter().filter(|i| i["item_type"].as_str() == Some("message")).filter_map(|i| Some((i["item_id"].as_str()?.to_string(), i["ts"].as_str()?.to_string()))).collect(),
        Err(_) => {
            let a = handle.api.call("stars.list", &[("limit", "100".into())]).await.map_err(err)?;
            a["items"].as_array().into_iter().flatten().filter(|i| i["type"].as_str() == Some("message")).filter_map(|i| Some((i["channel"].as_str()?.to_string(), i["message"]["ts"].as_str()?.to_string()))).collect()
        }
    };
    let mut rows = Vec::new();
    for (channel, ts) in &items {
        let Some(b) = messages::buffer_of(state, &handle.account_id, channel) else { continue };
        let m = match state.store.get_message(&b.id, ts).ok().flatten() {
            Some(kept) => serde_json::to_value(kept).ok(),
            None => {
                let page = handle.api.call("conversations.history", &[("channel", channel.clone()), ("latest", ts.clone()), ("inclusive", "true".into()), ("limit", "1".into())]).await.ok();
                page.and_then(|p| p["messages"][0].as_object().cloned()).and_then(|m| row(handle, &b.id, &Value::Object(m)))
            }
        };
        rows.extend(m);
    }
    {
        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.saved = items.iter().map(|(_, ts)| ts.clone()).collect();
    }
    Ok(json!({ "posts": rows, "ids": items.iter().map(|(_, ts)| ts.clone()).collect::<Vec<_>>() }))
}

/// The threads the account follows, newest first, with how many replies in each it has not read.
pub async fn threads(state: &AppState, handle: &Handle) -> Result<Value> {
    let v = handle.api.call("subscriptions.thread.getView", &[("limit", "25".into()), ("fetch_threads_state", "true".into()), ("priority_mode", "all".into())]).await.map_err(err)?;
    let list: Vec<Value> = v["threads"].as_array().cloned().unwrap_or_default();
    let roots: Vec<Value> = list.iter().map(|t| t["root_msg"].clone()).collect();
    messages::learn_people(handle, &roots).await;
    let rows: Vec<Value> = list
        .iter()
        .filter_map(|t| {
            let root = &t["root_msg"];
            let b = messages::buffer_of(state, &handle.account_id, root["channel"].as_str()?)?;
            let mut r = row(handle, &b.id, root)?;
            r["where"] = json!(b.name);
            r["replies"] = root["reply_count"].clone();
            r["unread"] = json!(t["unread_replies"].as_array().map_or(0, |u| u.len()));
            r["latest"] = json!(root["latest_reply"].as_str().and_then(world::ts_seconds));
            Some(r)
        })
        .collect();
    Ok(json!({ "threads": rows }))
}

/// Reads the part of a conversation around one message and keeps it; answers when that message was said. A reply is
/// read with its thread.
pub async fn context(state: &AppState, handle: &Handle, buffer: &Buffer, ts: &str) -> Result<i64> {
    let channel = channel_of(buffer)?;
    let half = (messages::PAGE / 2).to_string();
    let (before_q, after_q) = (
        [("channel", channel.clone()), ("latest", ts.to_string()), ("inclusive", "true".to_string()), ("limit", half.clone())],
        [("channel", channel.clone()), ("oldest", ts.to_string()), ("inclusive", "false".to_string()), ("limit", half)],
    );
    let (before, after) = tokio::join!(handle.api.call("conversations.history", &before_q), handle.api.call("conversations.history", &after_q));
    let mut all: Vec<Value> = Vec::new();
    for page in [before, after].into_iter().flatten() {
        all.extend(page["messages"].as_array().cloned().unwrap_or_default());
    }
    // A reply is not in the channel's history: its thread is read for it.
    if !all.iter().any(|m| m["ts"].as_str() == Some(ts)) {
        if let Ok(r) = handle.api.call("conversations.replies", &[("channel", channel.clone()), ("ts", ts.to_string()), ("limit", "1".into())]).await {
            all.extend(r["messages"].as_array().cloned().unwrap_or_default());
        }
    }
    all.sort_by(|a, b| a["ts"].as_str().unwrap_or("").partial_cmp(b["ts"].as_str().unwrap_or("")).unwrap_or(std::cmp::Ordering::Equal));
    messages::learn_people(handle, &all).await;
    for m in &all {
        messages::record(state, handle, &channel, m);
    }
    world::ts_seconds(ts).ok_or_else(|| anyhow!("that is not a Slack message's time"))
}

/// Reads forward from a message, towards the present; answers how many were new.
pub async fn newer(state: &AppState, handle: &Handle, buffer: &Buffer, ts: &str) -> Result<usize> {
    let channel = channel_of(buffer)?;
    let page = handle.api.call("conversations.history", &[("channel", channel.clone()), ("oldest", ts.to_string()), ("inclusive", "false".into()), ("limit", messages::PAGE.to_string())]).await.map_err(err)?;
    let mut list: Vec<Value> = page["messages"].as_array().cloned().unwrap_or_default();
    list.reverse();
    messages::learn_people(handle, &list).await;
    Ok(list.iter().filter(|m| messages::record(state, handle, &channel, m)).count())
}

/// Who reacted to a message with one emoji.
pub async fn reactors(handle: &Handle, buffer: &Buffer, ts: &str, shown: &str) -> Result<Value> {
    let channel = channel_of(buffer)?;
    let name = super::emoji::wire_name(shown);
    let answer = handle.api.call("reactions.get", &[("channel", channel), ("timestamp", ts.to_string()), ("full", "true".into())]).await.map_err(err)?;
    let ids: Vec<String> = answer["message"]["reactions"].as_array().into_iter().flatten().filter(|r| r["name"].as_str() == Some(name.as_str())).flat_map(|r| r["users"].as_array().cloned().unwrap_or_default()).filter_map(|u| u.as_str().map(str::to_string)).collect();
    let missing: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        ids.iter().filter(|id| !world.users.contains_key(*id)).cloned().collect()
    };
    super::people::learn(handle, missing).await;
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    Ok(json!({ "users": ids.iter().map(|id| json!({ "id": id, "name": world.name_of(id) })).collect::<Vec<_>>() }))
}

/// The address of a message in Slack, to share or open.
pub async fn permalink(handle: &Handle, buffer: &Buffer, ts: &str) -> Result<String> {
    let channel = channel_of(buffer)?;
    let answer = handle.api.call("chat.getPermalink", &[("channel", channel), ("message_ts", ts.to_string())]).await.map_err(err)?;
    answer["permalink"].as_str().map(str::to_string).ok_or_else(|| anyhow!("Slack gave no link"))
}

/// A link to a Slack message (`https://<workspace>.slack.com/archives/<channel>/p<ts without the dot>`), as the
/// conversation and the message's `ts`.
pub fn parse_permalink(url: &str) -> Option<(String, String)> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?;
    if u.scheme() != "https" || !(host == "slack.com" || host.ends_with(".slack.com")) {
        return None;
    }
    let parts: Vec<&str> = u.path_segments()?.collect();
    let at = parts.iter().position(|p| *p == "archives")?;
    let channel = parts.get(at + 1)?.to_string();
    let digits = parts.get(at + 2)?.strip_prefix('p')?;
    if digits.len() < 7 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (secs, micros) = digits.split_at(digits.len() - 6);
    // A reply's link names its thread too; the message itself is the one in the path.
    Some((channel, format!("{secs}.{micros}")))
}

/// A conversation's bookmarks (the links pinned along its top).
pub async fn bookmarks(handle: &Handle, buffer: &Buffer) -> Result<Value> {
    let channel = channel_of(buffer)?;
    let answer = handle.api.call("bookmarks.list", &[("channel_id", channel)]).await.map_err(err)?;
    let list: Vec<Value> = answer["bookmarks"].as_array().into_iter().flatten().map(|b| {
        let title = b["title"].as_str().filter(|t| !t.is_empty()).map(str::to_string).unwrap_or_else(|| if b["type"].as_str() == Some("pinned_message") { "A pinned message".to_string() } else { b["link"].as_str().unwrap_or("A bookmark").to_string() });
        json!({ "id": b["id"], "title": title, "link": b["link"], "emoji": b["emoji"], "type": b["type"] })
    }).collect();
    Ok(json!({ "bookmarks": list }))
}

/// Adds a link to a conversation's bookmarks, changes one, or takes one off.
pub async fn set_bookmark(handle: &Handle, buffer: &Buffer, id: Option<&str>, title: &str, link: &str, remove: bool) -> Result<()> {
    let channel = channel_of(buffer)?;
    match (id, remove) {
        (Some(id), true) => handle.api.call("bookmarks.remove", &[("channel_id", channel), ("bookmark_id", id.to_string())]).await.map_err(err)?,
        (Some(id), false) => handle.api.call("bookmarks.edit", &[("channel_id", channel), ("bookmark_id", id.to_string()), ("title", title.to_string()), ("link", link.to_string())]).await.map_err(err)?,
        (None, _) => {
            if !(link.starts_with("https://") || link.starts_with("http://")) {
                return Err(anyhow!("a bookmark is a link (https://...)"));
            }
            handle.api.call("bookmarks.add", &[("channel_id", channel), ("title", if title.trim().is_empty() { link.to_string() } else { title.to_string() }), ("type", "link".into()), ("link", link.to_string())]).await.map_err(err)?
        }
    };
    Ok(())
}

/// Takes down a file the account shared.
pub async fn delete_file(handle: &Handle, file: &str) -> Result<()> {
    handle.api.call("files.delete", &[("file", file.to_string())]).await.map_err(err)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_to_a_message_names_its_conversation_and_time() {
        assert_eq!(parse_permalink("https://acme.slack.com/archives/C024BE91L/p1700000000123456"), Some(("C024BE91L".to_string(), "1700000000.123456".to_string())));
        assert_eq!(parse_permalink("https://acme.slack.com/archives/C024BE91L/p1700000000123456?thread_ts=1699999999.000100&cid=C024BE91L").map(|p| p.1), Some("1700000000.123456".to_string()));
        assert_eq!(parse_permalink("https://evil.example/archives/C1/p1700000000123456"), None);
        assert_eq!(parse_permalink("https://notslack.com/archives/C1/p1700000000123456"), None);
        assert_eq!(parse_permalink("http://acme.slack.com/archives/C1/p1700000000123456"), None);
        assert_eq!(parse_permalink("https://acme.slack.com/archives/C024BE91L"), None);
    }

    #[test]
    fn a_search_in_a_conversation_is_scoped_with_slacks_own_in() {
        let mut w = world::World::default();
        w.conversations.insert("C1".into(), world::Conversation { id: "C1".into(), name: "general".into(), ..Default::default() });
        w.conversations.insert("D1".into(), world::Conversation { id: "D1".into(), kind: world::Kind::Im, user: "U2".into(), ..Default::default() });
        w.users.insert("U2".into(), world::User { id: "U2".into(), name: "bob".into(), ..Default::default() });
        assert_eq!(scope_of(&w, "C1").as_deref(), Some("in:#general"));
        assert_eq!(scope_of(&w, "D1").as_deref(), Some("in:@bob"));
        assert_eq!(scope_of(&w, "X"), None);
    }
}
