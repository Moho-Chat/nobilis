//! Which file an account's store is, and how one takes another's place.
//!
//! Until #372 an account's store was `<aci>.db`, unsealed. Those stay in use as they are: nothing changes them but the
//! account being linked again. A link makes a store of its own, sealed, and `publish` gives it the account's name with a
//! number, `<aci>.s1.db`, `<aci>.s2.db` and so on; the highest is the one in use. So nothing is ever written over:
//!
//! - until the rename, the old store is the account's, whatever happens to the new one;
//! - after it, the new one is, and the old ones are wiped once nothing has them open (`retire`), at the next start if
//!   not before. The new store itself remembers that this is still to be done.
//!
//! In place of the old name a store with nothing in it is left, numbered as a newer moho's. A moho from before this then
//! says that it cannot read it, instead of that the account was never linked.

use super::{seal, Result, SignalStore, SignalStoreError};
use crate::atrest;
use crate::vault::label::SIGNAL_STORE;
use presage::model::identity::OnNewIdentity;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// Set in a store that took the place of others still to be wiped.
const REPLACES: &str = "replaces-older-files";

/// Where Signal accounts' files live.
pub fn folder() -> PathBuf {
    crate::default_data_dir().join("signal")
}

fn safe(name: &str) -> String {
    name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect()
}

/// A link that has not got as far as having an account yet keeps its store here until it has (the name is not known
/// until the phone has answered), and is published afterwards.
pub fn path_for_link(link_id: &str) -> PathBuf {
    let safe: String = link_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    folder().join(format!("link-{safe}.db"))
}

/// Deletes a link's store that came to nothing.
pub fn delete_link(path: &Path) {
    if let Err(e) = atrest::wipe_database(path) {
        tracing::warn!("signal: a link's store is still there: {e}");
    }
}

/// An account's files.
#[derive(Clone, Debug)]
pub struct AccountFiles {
    folder: PathBuf,
    aci: String,
}

impl AccountFiles {
    pub fn of(aci: &str) -> Self {
        Self::within(folder(), aci)
    }

    pub fn within(folder: PathBuf, aci: &str) -> Self {
        Self { folder, aci: safe(aci) }
    }

    /// Whose file this is; `None` for a link's, which is nobody's yet.
    pub(super) fn owning(path: &Path) -> Option<Self> {
        let stem = path.file_name()?.to_str()?.strip_suffix(".db")?;
        if stem.starts_with("link-") {
            return None;
        }
        let aci = stem.split('.').next()?;
        Some(Self::within(path.parent()?.to_path_buf(), aci))
    }

    fn unsealed_name(&self) -> PathBuf {
        self.folder.join(format!("{}.db", self.aci))
    }

    fn sealed_name(&self, number: u64) -> PathBuf {
        self.folder.join(format!("{}.s{number}.db", self.aci))
    }

