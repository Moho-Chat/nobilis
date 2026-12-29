//! The values of a sealed store (#372, D7).
//!
//! SQLite's own file stays SQLite's: what is sealed is what goes in the columns. Three SQL functions do it, so that a
//! statement says at the column which it is:
//!
//! - `seal(x)` under a fresh random nonce, for everything that is only ever read back: records, names, messages.
//! - `sealkey(x)` under a nonce made from the value itself, for what a row is found or joined by. The same value always
//!   seals to the same bytes, so an index works; whoever has the file sees that two rows are about the same person, and
//!   not who.
//! - `unseal(x)`, for both.
//!
//! In a store that is not sealed (one an older moho made, which stays as it is until the account is linked again) all
//! three answer what they were given.
//!
//! What stays readable in a sealed store is what SQLite itself sorts and counts by: when each message was sent, how many
//! there are, the numbers of pre-keys and devices, how long a message has before it disappears.

use super::{Result, SignalStoreError};
use crate::vault::Vault;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hmac012::Mac;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use rusqlite::Connection;
use std::sync::Arc;
use zeroize::Zeroizing;

/// Added to the schema's number in a sealed store, so an older moho takes it for a newer one's and leaves it alone.
pub(super) const SEALED: i64 = 1000;

const FORMAT: u8 = 1;
const TEXT: u8 = 0;
const BLOB: u8 = 1;
const HEADER: usize = 2;
const NONCE: usize = 24;

pub(super) struct Seal {
    key: Zeroizing<[u8; 32]>,
    nonces: Zeroizing<[u8; 32]>,
}

impl Seal {
    pub(super) fn new(vault: &Vault) -> Self {
        Self { key: vault.subkey("signal store values"), nonces: vault.subkey("signal store lookup nonces") }
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(self.key.as_ref().into())
    }

    fn put(&self, value: ValueRef<'_>, lookup: bool) -> std::result::Result<Value, String> {
        let (kind, plain) = match value {
            ValueRef::Null => return Ok(Value::Null),
            ValueRef::Text(t) => (TEXT, t),
            ValueRef::Blob(b) => (BLOB, b),
            other => return Err(format!("a {} is not sealed", other.data_type())),
        };
        let mut nonce = [0u8; NONCE];
        if lookup {
            let mut mac = <hmac012::Hmac<sha2::Sha256> as Mac>::new_from_slice(self.nonces.as_ref()).map_err(|e| e.to_string())?;
            mac.update(&[kind]);
            mac.update(plain);
            nonce.copy_from_slice(&mac.finalize().into_bytes()[..NONCE]);
        } else {
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
        }
        let mut out = vec![FORMAT, kind];
        out.extend_from_slice(&nonce);
        let sealed = self.cipher().encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: &out[..HEADER] }).map_err(|_| "sealing failed".to_string())?;
        out.extend_from_slice(&sealed);
        Ok(Value::Blob(out))
    }

    fn get(&self, value: ValueRef<'_>) -> std::result::Result<Value, String> {
        let sealed = match value {
            ValueRef::Null => return Ok(Value::Null),
            ValueRef::Blob(b) if b.len() >= HEADER + NONCE && b[0] == FORMAT => b,
            // Never passed through: a value that is not sealed was not put here by moho.
            _ => return Err("a value in a sealed store is not sealed".to_string()),
        };
        let plain = self
            .cipher()
            .decrypt(XNonce::from_slice(&sealed[HEADER..HEADER + NONCE]), Payload { msg: &sealed[HEADER + NONCE..], aad: &sealed[..HEADER] })
            .map_err(|_| "a value in the store does not open with this computer's key".to_string())?;
        match sealed[1] {
            TEXT => String::from_utf8(plain).map(Value::Text).map_err(|_| "a sealed text is not text".to_string()),
            _ => Ok(Value::Blob(plain)),
        }
    }
}

/// Gives a connection the three functions; without a `seal` they change nothing.
pub(super) fn install(conn: &Connection, seal: Option<Arc<Seal>>) -> Result<()> {
    fn answer(ctx: &Context<'_>, f: impl FnOnce(ValueRef<'_>) -> std::result::Result<Value, String>) -> rusqlite::Result<Value> {
        f(ctx.get_raw(0)).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
    }
    fn as_is(value: ValueRef<'_>) -> std::result::Result<Value, String> {
        Value::try_from(value).map_err(|e| e.to_string())
    }
    let once = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY;
    let same = once | FunctionFlags::SQLITE_DETERMINISTIC;
    let s = seal.clone();
    conn.create_scalar_function("seal", 1, once, move |ctx| answer(ctx, |v| s.as_ref().map_or_else(|| as_is(v), |s| s.put(v, false))))?;
    let s = seal.clone();
    conn.create_scalar_function("sealkey", 1, same, move |ctx| answer(ctx, |v| s.as_ref().map_or_else(|| as_is(v), |s| s.put(v, true))))?;
    conn.create_scalar_function("unseal", 1, same, move |ctx| answer(ctx, |v| seal.as_ref().map_or_else(|| as_is(v), |s| s.get(v))))?;
    Ok(())
}

/// How a column is kept in a sealed store.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Kept {
    Plain,
    Lookup,
    Sealed,
}

