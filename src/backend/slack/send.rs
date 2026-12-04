//! Saying things: send (into a conversation or a thread), files, edit, delete, react, typing, and telling Slack a
//! conversation was read.
//!
//! A file goes as Slack's own apps send one now: `files.getUploadURLExternal` gives an address for its bytes, they are
//! sent there, and `files.completeUploadExternal` shares them in the conversation, with the words as its comment.

use super::{emoji, messages, mrkdwn, Handle, Named};
use crate::model::Buffer;
use crate::state::AppState;
use serde_json::{json, Value};

/// The most characters Slack takes in a message's text.
pub const MAX_TEXT: usize = 40_000;

/// The most files one message may share.
pub const MAX_FILES: usize = 10;

pub fn handle_for(state: &AppState, buffer: &Buffer) -> Result<(Handle, String), String> {
    let handle = state.runtime.slack_handle(&buffer.account_id).ok_or_else(|| "that Slack account is not connected".to_string())?;
    let channel = buffer.remote_id.clone().ok_or_else(|| "this is not a Slack conversation".to_string())?;
    Ok((handle, channel))
}

fn words(e: super::api::ApiError) -> String {
    e.to_string()
}

/// What a message must be before it is sent: something to say, and no more than Slack takes.
pub fn check(body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err("There is nothing to send".to_string());
    }
    let length = body.chars().count();
    if length > MAX_TEXT {
        return Err(format!("That message is too long: Slack takes at most {MAX_TEXT} characters, and this has {length}"));
    }
    Ok(())
}

/// Refuses a message where the account may not write, saying why.
fn writable(handle: &Handle, channel: &str, thread: bool) -> Result<(), String> {
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    match world.conversations.get(channel).and_then(|c| if thread { world.read_only_thread(c) } else { world.read_only(c) }) {
        Some(why) => Err(why.to_string()),
        None => Ok(()),
    }
}

/// The thread a message goes into: the one a reply names, or the thread that message is itself in (Slack's threads are
/// one level deep).
fn thread_of(state: &AppState, buffer: &Buffer, reply_to: Option<&str>) -> Option<String> {
    let reply = reply_to.filter(|r| r.contains('.'))?;
    let stored = state.store.get_message(&buffer.id, reply).ok().flatten();
    Some(stored.and_then(|m| m.reply_to.map(|r| r.thread_root.unwrap_or(r.id))).unwrap_or_else(|| reply.to_string()))
}

/// The composer's words as Slack's mrkdwn.
pub fn outgoing(handle: &Handle, body: &str) -> String {
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    mrkdwn::from_markdown(body, &Named(&world))
}

/// Sends a message, into the thread of `reply_to` if it names one; `broadcast` also sends a reply to the channel.
pub async fn send(state: &AppState, buffer: &Buffer, body: &str, reply_to: Option<&str>, broadcast: bool) -> Result<(), String> {
    let (handle, channel) = handle_for(state, buffer)?;
    writable(&handle, &channel, thread_of(state, buffer, reply_to).is_some() && !broadcast)?;
    check(body)?;
    // `/me` is Slack's own: an action, said in the third person.
    if let Some(action) = body.strip_prefix("/me ") {
        let sent = handle.api.call("chat.meMessage", &[("channel", channel.clone()), ("text", outgoing(&handle, action))]).await.map_err(words)?;
        if let Some(ts) = sent["ts"].as_str() {
            let m = json!({ "ts": ts, "user": handle.own_id(), "text": outgoing(&handle, action), "subtype": "me_message" });
            messages::record(state, &handle, &channel, &m);
        }
        return Ok(());
    }
    let unfurl = state.accounts.get_slack(&buffer.account_id).is_none_or(|a| a.unfurl);
    let mut args = vec![("channel", channel.clone()), ("text", outgoing(&handle, body)), ("link_names", "true".into()), ("unfurl_links", unfurl.to_string()), ("unfurl_media", unfurl.to_string())];
    if let Some(root) = thread_of(state, buffer, reply_to) {
        args.push(("thread_ts", root));
        if broadcast {
            args.push(("reply_broadcast", "true".into()));
        }
    }
    let sent = handle.api.call("chat.postMessage", &args).await.map_err(words)?;
    // At once rather than when the websocket says it: the echo finds it kept already.
    if sent["message"].is_object() {
        messages::record(state, &handle, &channel, &sent["message"]);
    }
    Ok(())
}