    /// The sealed stores there are, oldest first.
    fn sealed(&self) -> Vec<(u64, PathBuf)> {
        let prefix = format!("{}.s", self.aci);
        let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(&self.folder)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let number = name.strip_prefix(&prefix)?.strip_suffix(".db")?.parse().ok()?;
                Some((number, entry.path()))
            })
            .collect();
        found.sort();
        found
    }

    /// The store in use, or where the first would be.
    pub fn current(&self) -> PathBuf {
        self.sealed().pop().map(|(_, path)| path).unwrap_or_else(|| self.unsealed_name())
    }

    /// What the ledger knows the account by.
    fn ledger_name(&self) -> String {
        let folder = std::fs::canonicalize(&self.folder).unwrap_or_else(|_| self.folder.clone());
        folder.join(&self.aci).to_string_lossy().into_owned()
    }

    pub(super) fn was_sealed(&self) -> bool {
        atrest::ledger().was_sealed(SIGNAL_STORE, &self.ledger_name())
    }

    pub(super) fn note_sealed(&self) {
        atrest::ledger().sealed(SIGNAL_STORE, &self.ledger_name());
    }

    /// Makes a link's store the account's. Every handle on it must be dropped first.
    ///
    /// It is opened once more, from the disk, and looked over; only then does it take over, in one rename. An error
    /// leaves the account on the store it had.
    pub fn publish(&self, link: &Path) -> Result<()> {
        let older = self.sealed();
        let had_unsealed = self.unsealed_name().exists();
        let is_sealed = {
            let new = SignalStore::open(link, OnNewIdentity::Trust)?;
            new.look_over()?;
            if new.is_sealed() && (had_unsealed || !older.is_empty()) {
                new.set_blob(REPLACES, b"1")?;
            }
            new.checkpoint()?;
            new.is_sealed()
        };
        let mut log = link.as_os_str().to_owned();
        log.push("-wal");
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > 0) {
            return Err(SignalStoreError::Setup(anyhow::anyhow!("the new store is still being written")));
        }
        if is_sealed {
            let number = older.last().map(|(n, _)| n + 1).unwrap_or(1);
            std::fs::rename(link, self.sealed_name(number))?;
            self.note_sealed();
        } else {
            // Made without a vault, which only happens where a store may be unsealed (`atrest::vault_for_new_store`).
            if !older.is_empty() {
                return Err(SignalStoreError::Setup(anyhow::anyhow!("the account's store is protected and the new one could not be")));
            }
            let to = self.unsealed_name();
            for suffix in ["-wal", "-shm"] {
                let mut stale = to.as_os_str().to_owned();
                stale.push(suffix);
                let _ = std::fs::remove_file(stale);
            }
            std::fs::rename(link, &to)?;
            crate::secure::restrict_file_to_owner(&to)?;
        }
        #[cfg(unix)]
        if let Ok(folder) = std::fs::File::open(&self.folder) {
            let _ = folder.sync_all();
        }
        for suffix in ["-wal", "-shm"] {
            let mut left = link.as_os_str().to_owned();
            left.push(suffix);
            let _ = std::fs::remove_file(left);
        }
        Ok(())
    }

    /// Wipes what `store`, the one in use, took the place of. Answers whether that is done: a file something still has
    /// open waits, and this is to be called again.
    pub fn retire(&self, store: &SignalStore) -> bool {
        if !matches!(store.blob(REPLACES), Ok(Some(_))) {
            return true;
        }
        let current = self.current();
        let older = self.sealed().into_iter().map(|(_, path)| path).filter(|p| *p != current).chain([self.unsealed_name()]);
        for file in older {
            if atrest::is_open(&file) {
                return false;
            }
            if let Err(e) = atrest::wipe_database(&file) {
                tracing::info!("signal: an older store is still there, trying again later: {e}");
                return false;
            }
        }
        if let Err(e) = self.leave_word() {
            tracing::debug!("signal: nothing was left for an older moho to find: {e}");
        }
        tracing::info!("signal: the store from before the account was linked again is wiped");
        store.forget_blob(REPLACES).is_ok()
    }

    /// The empty store under the old name.
    fn leave_word(&self) -> Result<()> {
        let path = self.unsealed_name();
        crate::secure::create_private_file(&path)?;
        Connection::open(&path)?.pragma_update(None, "user_version", seal::SEALED)?;
        Ok(())
    }

    /// Whether an unsealed store is lying beside the sealed one in use that did not come from this moho: an older one
    /// linked the account again, or somebody put it there. It is not used.
    pub fn has_stranger(&self, store: &SignalStore) -> bool {
        store.is_sealed()
            && matches!(store.blob(REPLACES), Ok(None))
            && self.unsealed_name().exists()
            && !Connection::open(self.unsealed_name()).and_then(|c| c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))).is_ok_and(|v| v >= seal::SEALED)
    }

    /// Deletes every store the account has.
    pub fn delete(&self) {
        for (_, path) in self.sealed().into_iter().chain([(0, self.unsealed_name())]) {
            if let Err(e) = atrest::wipe_database(&path) {
                tracing::warn!("signal: a removed account's store is still there: {e}");
            }
        }
    }
}
