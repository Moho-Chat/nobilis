//! Disappearing messages: noting which will go, and taking them away when their time comes.

use super::ids;
use super::people::Ctx;
use super::store::{Expiry, SignalStore};
use crate::state::AppState;
use presage::store::{ContentsStore, Thread};

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Notes a message that was sent (by this account, from here or from its phone): its time runs from when it was sent.
pub fn from_sent(ctx: &Ctx<'_>, buffer_id: &str, thread: &Thread, msg_id: &str, sent_ms: u64, seconds: u32) {
    note(ctx, buffer_id, thread, msg_id, sent_ms, seconds, Some((sent_ms / 1000) as i64 + seconds as i64));
}

/// Notes a message just sent from here, when its conversation has a timer (which the library put on the message).
pub async fn from_here(ctx: &Ctx<'_>, buffer_id: &str, thread: &Thread, msg_id: &str, sent_ms: u64) {
    if let Ok(Some((seconds, _))) = ctx.store.expire_timer(thread).await {
        from_sent(ctx, buffer_id, thread, msg_id, sent_ms, seconds);
    }
}

/// Notes a message that was received: its time starts when the conversation is looked at.
pub fn from_received(ctx: &Ctx<'_>, buffer_id: &str, thread: &Thread, msg_id: &str, sent_ms: u64, seconds: u32) {
    note(ctx, buffer_id, thread, msg_id, sent_ms, seconds, None);
}

fn note(ctx: &Ctx<'_>, buffer_id: &str, thread: &Thread, msg_id: &str, sent_ms: u64, seconds: u32, deadline: Option<i64>) {
    if seconds == 0 {
        return;
    }
    let row = Expiry { buffer_id: buffer_id.to_string(), msg_id: msg_id.to_string(), thread_remote: ids::remote_id(thread), sent_ms, seconds, deadline };
    if let Err(e) = ctx.store.expiry_add(&row) {
        tracing::warn!("signal[{}]: could not note a disappearing message: {e}", ctx.account_id);
    }
}

/// The conversation was looked at: what was waiting starts to run down.
pub fn started(store: &SignalStore, buffer_id: &str) {
    if let Err(e) = store.expiry_start(buffer_id, now()) {
        tracing::warn!("signal: could not start disappearing timers: {e}");
    }
}

/// Takes a message away with everything kept of it: from the conversation, its files from the cache, and from the
/// account's store the message, its edits, who reacted to it, and what moho kept aside for it.
pub async fn erase(state: &AppState, store: &SignalStore, thread: Option<&Thread>, buffer_id: &str, msg_id: &str) {
    if let Ok(Some(message)) = state.store.get_message(buffer_id, msg_id) {
        let named = message.attachments.iter().flat_map(|a| [a.path.as_deref(), a.thumbnail_path.as_deref()]).chain(message.embeds.iter().map(|e| e.image_url.as_deref()));
        for path in named.flatten() {
            forget_file(path);
        }
    }
    state.runtime.delete_message(state, buffer_id, msg_id);
    let revisions = super::revisions::take(store, msg_id);
    if let (Some(thread), Some((sent_ms, _))) = (thread, ids::parse_message_id(msg_id)) {
        let mut writer = store.clone();
        for ms in std::iter::once(sent_ms).chain(revisions) {
            let _ = writer.delete_message(thread, ms).await;
        }
    }
    for kept in ["reactions", "story", "story-group", "viewonce", "viewonce-buffer", "poll", "missed"] {
        let _ = store.forget_blob(&format!("{kept}:{msg_id}"));
    }
    let _ = store.expiry_done(buffer_id, msg_id);
}

/// Deletes a cached file a message named, if it is one of Signal's own: directly in its media folder (the stickers
/// below it are shared by every message that uses one).
fn forget_file(address: &str) {
    let path = std::path::Path::new(address.strip_prefix("file://").unwrap_or(address));
    if path.parent() == Some(crate::media_cache::dir(super::media::MEDIA).as_path()) {
        let _ = std::fs::remove_file(path);
        // One fetched again since the caches stopped keeping every ending is beside where the message says it is.
        if let Some(now) = crate::media_cache::kept_as(path) {
            let _ = std::fs::remove_file(now);
        }
    }
}

/// Removes what is due.
pub async fn sweep(state: &AppState, store: &SignalStore) -> usize {
    let due = match store.expiry_due(now()) {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!("signal: could not read what is due to disappear: {e}");
            return 0;
        }
    };
    let removed = due.len();
    for e in due {
        erase(state, store, ids::parse_remote_id(&e.thread_remote).as_ref(), &e.buffer_id, &e.msg_id).await;
    }
    removed
}

/// How often the clock is looked at.
const EVERY: std::time::Duration = std::time::Duration::from_secs(20);

/// Keeps watch over every Signal account's disappearing messages for as long as the daemon runs, started with the first
/// account. It does not depend on a connection: a message goes at its time with the network down, while a connection is
/// being tried again, and after Signal has unlinked the device.
pub fn watch(state: &AppState) {
    static WATCHING: std::sync::Once = std::sync::Once::new();
    let state = state.clone();
    WATCHING.call_once(move || {
        drop(super::local::run("signal-expiry", move || async move {
            loop {
                sweep_accounts(&state).await;
                tokio::time::sleep(EVERY).await;
            }
        }));
    });
}