/// Sends a message on into another conversation, as Slack's own apps do: the original, shown in a card.
pub async fn forward(state: &AppState, from: &Buffer, ts: &str, to: &Buffer) -> Result<(), String> {
    let (handle, channel) = handle_for(state, from)?;
    let (_, target) = handle_for(state, to)?;
    writable(&handle, &target, false)?;
    handle.api.call("chat.shareMessage", &[("channel", channel), ("timestamp", ts.to_string()), ("share_channel", target), ("text", String::new()), ("client_msg_id", super::later::client_id())]).await.map_err(words)?;
    Ok(())
}

/// What Slack calls a recording made in the box: a clip, played and transcribed where it is, rather than a file. Known by
/// the names the recorders here give them (the microphone's `voice-message-….ogg`, the camera's `video_message-….webm`).
pub fn clip_kind(name: &str) -> Option<&'static str> {
    if name.starts_with("voice-message-") && name.ends_with(".ogg") {
        return Some("slack_audio");
    }
    (name.starts_with("video_message-") && name.ends_with(".webm")).then_some("slack_video")
}

/// Shares files in a conversation (or a thread), with the words as their comment.
pub async fn send_files(state: &AppState, buffer: &Buffer, caption: &str, files: &[(String, bool)], reply_to: Option<&str>, progress: Option<&crate::upload::Progress>) -> Result<(), String> {
    if files.is_empty() {
        return send(state, buffer, caption, reply_to, false).await;
    }
    let (handle, channel) = handle_for(state, buffer)?;
    writable(&handle, &channel, thread_of(state, buffer, reply_to).is_some())?;
    if files.len() > MAX_FILES {
        return Err(format!("Slack shares at most {MAX_FILES} files in one message, and this has {}", files.len()));
    }
    let total: u64 = files.iter().filter_map(|(p, _)| std::fs::metadata(p).ok().map(|m| m.len())).sum();
    if let Some(p) = progress {
        p.at(crate::upload::Phase::Preparing, total as usize, "Slack");
    }
    let mut done: Vec<Value> = Vec::new();
    let mut sent_bytes = 0u64;
    for (path, _) in files {
        let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".to_string());
        let bytes = tokio::fs::read(path).await.map_err(|e| format!("reading {path}: {e}"))?;
        let length = bytes.len();
        if length == 0 {
            return Err(format!("{name} is empty"));
        }
        let mut slot_args = vec![("filename", name.clone()), ("length", length.to_string())];
        if let Some(kind) = clip_kind(&name) {
            slot_args.push(("subtype", kind.into()));
        }
        let slot = handle.api.call("files.getUploadURLExternal", &slot_args).await.map_err(words)?;
        let (Some(url), Some(id)) = (slot["upload_url"].as_str(), slot["file_id"].as_str()) else {
            return Err("Slack did not say where to send the file".to_string());
        };
        handle.api.put_upload(url, &name, bytes).await.map_err(words)?;
        sent_bytes += length as u64;
        if let Some(p) = progress {
            p.sent(sent_bytes, total, "Slack");
        }
        done.push(json!({ "id": id, "title": name }));
    }
    if let Some(p) = progress {
        p.at(crate::upload::Phase::Waiting, total as usize, "Slack");
    }
    let mut args = vec![("files", Value::Array(done).to_string()), ("channel_id", channel.clone())];
    if !caption.trim().is_empty() {
        args.push(("initial_comment", outgoing(&handle, caption)));
    }
    if let Some(root) = thread_of(state, buffer, reply_to) {
        args.push(("thread_ts", root));
    }
    handle.api.call("files.completeUploadExternal", &args).await.map_err(words)?;
    // The message the files are shared in comes back over the websocket.
    Ok(())
}

