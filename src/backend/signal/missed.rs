//! Sending again to those a group message did not reach. The message went out and is in the conversation; the line under
//! it says who missed it and why, with a button that sends the same message, under its own time, to them alone - so
//! nobody who has it sees it twice.

use super::people::{self, Ctx};
use super::{ids, Command};
use crate::model::Component;
use crate::state::AppState;
use presage::libsignal_service::content::{Content, ContentBody};
use presage::store::Thread;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The id of the button on a line that says who a message missed.
pub const BUTTON: &str = "signal:sendagain";

/// Said once everybody has it.
pub const REACHED: &str = "Delivered to everyone, after it was sent again";

/// What is kept with the line: which message, in which conversation, and who has not got it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Missed {
    pub conversation: String,
    pub sent_ms: u64,
    pub people: Vec<Uuid>,
}

fn key(line: &str) -> String {
    format!("missed:{line}")
}

pub fn load(store: &super::store::SignalStore, line: &str) -> Option<Missed> {
    store.blob(&key(line)).ok().flatten().and_then(|b| serde_json::from_slice(&b).ok())
}

/// The line's words: each person with why.
pub fn words(missed: &[(String, String)]) -> String {
    let each: Vec<String> = missed.iter().map(|(name, why)| format!("{name} ({})", inside(why))).collect();
    format!("Not delivered to {}", each.join(", "))
}

/// A sentence as it goes in brackets: a small first letter, but for Signal's name.
fn inside(why: &str) -> String {
    let mut letters = why.chars();
    match letters.next() {
        Some(first) if !why.starts_with("Signal") => first.to_lowercase().chain(letters).collect(),
        _ => why.to_string(),
    }
}

fn button() -> Component {
    Component {
        kind: "button".to_string(),
        custom_id: Some(BUTTON.to_string()),
        label: Some("Send again to them".to_string()),
        style: Some("secondary".to_string()),
        url: None,
        disabled: false,
        emoji: None,
        options: Vec::new(),
        placeholder: None,
        row: 0,
    }
}

async fn named(ctx: &Ctx<'_>, failed: &[(Uuid, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (who, why) in failed {
        out.push((people::person(ctx, who).await, why.clone()));
    }
    out
}

/// Says who the message sent at `sent_ms` missed, and offers to send it to them again.
pub async fn say(ctx: &Ctx<'_>, thread: &Thread, sent_ms: u64, failed: &[(Uuid, String)]) {
    let buffer = people::buffer_for(ctx, thread).await;
    let line = ids::line_id(sent_ms, &ctx.own, 0);
    super::inbox::system_once(ctx, &buffer, &words(&named(ctx, failed).await), &line, sent_ms + 1);
    let missed = Missed { conversation: ids::remote_id(thread), sent_ms, people: failed.iter().map(|(who, _)| *who).collect() };
    if let Ok(bytes) = serde_json::to_vec(&missed) {
        let _ = ctx.store.set_blob(&key(&line), &bytes);
    }
    let components = vec![button()];
    if ctx.state.store.set_components(&buffer.id, &line, &components).is_ok() {
        ctx.state.events.emit("messageComponents", serde_json::json!({ "bufferId": buffer.id, "messageId": line, "components": components }));
    }
}

/// The message to send again, as the library kept it when it went out the first time.
pub fn body_of(content: Content) -> Result<ContentBody, String> {
    match content.body {
        body @ (ContentBody::DataMessage(_) | ContentBody::EditMessage(_)) => Ok(body),
        _ => Err("That message is no longer kept here, so it cannot be sent again".to_string()),
    }
}

/// How a second attempt went: the line says who still has not got it, or that everybody does.
pub async fn settle(ctx: &Ctx<'_>, line: &str, missed: &Missed, still: &[(Uuid, String)]) {
    let Some(thread) = ids::parse_remote_id(&missed.conversation) else { return };
    let buffer = people::buffer_for(ctx, &thread).await;
    if still.is_empty() {
        let _ = ctx.store.forget_blob(&key(line));
        ctx.state.runtime.update_message_body_only(ctx.state, &buffer.id, line, REACHED);
        if ctx.state.store.clear_components(&buffer.id, line).is_ok() {
            ctx.state.events.emit("messageComponents", serde_json::json!({ "bufferId": buffer.id, "messageId": line, "components": [] }));
        }
        return;
    }
    let left = Missed { people: still.iter().map(|(who, _)| *who).collect(), ..missed.clone() };
    if let Ok(bytes) = serde_json::to_vec(&left) {
        let _ = ctx.store.set_blob(&key(line), &bytes);
    }
    ctx.state.runtime.update_message_body_only(ctx.state, &buffer.id, line, &words(&named(ctx, still).await));
}

/// The window's button: sends the message again to those it missed.
pub async fn send_again(state: &AppState, buffer_id: &str, line: &str) -> Result<(), String> {
    let buffer = state.runtime.get_buffer(buffer_id).ok_or("no such conversation")?;
    let handle = state.runtime.signal_handle(&buffer.account_id).ok_or("that Signal account is not connected")?;
    let (done, answer) = tokio::sync::oneshot::channel();
    handle.commands.send(Command::SendAgain { line: line.to_string(), done }).map_err(|_| "that Signal account is not connected".to_string())?;
    match tokio::time::timeout(std::time::Duration::from_secs(120), answer).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("the connection ended before Signal answered".to_string()),
        Err(_) => Err("Signal did not answer in time".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::signal::inbox::tests::{world_for_calls, ACCOUNT_FOR_CALLS, ME_FOR_CALLS};

    const ALICE: Uuid = Uuid::from_u128(0x11111111_1111_4111_8111_111111111111);
    const BOB: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_222222222222);

    #[tokio::test]
    async fn a_message_that_missed_two_says_so_offers_another_go_and_is_settled_as_they_get_it() {
        let (state, store) = world_for_calls("missed").await;
        let ctx = Ctx::new(&state, ACCOUNT_FOR_CALLS, store.clone(), Uuid::parse_str(ME_FOR_CALLS).unwrap());
        let thread = Thread::Group([4; 32]);
        say(&ctx, &thread, 5_000, &[(ALICE, "Rate limited".into()), (BOB, "Signal is busy".into())]).await;
        let buffer = people::buffer_for(&ctx, &thread).await;
        let line = ids::line_id(5_000, &ctx.own, 0);
        let drawn = || state.store.get_message(&buffer.id, &line).unwrap().unwrap();
        assert_eq!(drawn().body, "Not delivered to Alice (rate limited), Bob (Signal is busy)");
        assert_eq!(drawn().components[0].custom_id.as_deref(), Some(BUTTON));
        let missed = load(&store, &line).unwrap();
        assert_eq!((missed.sent_ms, missed.people.len()), (5_000, 2));

        settle(&ctx, &line, &missed, &[(BOB, "Gone".into())]).await;
        assert_eq!(drawn().body, "Not delivered to Bob (gone)");
        let left = load(&store, &line).unwrap();
        assert_eq!(left.people, [BOB], "only Bob is sent it the next time");
        settle(&ctx, &line, &left, &[]).await;
        assert_eq!(drawn().body, REACHED);
        assert!(drawn().components.is_empty() && load(&store, &line).is_none());
    }
}