/// Every table and column, and how each is kept. A test holds it to what the schema makes.
pub(super) const TABLES: &[(&str, &[(&str, Kept)])] = {
    use Kept::{Lookup as K, Plain as P, Sealed as S};
    &[
        ("kv", &[("key", K), ("value", S)]),
        ("sessions", &[("address", K), ("device_id", P), ("identity", P), ("record", S)]),
        ("identities", &[("address", K), ("identity", P), ("record", S)]),
        ("pre_keys", &[("id", P), ("identity", P), ("record", S)]),
        ("signed_pre_keys", &[("id", P), ("identity", P), ("record", S)]),
        ("kyber_pre_keys", &[("id", P), ("identity", P), ("record", S), ("is_last_resort", P)]),
        ("base_keys_seen", &[("kyber_pre_key_id", P), ("signed_pre_key_id", P), ("identity", P), ("base_key", K)]),
        ("sender_keys", &[("address", K), ("device_id", P), ("identity", P), ("distribution_id", K), ("record", S)]),
        (
            "contacts",
            &[
                ("uuid", K),
                ("phone_number", S),
                ("name", S),
                ("profile_key", S),
                ("expire_timer", P),
                ("expire_timer_version", P),
                ("inbox_position", P),
                ("avatar", S),
            ],
        ),
        ("contacts_verification_state", &[("destination_aci", K), ("identity_key", S), ("is_verified", P)]),
        ("profile_keys", &[("uuid", K), ("key", S)]),
        (
            "profiles",
            &[
                ("uuid", K),
                ("given_name", S),
                ("family_name", S),
                ("about", S),
                ("about_emoji", S),
                ("avatar", S),
                ("unrestricted_unidentified_access", P),
            ],
        ),
        ("profile_avatars", &[("uuid", K), ("bytes", S)]),
        (
            "groups",
            &[
                ("master_key", K),
                ("title", S),
                ("revision", P),
                ("invite_link_password", S),
                ("access_control", S),
                ("avatar", S),
                ("description", S),
                ("members", S),
                ("pending_members", S),
                ("requesting_members", S),
                ("disappearing_messages_timer", P),
                ("announcements_only", P),
                ("banned_members", S),
            ],
        ),
        ("left_groups", &[("master_key", K)]),
        ("group_avatars", &[("group_master_key", K), ("bytes", S)]),
        ("threads", &[("id", P), ("group_master_key", K), ("recipient_id", K)]),
        (
            "thread_messages",
            &[
                ("ts", P),
                ("thread_id", P),
                ("sender_service_id", K),
                ("sender_device_id", P),
                ("destination_service_id", S),
                ("needs_receipt", P),
                ("unidentified_sender", P),
                ("content_body", S),
                ("was_plaintext", P),
                ("server_ts", P),
                ("pni_verified", S),
            ],
        ),
        ("sticker_packs", &[("id", K), ("key", S), ("manifest", S)]),
        (
            "expiries",
            &[("buffer_id", K), ("msg_id", K), ("thread_remote", S), ("sent_ms", P), ("seconds", P), ("deadline", P)],
        ),
    ]
};

/// Copies every row of one store into another that is empty, each kept the way its own store keeps things, and checks
/// that the copy says the same. For an account's file (`backup`), which is unsealed inside its own passphrase.
pub(super) fn copy(from: &Connection, to: &mut Connection) -> Result<()> {
    let tx = to.transaction()?;
    for (table, columns) in TABLES {
        let read = unsealed_rows(table, columns);
        let put = columns.iter().enumerate().map(|(i, (_, kept))| match kept {
            Kept::Plain => format!("?{}", i + 1),
            Kept::Lookup => format!("sealkey(?{})", i + 1),
            Kept::Sealed => format!("seal(?{})", i + 1),
        });
        let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
        let mut insert = tx.prepare(&format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), put.collect::<Vec<_>>().join(", ")))?;
        let mut rows = from.prepare(&read)?;
        let mut rows = rows.query([])?;
        while let Some(row) = rows.next()? {
            let values = (0..columns.len()).map(|i| row.get::<_, Value>(i)).collect::<rusqlite::Result<Vec<_>>>()?;
            insert.execute(rusqlite::params_from_iter(values))?;
        }
        // Row for row, in the order they were read.
        let (mut was, mut is) = (from.prepare(&read)?, tx.prepare(&read)?);
        let (mut was, mut is) = (was.query([])?, is.query([])?);
        loop {
            let (a, b) = (was.next()?, is.next()?);
            let same = match (a, b) {
                (None, None) => break,
                (Some(a), Some(b)) => (0..columns.len()).try_fold(true, |same, i| Ok::<_, rusqlite::Error>(same && a.get_ref(i)? == b.get_ref(i)?))?,
                _ => false,
            };
            if !same {
                return Err(SignalStoreError::Setup(anyhow::anyhow!("the copy of {table} is not what was copied")));
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn unsealed_rows(table: &str, columns: &[(&str, Kept)]) -> String {
    let columns: Vec<String> = columns.iter().map(|(name, kept)| if *kept == Kept::Plain { name.to_string() } else { format!("unseal({name})") }).collect();
    format!("SELECT {} FROM {table} ORDER BY rowid", columns.join(", "))
}
