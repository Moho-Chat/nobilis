//! What a connection remembers while it is up, and the few settings it keeps between connections.

use super::store::SignalStore;
use presage::proto::sync_message::Configuration;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use uuid::Uuid;

/// The account's privacy settings as the phone last said them (a `Configuration` sync). A setting the phone has not
/// said is `None`, and is treated as off where acting on it would tell somebody something: nothing is sent as a
/// receipt or a typing notice on a guess.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Synced {
    pub read_receipts: Option<bool>,
    pub typing_indicators: Option<bool>,
    pub link_previews: Option<bool>,
    pub unidentified_delivery_indicators: Option<bool>,
}

const NAME: &str = "synced-settings";

impl Synced {
    pub fn load(store: &SignalStore) -> Self {
        store.blob(NAME).ok().flatten().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    pub fn save(&self, store: &SignalStore) {
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = store.set_blob(NAME, &bytes);
        }
    }

    /// What the phone said, laid over what was known: a setting it left out keeps its old value.
    pub fn with(self, said: &Configuration) -> Self {
        Self {
            read_receipts: said.read_receipts.or(self.read_receipts),
            typing_indicators: said.typing_indicators.or(self.typing_indicators),
            link_previews: said.link_previews.or(self.link_previews),
            unidentified_delivery_indicators: said.unidentified_delivery_indicators.or(self.unidentified_delivery_indicators),
        }
    }

    pub fn known(&self) -> bool {
        self.read_receipts.is_some() && self.typing_indicators.is_some()
    }
}

#[derive(Default)]
pub struct Memory {
    pub synced: Mutex<Synced>,
    /// Where each person has read up to in each conversation (the time of the newest of this account's messages their
    /// receipt named), by conversation.
    pub read_marks: Mutex<HashMap<String, HashMap<Uuid, u64>>>,
    /// One turn at a time in each conversation, so what is said goes out in the order it was said.
    pub turns: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// People whose profile has been asked for on this connection, so it is asked for once.
    pub asked_profiles: Mutex<HashSet<Uuid>>,
}

impl Memory {
    pub fn synced(&self) -> Synced {
        *self.synced.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A conversation's turn, to be waited for before saying something in it. Those waiting are let in in order.
    pub fn turn(&self, remote: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).entry(remote.to_string()).or_default().clone()
    }

    pub fn set_synced(&self, synced: Synced) {
        *self.synced.lock().unwrap_or_else(|e| e.into_inner()) = synced;
    }
}

/// How many messages of a conversation are remembered as read. Reading looks at the newest hundred.
const READ_KEPT: usize = 300;

/// Of these messages, the ones not yet dealt with as read, which from now on they are. Kept in the account's file:
/// remembered only while connected, every reconnection told everybody again that their last hundred messages were read.
pub fn newly_read(store: &SignalStore, conversation: &str, ids: Vec<String>) -> Vec<String> {
    let name = format!("read:{conversation}");
    let mut known: Vec<String> = store.blob(&name).ok().flatten().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let seen: HashSet<&String> = known.iter().collect();
    let new: Vec<String> = ids.into_iter().filter(|id| !seen.contains(id)).collect();
    if new.is_empty() {
        return new;
    }
    known.extend(new.iter().cloned());
    let extra = known.len().saturating_sub(READ_KEPT);
    known.drain(..extra);
    if let Ok(bytes) = serde_json::to_vec(&known) {
        let _ = store.set_blob(&name, &bytes);
    }
    new
}

/// Takes back that these were dealt with as read: telling the account's devices failed, so it is owed again the next time
/// the conversation is looked at.
pub fn forget_read(store: &SignalStore, conversation: &str, ids: &[String]) {
    let name = format!("read:{conversation}");
    let mut known: Vec<String> = store.blob(&name).ok().flatten().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    known.retain(|id| !ids.contains(id));
    if let Ok(bytes) = serde_json::to_vec(&known) {
        let _ = store.set_blob(&name, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use presage::model::identity::OnNewIdentity;

    #[test]
    fn the_phones_settings_are_kept_and_a_setting_it_leaves_out_stays() {
        let store = SignalStore::open_in_memory(OnNewIdentity::Trust).unwrap();
        assert_eq!(Synced::load(&store), Synced::default());
        let first = Synced::default().with(&Configuration { read_receipts: Some(true), typing_indicators: Some(false), ..Default::default() });
        first.save(&store);
        assert_eq!(Synced::load(&store), first);
        assert!(first.known());
        let later = first.with(&Configuration { typing_indicators: Some(true), ..Default::default() });
        assert_eq!((later.read_receipts, later.typing_indicators), (Some(true), Some(true)));
        assert!(!Synced::default().known());
    }

    #[test]
    fn a_message_is_told_as_read_once_however_often_the_account_reconnects() {
        let store = SignalStore::open_in_memory(OnNewIdentity::Trust).unwrap();
        let ids = |n: std::ops::Range<u32>| n.map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(newly_read(&store, "p:a", ids(0..3)), ids(0..3));
        assert!(newly_read(&store, "p:a", ids(0..3)).is_empty());
        assert_eq!(newly_read(&store, "p:a", ids(1..5)), ids(3..5));
        assert_eq!(newly_read(&store, "p:b", ids(0..1)), ids(0..1), "each conversation has its own");
        // It could not be told: owed again, and only those.
        forget_read(&store, "p:a", &ids(3..5));
        assert_eq!(newly_read(&store, "p:a", ids(0..5)), ids(3..5));
        // Bounded, and the newest are the ones kept.
        newly_read(&store, "p:a", ids(5..1000));
        assert!(newly_read(&store, "p:a", ids(900..1000)).is_empty());
    }

    #[tokio::test]
    async fn turns_in_a_conversation_are_taken_in_the_order_they_were_asked_for() {
        let memory = std::sync::Arc::new(Memory::default());
        let order = std::sync::Arc::new(Mutex::new(Vec::new()));
        let first = memory.turn("p:a").lock_owned().await;
        let waiting: Vec<_> = (0..5)
            .map(|n| {
                let (turn, order) = (memory.turn("p:a"), order.clone());
                tokio::spawn(async move {
                    let _turn = turn.lock_owned().await;
                    order.lock().unwrap().push(n);
                })
            })
            .collect();
        tokio::task::yield_now().await;
        // Another conversation does not wait for this one.
        drop(memory.turn("p:b").lock_owned().await);
        drop(first);
        for w in waiting {
            w.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3, 4]);
    }
}
