//! What waits: scheduled messages, reminders, slash commands, and a channel's canvas.
//!
//! Slack's own apps no longer use the documented `chat.scheduleMessage` and `reminders.list` with a browser session (it
//! refuses the first, and the second answers nothing): a scheduled message is a draft with a send time
//! (`drafts.create` with `date_scheduled`), and a reminder is an item of "Later" (`saved.list` of type `reminder`,
//! completed with `saved.update`). A reminder is still made with `reminders.add`, which reads Slack's own words for when
//! ("in 2 hours", "tomorrow at 9am").
//!
//! A slash command is Slack's to run (`chat.command`), as its app runs it - `/remind`, `/status`, an app's own - except
//! the few that only change the message in the box (`/shrug`, `/me`), which are done here.

use super::world;
use super::{messages, send, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

fn err(e: super::api::ApiError) -> anyhow::Error {
    anyhow!("{e}")
}

fn channel_of(buffer: &Buffer) -> Result<String> {
    buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))
}

/// An id for something this client makes, as Slack's apps make them.
pub fn client_id() -> String {
    format!("{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}", rand::random::<u32>(), rand::random::<u16>(), rand::random::<u16>() & 0xfff, rand::random::<u16>() & 0xfff, rand::random::<u64>() & 0xffff_ffff_ffff)
}

/// Words as a `rich_text` block, which is what a draft holds.
pub fn blocks_of(text: &str) -> Value {
    json!([{ "type": "rich_text", "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": text }] }] }])
}

