//! Unsent words, kept on the account: what is typed in a conversation's box (or a thread's) and not sent is a draft there
//! (`drafts.*`), so Slack's other apps have it, and what they left is here. Slack keeps one a place, and takes a change
//! from a copy newer than its own.

use super::later::{blocks_of, client_id};
use super::{messages, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Draft {
    pub id: String,
    pub text: String,
}

/// Where a draft is and what it says; nothing of one that is sent, deleted, scheduled, or not in a place's own box.
fn parse(handle: &Handle, d: &Value) -> Option<((String, String), Draft)> {
    let flag = |k: &str| d[k].as_bool().unwrap_or(false);
    if flag("is_sent") || flag("is_deleted") || flag("is_from_composer") || d["date_scheduled"].as_i64().unwrap_or(0) > 0 {
        return None;
    }
    let to = &d["destinations"][0];
    let place = (to["channel_id"].as_str()?.to_string(), to["thread_ts"].as_str().unwrap_or("").to_string());
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    let text = d["blocks"].as_array().into_iter().flatten().map(|b| messages::rich_text(&b["elements"], &world)).collect::<Vec<_>>().join("\n");
    Some((place, Draft { id: d["id"].as_str()?.to_string(), text }))
}

/// A time later than any copy Slack has, whatever this machine's clock says of itself.
fn newer() -> String {
    format!("{}.000000", chrono::Utc::now().timestamp() + 600)
}

/// What the account has left unsent, read on connecting.
pub async fn load(handle: &Handle) {
    let Ok(v) = handle.api.call("drafts.list", &[]).await else { return };
    let all = v["drafts"].as_array().into_iter().flatten().filter_map(|d| parse(handle, d)).collect();
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).drafts = all;
}

/// The words left in a conversation's box, or in one of its threads'.
pub fn read(handle: &Handle, buffer: &Buffer, root: &str) -> String {
    let place = (buffer.remote_id.clone().unwrap_or_default(), root.to_string());
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).drafts.get(&place).map(|d| d.text.clone()).unwrap_or_default()
}

/// Keeps what is in a box now; nothing in it takes the draft away.
pub async fn save(handle: &Handle, buffer: &Buffer, root: &str, text: &str) -> Result<()> {
    let channel = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let place = (channel.clone(), root.to_string());
    let err = |e: super::api::ApiError| anyhow!("{e}");
    let kept = {
        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let kept = world.drafts.get(&place).cloned();
        // Said before Slack is told, so its own word of the change is known for this one's.
        if text.is_empty() {
            world.drafts.remove(&place);
        } else {
            world.drafts.entry(place.clone()).or_default().text = text.to_string();
        }
        kept.filter(|d| !d.id.is_empty())
    };
    let mut to = json!({ "channel_id": channel });
    if !root.is_empty() {
        to["thread_ts"] = json!(root);
        to["broadcast"] = json!(false);
    }
    let words = [("blocks", blocks_of(text).to_string()), ("destinations", json!([to]).to_string()), ("file_ids", "[]".to_string()), ("is_from_composer", "false".to_string())];
    match kept {
        Some(d) if text.is_empty() => {
            handle.api.call("drafts.delete", &[("draft_id", d.id), ("client_last_updated_ts", newer())]).await.map_err(err)?;
        }
        Some(d) => {
            let args: Vec<_> = words.into_iter().chain([("draft_id", d.id), ("client_last_updated_ts", newer())]).collect();
            handle.api.call("drafts.update", &args).await.map_err(err)?;
        }
        None if text.is_empty() => {}
        None => {
            let args: Vec<_> = words.into_iter().chain([("client_msg_id", client_id())]).collect();
            let made = handle.api.call("drafts.create", &args).await.map_err(err)?;
            if let (Some(id), Some(d)) = (made["draft"]["id"].as_str(), handle.world.lock().unwrap_or_else(|e| e.into_inner()).drafts.get_mut(&place)) {
                d.id = id.to_string();
            }
        }
    }
    Ok(())
}

/// `draft_create`, `draft_update`, `draft_delete`, `draft_sent`: what another of the account's apps did. Its words fill an
/// empty box here.
pub fn event(state: &AppState, handle: &Handle, event: &Value) {
    let id = event["draft_id"].as_str().or(event["draft"]["id"].as_str()).unwrap_or("").to_string();
    let now = parse(handle, &event["draft"]);
    let Some((place, draft)) = now else {
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).drafts.retain(|_, d| d.id != id);
        return;
    };
    let before = handle.world.lock().unwrap_or_else(|e| e.into_inner()).drafts.insert(place.clone(), draft.clone());
    if before.is_some_and(|b| b.text == draft.text) {
        return;
    }
    if let Some(buffer) = messages::buffer_of(state, &handle.account_id, &place.0) {
        state.events.emit("serviceDraft", json!({ "accountId": handle.account_id, "bufferId": buffer.id, "rootId": place.1, "text": draft.text }));
    }
}