pub async fn edit(state: &AppState, buffer: &Buffer, ts: &str, body: &str) -> Result<(), String> {
    let (handle, channel) = handle_for(state, buffer)?;
    check(body)?;
    let updated = handle.api.call("chat.update", &[("channel", channel.clone()), ("ts", ts.to_string()), ("text", outgoing(&handle, body)), ("link_names", "true".into())]).await.map_err(words)?;
    let mut m = updated["message"].clone();
    if m.is_object() {
        m["ts"] = json!(ts);
        if !m["edited"].is_object() {
            m["edited"] = json!({ "user": handle.own_id(), "ts": updated["ts"] });
        }
        messages::update(state, &handle, &channel, &m);
    }
    Ok(())
}

pub async fn delete(state: &AppState, buffer: &Buffer, ts: &str) -> Result<(), String> {
    let (handle, channel) = handle_for(state, buffer)?;
    handle.api.call("chat.delete", &[("channel", channel), ("ts", ts.to_string())]).await.map_err(words)?;
    state.runtime.delete_message(state, &buffer.id, ts);
    Ok(())
}

/// Says the account is typing here.
pub fn typing(state: &AppState, buffer: &Buffer, thread: Option<&str>) -> Result<(), String> {
    let (handle, channel) = handle_for(state, buffer)?;
    let mut line = json!({ "type": "typing", "channel": channel });
    if let Some(t) = thread.filter(|t| t.contains('.')) {
        line["thread_ts"] = json!(t);
    }
    handle.socket.send(line.to_string()).map_err(|_| "the connection is not up".to_string())
}

/// Says the conversation was read to its newest message, so it is read on the account's other apps.
pub async fn mark_read(state: &AppState, buffer: &Buffer) -> Result<(), String> {
    let (handle, channel) = handle_for(state, buffer)?;
    state.runtime.set_buffer_unread(state, &buffer.id, 0, 0);
    let newest = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.conversations.get(&channel).map(|c| c.latest.clone()).unwrap_or_default()
    };
    let held = state.store.newest_message_id(&buffer.id).ok().flatten().filter(|t| t.contains('.')).unwrap_or_default();
    let ts = if !newest.is_empty() && (held.is_empty() || super::world::ts_after(&newest, &held)) { newest } else { held };
    if ts.is_empty() {
        return Ok(());
    }
    handle.api.call("conversations.mark", &[("channel", channel.clone()), ("ts", ts.clone())]).await.map_err(words)?;
    if let Some(c) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.get_mut(&channel) {
        c.last_read = ts;
    }
    Ok(())
}

/// A reaction put on a message, or taken off.
pub async fn react(state: &AppState, buffer: &Buffer, ts: &str, shown: &str, add: bool) -> Result<(), String> {
    let (handle, channel) = handle_for(state, buffer)?;
    let name = emoji::wire_name(shown);
    if name.is_empty() {
        return Err("Slack does not know that emoji by a name".to_string());
    }
    let method = if add { "reactions.add" } else { "reactions.remove" };
    handle.api.call(method, &[("channel", channel), ("timestamp", ts.to_string()), ("name", name)]).await.map_err(words)?;
    // Not counted here: Slack says it to everybody in the conversation, this account included, and the event counts it.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_is_a_clip_and_a_file_is_a_file() {
        assert_eq!(clip_kind("video_message-17.webm"), Some("slack_video"));
        assert_eq!(clip_kind("voice-message-9.ogg"), Some("slack_audio"));
        assert_eq!(clip_kind("holiday.webm"), None);
    }

    #[test]
    fn a_message_needs_something_in_it_and_not_more_than_slack_takes() {
        assert!(check("hello").is_ok());
        assert!(check("  ").unwrap_err().contains("nothing"));
        assert!(check(&"a".repeat(MAX_TEXT + 1)).unwrap_err().contains("at most"));
    }
}