/// The words of a draft's blocks.
fn words_of(blocks: &Value) -> String {
    let mut out = String::new();
    for b in blocks.as_array().into_iter().flatten() {
        for section in b["elements"].as_array().into_iter().flatten() {
            for e in section["elements"].as_array().into_iter().flatten() {
                out.push_str(e["text"].as_str().or(e["url"].as_str()).unwrap_or(""));
            }
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

/// The account's scheduled messages, soonest first.
pub async fn scheduled(state: &AppState, handle: &Handle) -> Result<Value> {
    let v = handle.api.call("drafts.list", &[]).await.map_err(err)?;
    let mut rows: Vec<Value> = v["drafts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["date_scheduled"].as_i64().unwrap_or(0) > 0 && !d["is_sent"].as_bool().unwrap_or(false) && !d["is_deleted"].as_bool().unwrap_or(false))
        .map(|d| {
            let channel = d["destinations"][0]["channel_id"].as_str().unwrap_or("");
            let buffer = messages::buffer_of(state, &handle.account_id, channel);
            json!({
                "id": d["id"],
                "version": d["last_updated_ts"],
                "at": d["date_scheduled"],
                "text": words_of(&d["blocks"]),
                "bufferId": buffer.as_ref().map(|b| b.id.clone()),
                "where": buffer.map(|b| b.name),
                "thread": d["destinations"][0]["thread_ts"],
            })
        })
        .collect();
    rows.sort_by_key(|r| r["at"].as_i64().unwrap_or(0));
    Ok(json!({ "scheduled": rows }))
}

/// Schedules a message to be sent at `at` (unix seconds), in a thread where `thread` names one.
pub async fn schedule(handle: &Handle, buffer: &Buffer, text: &str, at: i64, thread: Option<&str>) -> Result<Value> {
    let channel = channel_of(buffer)?;
    send::check(text).map_err(|e| anyhow!(e))?;
    if at <= chrono::Utc::now().timestamp() + 60 {
        bail!("a message is scheduled for at least a minute from now");
    }
    if at > chrono::Utc::now().timestamp() + 120 * 24 * 3600 {
        bail!("Slack schedules at most 120 days ahead");
    }
    let mut destination = json!({ "channel_id": channel });
    if let Some(t) = thread.filter(|t| t.contains('.')) {
        destination["thread_ts"] = json!(t);
    }
    let made = handle
        .api
        .call("drafts.create", &[("client_msg_id", client_id()), ("blocks", blocks_of(text).to_string()), ("destinations", json!([destination]).to_string()), ("date_scheduled", at.to_string()), ("file_ids", "[]".into()), ("is_from_composer", "true".into())])
        .await
        .map_err(err)?;
    Ok(json!({ "id": made["draft"]["id"], "at": at }))
}

/// Takes a scheduled message back. `version` is its `last_updated_ts`: Slack takes the delete from a client whose copy
/// is newer than its own, and a second on is said so this machine's clock does not matter.
pub async fn unschedule(handle: &Handle, id: &str, version: &str) -> Result<()> {
    let newer = world::ts_seconds(version).map(|s| format!("{}.000000", s + 1)).unwrap_or_else(|| format!("{}.000000", chrono::Utc::now().timestamp() + 600));
    handle.api.call("drafts.delete", &[("draft_id", id.to_string()), ("client_last_updated_ts", newer)]).await.map_err(err)?;
    Ok(())
}

/// The account's reminders still to come, soonest first (Later's items of type `reminder`).
pub async fn reminders(handle: &Handle) -> Result<Value> {
    let items = saved_items(handle).await?;
    let mut rows: Vec<Value> = items
        .iter()
        .filter(|i| i["item_type"].as_str() == Some("reminder"))
        .map(|i| json!({ "id": i["item_id"], "text": words_of(&i["description"]), "at": i["date_due"], "done": i["date_completed"].as_i64().unwrap_or(0) > 0 }))
        .collect();
    rows.sort_by_key(|r| r["at"].as_i64().unwrap_or(0));
    Ok(json!({ "reminders": rows }))
}

/// Every item of Later, page by page (Slack takes fewer than 50 at a time).
pub async fn saved_items(handle: &Handle) -> Result<Vec<Value>> {
    handle.api.paged("saved.list", &[("limit", "49".into())], "saved_items", 500).await.map_err(err)
}

/// A reminder for the account, at a time said in Slack's own words ("in 2 hours", "tomorrow at 9am") or unix seconds.
pub async fn remind(handle: &Handle, text: &str, when: &str) -> Result<Value> {
    if text.trim().is_empty() || when.trim().is_empty() {
        bail!("a reminder needs words and a time");
    }
    let v = handle.api.call("reminders.add", &[("text", text.trim().to_string()), ("time", when.trim().to_string())]).await.map_err(err)?;
    Ok(json!({ "at": v["reminder"]["time"] }))
}

/// Marks a reminder done, or takes it away.
pub async fn finish_reminder(handle: &Handle, id: &str, delete: bool) -> Result<()> {
    if delete {
        handle.api.call("saved.delete", &[("item_id", id.to_string()), ("item_type", "reminder".into())]).await.map_err(err)?;
    } else {
        handle.api.call("saved.update", &[("item_id", id.to_string()), ("item_type", "reminder".into()), ("mark", "completed".into())]).await.map_err(err)?;
    }
    Ok(())
}

/// The commands that can be typed after `/` here: Slack's own and its apps', from `commands.list`.
pub async fn commands(handle: &Handle, typed: &str) -> Result<Vec<Value>> {
    let v = handle.api.call("commands.list", &[]).await.map_err(err)?;
    let wanted = typed.trim_start_matches('/').to_lowercase();
    let mut rows: Vec<Value> = v["commands"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| name.trim_start_matches('/').to_lowercase().starts_with(&wanted))
        .map(|(name, c)| {
            let source = match c["type"].as_str() {
                Some("core") => "Slack".to_string(),
                _ => c["service_name"].as_str().or(c["app_name"].as_str()).filter(|s| !s.is_empty()).unwrap_or("An app").to_string(),
            };
            json!({ "name": name.trim_start_matches('/'), "usage": format!("{name} {}", c["usage"].as_str().unwrap_or("")).trim(), "description": c["desc"], "source": source, "kind": "service" })
        })
        .collect();
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    rows.truncate(40);
    Ok(rows)
}

/// What a line beginning with `/` becomes: the message to send instead (`/shrug`), or nothing when Slack ran it.
pub async fn command(state: &AppState, handle: &Handle, buffer: &Buffer, line: &str, reply_to: Option<&str>) -> Result<Option<String>> {
    let (name, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    match name {
        "/shrug" => return Ok(Some(format!("{rest} ¯\\_(ツ)_/¯").trim_start().to_string())),
        "/me" => return Ok(Some(line.to_string())),
        _ => {}
    }
    let channel = channel_of(buffer)?;
    let mut args = vec![("channel", channel), ("command", name.to_string()), ("text", rest.to_string())];
    if let Some(t) = reply_to.filter(|t| t.contains('.')) {
        args.push(("thread_ts", t.to_string()));
    }
    let answer = handle.api.call("chat.command", &args).await.map_err(err)?;
    // What a command says only to the account comes as an ephemeral message over the websocket; anything said here is
    // shown as a notice.
    if let Some(text) = answer["response"].as_str().filter(|t| !t.is_empty()) {
        state.runtime.record_message(state, &buffer.account_id, &buffer.name, &buffer.kind, "Slack", text, false, "system", None, None, false, None, Vec::new(), Vec::new(), None);
    }
    Ok(None)
}

/// A channel's canvas (or a canvas shared as a file), read: its title and its content as HTML for the window to clean
/// and draw. Read only.
pub async fn canvas(handle: &Handle, buffer: Option<&Buffer>, file: Option<&str>) -> Result<Value> {
    let file_id = match file.filter(|f| !f.is_empty()) {
        Some(f) => f.to_string(),
        None => {
            let channel = channel_of(buffer.ok_or_else(|| anyhow!("which canvas?"))?)?;
            let v = handle.api.call("conversations.info", &[("channel", channel)]).await.map_err(err)?;
            let props = &v["channel"]["properties"];
            props["canvas"]["file_id"]
                .as_str()
                .or_else(|| props["tabs"].as_array().into_iter().flatten().find(|t| t["type"].as_str() == Some("canvas")).and_then(|t| t["data"]["file_id"].as_str()))
                .map(str::to_string)
                .ok_or_else(|| anyhow!("this channel has no canvas"))?
        }
    };
    let info = handle.api.call("files.info", &[("file", file_id.clone())]).await.map_err(err)?;
    let f = &info["file"];
    let url = f["url_private"].as_str().ok_or_else(|| anyhow!("Slack did not say where the canvas is"))?;
    let html = unwrapped(&handle.api.canvas(url).await.map_err(err)?);
    // Its pictures are files of the workspace, named in the markup only by a placeholder. The window shows no picture that
    // somebody else's markup names, so the canvas is cut at each and the picture handed over as a cached file.
    let mut parts = Vec::new();
    for (text, picture) in cut_at_pictures(&html) {
        if !text.trim().is_empty() {
            parts.push(json!({ "html": text }));
        }
        let Some(id) = picture else { continue };
        let Ok(v) = handle.api.call("files.info", &[("file", id)]).await else { continue };
        if let Some(a) = messages::attachment_of(&handle.account_id, &v["file"]).filter(|a| a.kind == "image") {
            parts.push(json!({ "image": a.path, "name": a.filename }));
        }
    }
    Ok(json!({ "id": file_id, "title": f["title"].as_str().or(f["name"].as_str()).unwrap_or("Canvas"), "parts": parts, "updated": f["updated"].as_i64().or(f["timestamp"].as_i64()) }))
}

/// A canvas's markup without the boxes it is laid out in. The window keeps only tags it knows, and one it does not is
/// taken as its bare words: left wrapped, a whole canvas would come out as one run-on line.
pub fn unwrapped(html: &str) -> String {
    static BOX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    BOX.get_or_init(|| regex::Regex::new(r"</?div\b[^>]*>|</img>|\x{200b}").expect("a fixed pattern parses")).replace_all(html, "").to_string()
}

/// A canvas's markup cut at its pictures: what comes before each, and the id of the picture's file (none after the last).
pub fn cut_at_pictures(html: &str) -> Vec<(String, Option<String>)> {
    static PICTURE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let picture = PICTURE.get_or_init(|| regex::Regex::new(r"<img\b[^>]*_SLACK_FILE_ALT_PLACEHOLDER_(F[A-Z0-9]+)[^>]*>").expect("a fixed pattern parses"));
    let mut out = Vec::new();
    let mut at = 0;
    for c in picture.captures_iter(html) {
        let whole = c.get(0).expect("a match has a whole");
        out.push((html[at..whole.start()].to_string(), Some(c[1].to_string())));
        at = whole.end();
    }
    out.push((html[at..].to_string(), None));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_canvas_keeps_its_lines_out_of_its_boxes() {
        assert_eq!(unwrapped("<div class=\"quip-canvas-content\"><h1>Plan</h1><p>one</p><div class='flexbox'><p>two</p></img></div></div>"), "<h1>Plan</h1><p>one</p><p>two</p>");
    }

    #[test]
    fn a_canvas_is_cut_at_its_pictures() {
        let parts = cut_at_pictures("<p>one</p><img src='/collab/x' alt=\"_SLACK_FILE_ALT_PLACEHOLDER_F0CPUH4J37A\"><p>two</p>");
        assert_eq!(parts, vec![("<p>one</p>".to_string(), Some("F0CPUH4J37A".to_string())), ("<p>two</p>".to_string(), None)]);
        assert_eq!(cut_at_pictures("<p>none</p>").len(), 1);
    }

    #[test]
    fn a_drafts_words_are_read_out_of_its_blocks() {
        assert_eq!(words_of(&blocks_of("see you at 9")), "see you at 9");
        assert_eq!(words_of(&json!([])), "");
    }
}
