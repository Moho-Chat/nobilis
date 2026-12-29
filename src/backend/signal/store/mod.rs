//! Where a linked Signal account keeps what it must not lose: its identity and pre-keys, one ratchet session per device
//! of everyone it talks to, the sender keys of the groups, and the contacts, groups, profiles and messages it has been
//! told about. It implements presage's `Store`, so the library can run on it.
//!
//! Presage ships a SQLite store of its own. It cannot be used here: it needs `libsqlite3-sys` 0.36 built with SQLCipher
//! and this daemon's rusqlite brings 0.38, and cargo links one copy of a native library. This is the same store, written
//! over rusqlite - the schema is presage's (see `schema`), the statements are the same, and the behaviour is the
//! same except where a comment says it is not.
//!
//! ## What the store is, and is not
//!
//! - **One file per account**, in the daemon's data directory, private to its owner. The keys in it *are* the account's
//!   device: whoever can read the file can read the account's messages from now on, which is why it is created with the
//!   mode set at creation and the directory closed to others (see `crate::secure`), and why what it holds is sealed under
//!   the vault (see `seal`). A store an older moho made is not, and stays as it is until the account is linked again
//!   (see `files`).
//! - **Not the only copy.** What is drawn is in the daemon's shared scrollback like any service's messages; this file has
//!   the message as Signal sent it, with the keys of its files. So a message that goes (deleted, or its time is up) is
//!   taken from both, with its edits and its cached files, in one place: `expiry::erase`.
//! - **Durable before acknowledged.** `synchronous = FULL`: a ratchet that advanced and was not written would make the
//!   next message from that person undecryptable, so a write that returned has reached the disk.
//! - **One connection behind a mutex.** SQLite work here is short and local; no `await` is held across the lock, so a
//!   `std` mutex is enough and writes cannot interleave.

mod content;
mod data;
mod error;
mod expiry;
mod files;
mod protocol;
mod schema;
mod seal;
#[cfg(test)]
mod tests;

pub use error::SignalStoreError;
pub use expiry::Expiry;
pub use files::{delete_link, path_for_link, AccountFiles};
pub use presage::model::identity::OnNewIdentity;
pub use protocol::SignalProtocolStore;

use anyhow::Context;
use protocol::IdentityType;
use presage::{
    libsignal_service::{
        libsignal_account_keys::AccountEntropyPool,
        prelude::MasterKey,
        protocol::{IdentityKeyPair, SenderCertificate},
    },
    manager::RegistrationData,
    store::{StateStore, Store},
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::path::Path;
use std::str::FromStr;
use seal::Seal;
use std::sync::{Arc, Mutex, MutexGuard};

pub type Result<T> = std::result::Result<T, SignalStoreError>;

const REGISTRATION: &str = "registration";
const SENDER_CERTIFICATE: &str = "sender_certificate";
const MASTER_KEY: &str = "master_key";
const ACCOUNT_ENTROPY_POOL: &str = "account_entropy_pool";
/// Says "1" in a sealed store, to a key that opens it.
const SEALED_WITH: &str = "sealed_with_this_key";

/// The connection, and the note that its file is open, which goes after it does.
struct Db {
    conn: Mutex<Connection>,
    sealed: bool,
    _opened: Option<crate::atrest::Opened>,
}

#[derive(Clone)]
pub struct SignalStore {
    db: Arc<Db>,
    pub(crate) trust_new_identities: OnNewIdentity,
    /// People (by ACI) whose identity key changed since last asked: the window says so in their conversation.
    changed: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for SignalStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Nothing in here belongs in a log line.
        f.debug_struct("SignalStore").finish_non_exhaustive()
    }
}