/// Removes what is due in every account, connected or not.
async fn sweep_accounts(state: &AppState) {
    for account in state.accounts.all_signal() {
        if let Some(handle) = state.runtime.signal_handle(&account.account_id()) {
            sweep(state, &handle.store).await;
            continue;
        }
        let path = super::store::AccountFiles::of(&account.aci).current();
        if !path.exists() {
            continue;
        }
        match SignalStore::open(&path, super::store::OnNewIdentity::Trust) {
            Ok(store) => {
                sweep(state, &store).await;
            }
            Err(e) => tracing::debug!("signal: an account's store was not opened to look for what is due: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::signal::inbox::tests::{world_for_calls, ACCOUNT_FOR_CALLS, ME_FOR_CALLS};
    use presage::libsignal_service::content::{Content, ContentBody, Metadata};
    use presage::libsignal_service::protocol::{Aci, DeviceId, ServiceId};
    use presage::proto::DataMessage;
    use uuid::Uuid;

    fn kept(author: Uuid, at: u64, body: &str) -> Content {
        let who = ServiceId::Aci(Aci::from(author));
        let when = chrono::DateTime::from_timestamp_millis(at as i64).unwrap();
        Content {
            metadata: Metadata { sender: who, destination: who, sender_device: DeviceId::try_from(1u32).unwrap(), client_timestamp: when, server_timestamp: when, needs_receipt: false, unidentified_sender: false, was_plaintext: false, server_guid: None, pni_verified: None },
            body: ContentBody::DataMessage(DataMessage { body: Some(body.into()), timestamp: Some(at), ..Default::default() }),
        }
    }

    #[tokio::test]
    async fn a_message_that_disappears_takes_its_edits_its_file_and_its_notes_with_it() {
        let (state, store) = world_for_calls("expiry-erase").await;
        let own = Uuid::parse_str(ME_FOR_CALLS).unwrap();
        let ctx = Ctx::new(&state, ACCOUNT_FOR_CALLS, store.clone(), own);
        let thread = Thread::Contact(ServiceId::Aci(Aci::from(own)));
        let buffer = super::super::people::buffer_for(&ctx, &thread).await;
        let id = ids::message_id(1_000_000, &own);
        let folder = crate::media_cache::dir(super::super::media::MEDIA);
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("{}.jpg", Uuid::new_v4().simple()));
        std::fs::write(&file, b"picture").unwrap();
        let attachment = crate::model::Attachment { kind: "image".into(), path: Some(format!("file://{}", file.display())), ..Default::default() };
        store.save_message(&thread, kept(own, 1_000_000, "first words")).await.unwrap();
        store.save_message(&thread, kept(own, 1_005_000, "second words")).await.unwrap();
        state.runtime.record_message_at(&state, ACCOUNT_FOR_CALLS, &buffer.name, &buffer.kind, "Me", "first words", false, "chat", None, Some(id.clone()), false, None, Vec::new(), vec![attachment.clone()], Some(own.to_string()), Some(1000), None, None);
        super::super::revisions::note(&store, &own, 1_005_000, &id);
        state.runtime.update_message(&state, &buffer.id, &id, "second words", &[], &[attachment]);
        store.set_blob(&format!("reactions:{id}"), b"{}").unwrap();
        // Sent in a conversation with a timer: it is noted without the caller knowing the timer.
        let mut writer = store.clone();
        writer.update_expire_timer(&thread, 30, 2).await.unwrap();
        from_here(&ctx, &buffer.id, &thread, &id, 1_000_000).await;
        assert_eq!(store.expiry_count().unwrap(), 1);

        assert_eq!(sweep(&state, &store).await, 1);
        assert!(state.store.get_message(&buffer.id, &id).unwrap().is_none());
        assert!(state.store.edit_history(&buffer.id, &id).unwrap().is_empty(), "nor what it said before");
        assert_eq!(store.messages(&thread, ..).await.unwrap().count(), 0, "the edit was kept as a message of its own");
        assert!(!file.exists());
        assert!(store.blob(&format!("reactions:{id}")).unwrap().is_none());
        assert_eq!(store.expiry_count().unwrap(), 0);
    }

    #[test]
    fn only_a_file_directly_in_signals_cache_is_deleted() {
        let outside = tempfile::NamedTempFile::new().unwrap();
        forget_file(&format!("file://{}", outside.path().display()));
        assert!(outside.path().exists());
        let stickers = crate::media_cache::dir(super::super::media::MEDIA).join("stickers");
        std::fs::create_dir_all(&stickers).unwrap();
        let sticker = stickers.join(format!("{}.webp", Uuid::new_v4().simple()));
        std::fs::write(&sticker, b"x").unwrap();
        forget_file(&format!("file://{}", sticker.display()));
        assert!(sticker.exists(), "a sticker is shared by every message that uses it");
        let _ = std::fs::remove_file(sticker);
    }
}