impl SignalStore {
    /// Opens the store at `path`, making it (and its folder) if there is none. The file is created private; one that
    /// already exists has its mode made private again.
    ///
    /// One made now is sealed. One that is there and is not sealed is opened as it is, unless the account's was sealed
    /// before: then it is refused, and left alone (D8).
    pub fn open(path: &Path, trust_new_identities: OnNewIdentity) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            crate::secure::restrict_to_owner(dir)?;
        }
        if path.exists() {
            crate::secure::restrict_file_to_owner(path)?;
        } else {
            // An empty file is an empty database. Created with its mode set, so the keys that follow are never in a
            // file anybody else could open.
            crate::secure::create_private_file(path).with_context(|| "creating the Signal store")?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let account = files::AccountFiles::owning(path);
        let seal = match conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? {
            0 => crate::atrest::vault_for_new_store()?.map(|vault| Arc::new(Seal::new(&vault))),
            seal::SEALED => return Err(SignalStoreError::NotHere),
            version if version > seal::SEALED => Some(Arc::new(Seal::new(&*crate::vault::vault()?))),
            _ if account.as_ref().is_some_and(|a| a.was_sealed()) => {
                return Err(SignalStoreError::Refused(crate::atrest::refused("this Signal account's keys", "It was left where it is.")));
            }
            _ => None,
        };
        let sealed = seal.is_some();
        let store = Self::init(conn, seal, trust_new_identities, Some(crate::atrest::Opened::new(path)))?;
        if let Some(account) = account.filter(|_| sealed) {
            account.note_sealed();
        }
        Ok(store)
    }

    /// A store that lives in memory and is gone when it is dropped. For tests.
    #[cfg(test)]
    pub fn open_in_memory(trust_new_identities: OnNewIdentity) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, Some(Arc::new(Seal::new(&crate::vault::Vault::from_key([7; 32])))), trust_new_identities, None)
    }

    fn init(conn: Connection, seal: Option<Arc<Seal>>, trust_new_identities: OnNewIdentity, opened: Option<crate::atrest::Opened>) -> Result<Self> {
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // What is deleted is overwritten: a message that disappeared is not to be read out of the file's free pages.
        conn.pragma_update_and_check(None, "secure_delete", true, |row| row.get::<_, i64>(0))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let sealed = seal.is_some();
        seal::install(&conn, seal)?;
        let store = Self { db: Arc::new(Db { conn: Mutex::new(conn), sealed, _opened: opened }), trust_new_identities, changed: Arc::default() };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.lock();
        let base = if self.db.sealed { seal::SEALED } else { 0 };
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let found = if version == 0 { 0 } else { version - base };
        if found > schema::KNOWN_VERSION {
            // Never open what a newer moho wrote: reading it with older rules and writing back would damage it.
            return Err(SignalStoreError::NewerSchema { found, known: schema::KNOWN_VERSION });
        }
        if found < 1 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(schema::V1)?;
            // From the first step, so there is never a store that is half one kind and half the other.
            if self.db.sealed {
                kv_set(&tx, SEALED_WITH, b"1")?;
            }
            tx.pragma_update(None, "user_version", base + 1)?;
            tx.commit()?;
        }
        if found < 2 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(schema::V2)?;
            tx.pragma_update(None, "user_version", base + 2)?;
            tx.commit()?;
        }
        if found < 3 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(schema::V3)?;
            tx.pragma_update(None, "user_version", base + 3)?;
            tx.commit()?;
        }
        if self.db.sealed && kv_get(&conn, SEALED_WITH)?.as_deref() != Some(b"1") {
            return Err(SignalStoreError::OtherKey);
        }
        Ok(())
    }

    /// Whether what this store holds is sealed. One an older moho made is not.
    pub fn is_sealed(&self) -> bool {
        self.db.sealed
    }

    /// Reads the whole file and the account's own keys: whether this is a store to rely on.
    fn look_over(&self) -> Result<()> {
        let said: String = self.read(|conn| Ok(conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?))?;
        if said != "ok" {
            return Err(SignalStoreError::Setup(anyhow::anyhow!("the new store is damaged: {said}")));
        }
        self.own_identity()?;
        Ok(())
    }

    /// The store as the bytes of an unsealed database, for the account's own file, which has a passphrase instead of
    /// this computer's key. Nothing unsealed touches the disk.
    pub fn to_unsealed_bytes(&self) -> Result<Vec<u8>> {
        let mut plain = Self::unsealed_in_memory()?;
        self.read(|conn| seal::copy(conn, &mut plain))?;
        Ok(plain.serialize(rusqlite::MAIN_DB)?.to_vec())
    }

    /// Fills this new, empty store from such bytes.
    pub fn fill_from_unsealed_bytes(&self, bytes: &[u8]) -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        // A file 1.7.1 or older made says that it has a write-ahead log beside it, and a database in memory cannot have
        // one. These two bytes are where it says so (SQLite's documentation of sqlite3_deserialize gives this way); the
        // log itself was written into the file before it was exported.
        let mut bytes = zeroize::Zeroizing::new(bytes.to_vec());
        if let Some(format) = bytes.get_mut(18..20) {
            format.fill(1);
        }
        conn.deserialize_read_exact(rusqlite::MAIN_DB, &bytes[..], bytes.len(), false)?;
        // Brought up to date there first: the file may be from an older moho.
        let from = Self::init_unsealed(conn)?;
        let from = from.lock();
        self.write(|tx| kv_delete(tx, SEALED_WITH))?;
        seal::copy(&from, &mut self.lock())?;
        if self.db.sealed {
            self.write(|tx| kv_set(tx, SEALED_WITH, b"1"))?;
        }
        Ok(())
    }

    fn init_unsealed(conn: Connection) -> Result<Self> {
        seal::install(&conn, None)?;
        let store = Self { db: Arc::new(Db { conn: Mutex::new(conn), sealed: false, _opened: None }), trust_new_identities: OnNewIdentity::Trust, changed: Arc::default() };
        store.migrate()?;
        Ok(store)
    }

    fn unsealed_in_memory() -> Result<Connection> {
        let store = Self::init_unsealed(Connection::open_in_memory()?)?;
        let db = Arc::try_unwrap(store.db).map_err(|_| SignalStoreError::InvalidFormat)?;
        Ok(db.conn.into_inner().unwrap_or_else(|e| e.into_inner()))
    }

    /// Whose identity key changed since this was last called.
    pub fn take_changed_identities(&self) -> Vec<String> {
        std::mem::take(&mut *self.changed.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn note_changed_identity(&self, name: &str) {
        let mut changed = self.changed.lock().unwrap_or_else(|e| e.into_inner());
        if !changed.iter().any(|n| n == name) {
            changed.push(name.to_string());
        }
    }

    /// The account's own identity key (the public half of its ACI identity).
    pub fn own_identity(&self) -> Result<Option<presage::libsignal_service::protocol::IdentityKey>> {
        let bytes = self.read(|conn| kv_get(conn, IdentityType::Aci.identity_key_pair_key()))?;
        let Some(bytes) = bytes else { return Ok(None) };
        let pair = IdentityKeyPair::try_from(&*bytes).map_err(SignalStoreError::Protocol)?;
        Ok(Some(*pair.identity_key()))
    }

    /// The identity key a person's account (by ACI) is known by, if a message from them or a session with them has
    /// brought one.
    pub fn identity_of(&self, aci: &str) -> Result<Option<presage::libsignal_service::protocol::IdentityKey>> {
        let record: Option<Vec<u8>> = self.read(|conn| Ok(conn.query_row("SELECT unseal(record) FROM identities WHERE address = sealkey(?1) AND identity = 'aci'", [aci], |row| row.get(0)).optional()?))?;
        record.map(|bytes| presage::libsignal_service::protocol::IdentityKey::decode(&bytes)).transpose().map_err(SignalStoreError::Protocol)
    }

    /// A small named value the client keeps for itself (settings the phone synced, say), apart from the library's data.
    pub fn blob(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.read(|conn| kv_get(conn, &format!("moho:{name}")))
    }

    pub fn set_blob(&self, name: &str, value: &[u8]) -> Result<()> {
        self.write(|tx| kv_set(tx, &format!("moho:{name}"), value))
    }

    /// Forgets a small named value.
    pub fn forget_blob(&self, name: &str) -> Result<()> {
        self.write(|tx| kv_delete(tx, &format!("moho:{name}")))
    }

    /// The names of the values that begin with `prefix` and hold exactly `value`.
    pub fn blobs_holding(&self, prefix: &str, value: &[u8]) -> Result<Vec<String>> {
        let whole = format!("moho:{prefix}");
        self.read(|conn| {
            let mut stmt = conn.prepare("SELECT unseal(key) FROM kv WHERE substr(unseal(key), 1, length(?1)) = ?1 AND unseal(value) = ?2")?;
            let rows = stmt.query_map(params![whole, value], |row| row.get::<_, String>(0))?;
            Ok(rows.filter_map(|r| r.ok()).filter_map(|k| k.strip_prefix("moho:").map(String::from)).collect())
        })
    }

    /// Moves everything the write-ahead log holds into the main file, so the file alone is the store and can be renamed.
    pub fn checkpoint(&self) -> Result<()> {
        self.read(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            Ok(())
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while the lock was held leaves SQLite itself consistent (it rolls the open transaction back), so the
        // connection is still good to use.
        self.db.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs a read.
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        f(&self.lock())
    }

    /// Runs a write in a transaction that takes the write lock at once (a deferred one that read before it wrote could
    /// fail with `SQLITE_BUSY` where no timeout helps).
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }
}

fn kv_get(conn: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    Ok(conn.query_row("SELECT unseal(value) FROM kv WHERE key = sealkey(?1)", [key], |row| row.get(0)).optional()?)
}

fn kv_set(conn: &Connection, key: &str, value: &[u8]) -> Result<()> {
    conn.execute("INSERT OR REPLACE INTO kv (key, value) VALUES (sealkey(?1), seal(?2))", params![key, value])?;
    Ok(())
}

fn kv_delete(conn: &Connection, key: &str) -> Result<()> {
    conn.execute("DELETE FROM kv WHERE key = sealkey(?1)", [key])?;
    Ok(())
}

/// Every table that holds the account's protocol state: gone when the device is unlinked, since none of it is any use
/// to a device that no longer exists.
const PROTOCOL_TABLES: [&str; 7] =
    ["sessions", "identities", "pre_keys", "signed_pre_keys", "kyber_pre_keys", "base_keys_seen", "sender_keys"];

/// Everything that is about people and what was said, each table after the ones that point at it.
const CONTENT_TABLES: [&str; 11] = [
    "thread_messages",
    "threads",
    "contacts_verification_state",
    "contacts",
    "profile_avatars",
    "profiles",
    "profile_keys",
    "group_avatars",
    "left_groups",
    "groups",
    "sticker_packs",
];

impl Store for SignalStore {
    type Error = SignalStoreError;
    type AciStore = SignalProtocolStore;
    type PniStore = SignalProtocolStore;

    /// Empties the whole store: for resetting a client that is about to be linked again.
    async fn clear(&mut self) -> Result<()> {
        self.write(|tx| {
            for table in PROTOCOL_TABLES.iter().chain(CONTENT_TABLES.iter()) {
                tx.execute(&format!("DELETE FROM {table}"), [])?;
            }
            tx.execute("DELETE FROM kv WHERE key != sealkey(?1)", [SEALED_WITH])?;
            Ok(())
        })
    }

    fn aci_protocol_store(&self) -> Self::AciStore {
        SignalProtocolStore { store: self.clone(), identity: IdentityType::Aci }
    }

    fn pni_protocol_store(&self) -> Self::PniStore {
        SignalProtocolStore { store: self.clone(), identity: IdentityType::Pni }
    }
}

impl StateStore for SignalStore {
    type StateStoreError = SignalStoreError;

    async fn load_registration_data(&self) -> Result<Option<RegistrationData>> {
        self.read(|conn| kv_get(conn, REGISTRATION))?
            .map(|bytes| serde_json::from_slice(&bytes))
            .transpose()
            .map_err(From::from)
    }

    async fn save_registration_data(&mut self, state: &RegistrationData) -> Result<()> {
        let value = serde_json::to_vec(state)?;
        self.write(|tx| kv_set(tx, REGISTRATION, &value))
    }

    async fn is_registered(&self) -> bool {
        self.load_registration_data().await.ok().flatten().is_some()
    }

    /// Forgets that this is a linked device and every key it had, and keeps what people said and who they are.
    async fn clear_registration(&mut self) -> Result<()> {
        self.write(|tx| {
            for key in [
                REGISTRATION,
                IdentityType::Aci.identity_key_pair_key(),
                IdentityType::Pni.identity_key_pair_key(),
                SENDER_CERTIFICATE,
                MASTER_KEY,
                ACCOUNT_ENTROPY_POOL,
            ] {
                kv_delete(tx, key)?;
            }
            for table in PROTOCOL_TABLES {
                tx.execute(&format!("DELETE FROM {table}"), [])?;
            }
            Ok(())
        })
    }

    async fn set_aci_identity_key_pair(&self, key_pair: IdentityKeyPair) -> Result<()> {
        let value = key_pair.serialize();
        self.write(|tx| kv_set(tx, IdentityType::Aci.identity_key_pair_key(), &value))
    }

    async fn set_pni_identity_key_pair(&self, key_pair: IdentityKeyPair) -> Result<()> {
        let value = key_pair.serialize();
        self.write(|tx| kv_set(tx, IdentityType::Pni.identity_key_pair_key(), &value))
    }

    async fn sender_certificate(&self) -> Result<Option<SenderCertificate>> {
        self.read(|conn| kv_get(conn, SENDER_CERTIFICATE))?
            .map(|bytes| SenderCertificate::deserialize(&bytes))
            .transpose()
            .map_err(From::from)
    }

    async fn save_sender_certificate(&self, certificate: &SenderCertificate) -> Result<()> {
        let value = certificate.serialized()?.to_vec();
        self.write(|tx| kv_set(tx, SENDER_CERTIFICATE, &value))
    }

    async fn fetch_master_key(&self) -> Result<Option<MasterKey>> {
        self.read(|conn| kv_get(conn, MASTER_KEY))?
            .map(|bytes| MasterKey::from_slice(&bytes))
            .transpose()
            .map_err(|_| SignalStoreError::InvalidFormat)
    }

    async fn store_master_key(&self, master_key: Option<&MasterKey>) -> Result<()> {
        self.write(|tx| match master_key {
            Some(key) => kv_set(tx, MASTER_KEY, &key.inner[..]),
            None => kv_delete(tx, MASTER_KEY),
        })
    }

    async fn fetch_account_entropy_pool(&self) -> Result<Option<AccountEntropyPool>> {
        self.read(|conn| kv_get(conn, ACCOUNT_ENTROPY_POOL))?
            .map(|bytes| {
                let text = std::str::from_utf8(&bytes).map_err(|_| SignalStoreError::InvalidFormat)?;
                AccountEntropyPool::from_str(text).map_err(|_| SignalStoreError::InvalidFormat)
            })
            .transpose()
    }

    async fn store_account_entropy_pool(&self, aep: Option<&AccountEntropyPool>) -> Result<()> {
        self.write(|tx| match aep {
            Some(pool) => kv_set(tx, ACCOUNT_ENTROPY_POOL, pool.to_string().as_bytes()),
            None => kv_delete(tx, ACCOUNT_ENTROPY_POOL),
        })
    }
}
