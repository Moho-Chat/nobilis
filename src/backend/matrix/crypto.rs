//! `OlmMachine` wrapper: the E2EE state machine glue between the
//! hand-rolled Client-Server API client (see http.rs/mod.rs) and
//! `matrix-sdk-crypto`'s Olm/Megolm implementation.
//!
//! `ruma_client_api`'s Request/Response types (`upload_keys::v3::Request`
//! etc.) do NOT implement plain `serde::Serialize`/`Deserialize` on the
//! outer struct - the `#[request]`/`#[response]` macros instead generate
//! `OutgoingRequest`/`IncomingResponse` trait impls tied to real
//! `http::Request`/`http::Response` types, for clients that want ruma to
//! own the whole HTTP transport. This backend doesn't (see mod.rs's doc
//! comment on why - it hand-rolls its own reqwest-based transport like
//! every other backend here), so this module instead reads/writes these
//! types' plain `pub` fields directly and hand-assembles the JSON bodies
//! itself, matching the wire format directly (confirmed against the C-S
//! API spec and the actual ruma-client-api 0.24.0 source, not guessed).
//! Individual field types (`Raw<T>`, `BTreeMap<OwnedXId, Raw<T>>`, etc.)
//! *do* implement real Serialize, so this is a legitimate, spec-faithful
//! approach, not a hack.
//!
//! Trust settings are hardcoded per the plan's Open decisions: no
//! cross-signing/device-verification UX exists in this project (out of
//! scope for v1), so both settings below are explicit overrides of the
//! crate's own cross-signing-assuming production defaults, not just
//! "left on default":
//! - `TrustRequirement::Untrusted` - decrypt from any device, verified or
//!   not.
//! - `CollectStrategy::AllDevices` - share room keys with every device,
//!   not just cross-signed ones (the crate's own `Default`,
//!   `IdentityBasedStrategy`, would silently fail to share with most real
//!   devices - including the user's own other clients - without
//!   cross-signing set up).

use super::cryptostore::{self, Found, Stores};
use super::http;
use anyhow::{Context, Result};
use js_int::UInt;
use matrix_sdk_crypto::olm::EncryptionSettings;
use matrix_sdk_crypto::types::requests::AnyOutgoingRequest;
use matrix_sdk_crypto::{
    CollectStrategy, DecryptionSettings, EncryptionSyncChanges, OlmMachine, OlmMachineBuilder, TrustRequirement,
};
use matrix_sdk_sqlite::SqliteCryptoStore;
// For `event_type()` on a verification step's content - the wire needs the
// name of the event, and only the trait knows it.
use ruma_events::MessageLikeEventContent;
use ruma_client_api::keys::{claim_keys, get_keys, upload_keys, upload_signatures};
use ruma_client_api::sync::sync_events::DeviceLists;
use ruma_client_api::to_device::send_event_to_device;
use ruma_common::serde::Raw;
use ruma_common::{DeviceId, OneTimeKeyAlgorithm, OwnedDeviceId, OwnedOneTimeKeyId, OwnedUserId, RoomId, UserId};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use tokio::sync::Mutex as AsyncMutex;

/// PBKDF2 rounds for a key export, matching what Element writes.
const EXPORT_ROUNDS: u32 = 500_000;

pub fn decryption_settings() -> DecryptionSettings {
    DecryptionSettings { sender_device_trust_requirement: TrustRequirement::Untrusted }
}

pub fn encryption_settings() -> EncryptionSettings {
    EncryptionSettings { sharing_strategy: CollectStrategy::AllDevices, ..Default::default() }
}

/// One account's running `OlmMachine` plus the lock the crate's own
/// tutorial documents as required: `outgoing_requests()`/
/// `get_missing_sessions()`/`share_room_key()` can each return duplicate/
/// overlapping requests if called concurrently, since they're all
/// read-then-produce over the same underlying state.
pub struct CryptoSession {
    pub machine: OlmMachine,
    outgoing_lock: AsyncMutex<()>,
    /// The store's folder is not wiped while this is held.
    _opened: crate::atrest::Opened,
}

/// Turns an account id (`matrix:@alice:example.org`) into a filesystem-safe
/// directory name - `@`/`:` aren't valid on every filesystem this could
/// run on.
pub(super) fn sanitize_account_id(account_id: &str) -> String {
    account_id.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect()
}

/// Deletes an account's crypto store.
///
/// Device keys, Olm sessions, the account's own identity - everything that
/// makes this installation *that device*. Removing the account and leaving
/// this behind means adding the same account again silently adopts a device
/// that the homeserver may have forgotten, with sessions to people whose keys
/// have moved on; what that looks like from the outside is a room that will
/// not decrypt and a device list with a stranger in it.
///
/// Best-effort by design. A store that cannot be removed is worth a line in
/// the log, not a refusal to remove the account - the account is going either
/// way, and refusing would leave the caller with half a removal.
pub fn forget(data_dir: &Path, account_id: &str) {
    Stores::of(data_dir, account_id).forget();
}

/// Whether opening the store failed because it holds a different device.
///
/// Matched on the message because the SDK models it as one variant among
/// many in an error type this does not otherwise inspect, and the wording is
/// its own: "the account in the store doesn't match the account in the
/// constructor". Deliberately narrow - anything else is a real failure and
/// must not cause a store to be thrown away.
fn is_wrong_device(e: &impl std::fmt::Display) -> bool {
    let said = e.to_string();
    said.contains("doesn't match the account in the constructor")
        || said.contains("does not match the account in the constructor")
}

/// Takes out of a store the identities the library no longer reads: those with
/// a cross-signing key that is not exactly one key. Answers with whose.
///
/// matrix-sdk-crypto before 0.20.1 accepted a master key with a second key
/// beside the real one - put there by a homeserver, to be trusted in its place
/// (RUSTSEC-2026-0699) - and stored it. 0.20.1 refuses it wherever it is read,
/// the store included, and does so by failing the whole operation: the user's
/// devices cannot be listed, and every `/keys/query` that asks about them
/// fails for everybody else in it, for ever. So the row goes, and with it
/// whatever trust was put in it; the identity is fetched afresh and starts
/// unverified.
///
/// Only that. A row this cannot make sense of is the library's to judge.
fn drop_malformed_identities(store_dir: &Path) -> Result<Vec<String>> {
    let path = store_dir.join(cryptostore::DATABASE);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let db = rusqlite::Connection::open(&path).context("opening the store to look at its identities")?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    // Not there in a store that was never finished, or older than the table.
    let there: bool = db.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'identity'", [], |row| row.get(0))?;
    if !there {
        return Ok(Vec::new());
    }
    let mut dropped = Vec::new();
    let mut rows = db.prepare("SELECT user_id, data FROM identity")?;
    let rows = rows.query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)))?.collect::<Result<Vec<_>, _>>()?;
    for (user_id, data) in rows {
        if identity_is_malformed(&data) {
            db.execute("DELETE FROM identity WHERE user_id = ?1", [&user_id])?;
            dropped.push(String::from_utf8_lossy(&user_id).into_owned());
        }
    }
    Ok(dropped)
}

/// Whether a stored identity has a cross-signing key made of any number of
/// keys but one. As the library writes it: `{"Own" | "Other": {"master_key":
/// {"keys": {"ed25519:...": "..."}}, ...}}`, in MessagePack.
fn identity_is_malformed(data: &[u8]) -> bool {
    let Ok(stored) = rmp_serde::from_slice::<Value>(data) else { return false };
    let Some(identity) = stored.as_object().and_then(|kinds| kinds.values().next()) else { return false };
    ["master_key", "self_signing_key", "user_signing_key"]
        .iter()
        .filter_map(|which| identity[which]["keys"].as_object())
        .any(|keys| keys.len() != 1)
}

impl CryptoSession {
    /// Opens this account's crypto store, or makes one: see `cryptostore` for where it is and which is sealed. If the
    /// store already has Olm identity keys for this user/device pair, those are reused (this is what makes device_id
    /// reuse across restarts actually matter - see auth.rs's module doc).
    pub async fn open(data_dir: &Path, account_id: &str, user_id: &UserId, device_id: &DeviceId) -> Result<Self> {
        let stores = Stores::of(data_dir, account_id);
        let dir = match stores.find(device_id).await? {
            Found::Sealed(dir) => dir,
            Found::Unsealed(dir) => match Self::open_unsealed(&dir, user_id, device_id).await? {
                Some(session) => return Ok(session),
                // A store belonging to a different device, which happens whenever
                // somebody signs in again: the homeserver mints a new device, and
                // the store on disk still holds the old one's Olm identity. The
                // SDK refuses to open it, and refuses again every minute for ever
                // - so the account never syncs, never shows an invitation, never
                // does anything, and says "connecting" while it fails.
                //
                // Its device keys are of no use any more: they belong to a device
                // the server no longer knows. Its room keys are what old messages
                // are read with, so those go into the new device's store.
                None => {
                    tracing::warn!("matrix crypto: the store belongs to a device that has been replaced; making a new one");
                    match Self::build(&stores, user_id, device_id, None, None).await? {
                        Some(dir) => dir,
                        None => return Self::start_over_unsealed(&stores, user_id, device_id).await,
                    }
                }
            },
            Found::Nothing => match Self::build(&stores, user_id, device_id, None, None).await? {
                Some(dir) => dir,
                None => return Self::start_over_unsealed(&stores, user_id, device_id).await,
            },
        };

        let opened = crate::atrest::Opened::new(&dir);
        let vault = crate::vault::vault()?;
        let store = SqliteCryptoStore::open_with_key(&dir, Some(&*cryptostore::key(&vault))).await.context("opening matrix crypto store")?;
        stores.catch_up(&dir, &vault, &store).await;
        let machine = OlmMachineBuilder::new(user_id, device_id).with_crypto_store(store).build().await.context("initializing OlmMachine")?;
        stores.note_sealed(device_id);
        if !stores.retire(&dir) {
            // The connection before this one still has the old store open. It has been told to stop.
            tokio::spawn(async move {
                for _ in 0..60 {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if stores.retire(&dir) {
                        return;
                    }
                }
            });
        }
        Ok(Self { machine, outgoing_lock: AsyncMutex::new(()), _opened: opened })
    }

    /// Opens a store from before stores were sealed. `None` when it is another device's.
    async fn open_unsealed(dir: &Path, user_id: &UserId, device_id: &DeviceId) -> Result<Option<Self>> {
        let opened = crate::atrest::Opened::new(dir);
        let dropped = {
            let dir = dir.to_path_buf();
            tokio::task::spawn_blocking(move || drop_malformed_identities(&dir)).await.context("checking the store's identities")?
        };
        let dropped = dropped.unwrap_or_else(|e| {
            tracing::warn!("matrix crypto: could not check the identities in {}: {e:#}", dir.display());
            Vec::new()
        });
        let store = SqliteCryptoStore::open(dir, None).await.context("opening matrix crypto store")?;
        let machine = match OlmMachineBuilder::new(user_id, device_id).with_crypto_store(store).build().await {
            Ok(machine) => machine,
            Err(e) if is_wrong_device(&e) => return Ok(None),
            Err(e) => return Err(e).context("initializing OlmMachine"),
        };
        if !dropped.is_empty() {
            tracing::warn!("matrix crypto: removed {} stored signing identity(ies) that held more than one key; asking the server again", dropped.len());
            machine.mark_all_tracked_users_as_dirty().await.context("asking for the removed identities again")?;
        }
        Ok(Some(Self { machine, outgoing_lock: AsyncMutex::new(()), _opened: opened }))
    }

    /// Without a vault, where that is allowed: a new store as it was before #372.
    async fn start_over_unsealed(stores: &Stores, user_id: &UserId, device_id: &DeviceId) -> Result<Self> {
        stores.forget();
        let dir = stores.unsealed();
        tokio::fs::create_dir_all(&dir).await.context("creating matrix crypto store directory")?;
        Self::open_unsealed(&dir, user_id, device_id).await?.context("initializing OlmMachine on a fresh store")
    }

    /// Makes this device's sealed store, around an Olm account made elsewhere if there is one.
    async fn build(
        stores: &Stores,
        user_id: &UserId,
        device_id: &DeviceId,
        account: Option<matrix_sdk_crypto::vodozemac::olm::Account>,
        secrets: Option<&matrix_sdk_crypto::types::SecretsBundle>,
    ) -> Result<Option<std::path::PathBuf>> {
        stores
            .build(device_id, |store| async move {
                let machine = OlmMachineBuilder::new(user_id, device_id)
                    .with_crypto_store(store)
                    .with_custom_account(account)
                    .build()
                    .await
                    .context("starting this device's encryption")?;
                if let Some(secrets) = secrets {
                    machine.store().import_secrets_bundle(secrets).await.context("importing the secrets the other device sent")?;
                }
                Ok(machine.identity_keys().ed25519.to_base64())
            })
            .await
    }

    /// Creates this account's crypto store around an Olm account made
    /// elsewhere, and imports the secrets another of the person's devices
    /// handed over, before anything is uploaded.
    ///
    /// For a QR sign-in, where the device id *is* the account's Curve25519
    /// key: the account has to exist before the device does, so it is made
    /// first and given to the store here rather than generated by it. And
    /// the secrets go in before the device keys are first uploaded, because
    /// that upload is what signs the device with the self-signing key when
    /// the store holds one - so the device arrives on the person's other
    /// devices already verified, rather than needing a separate signature.
    ///
    /// Anything already on disk for this account belonged to an earlier
    /// device. It is left as it is, and in use, until the account is saved as
    /// this device: `open` turns to the store made here then.
    pub async fn create_with_account(
        data_dir: &Path,
        account_id: &str,
        user_id: &UserId,
        device_id: &DeviceId,
        account: matrix_sdk_crypto::vodozemac::olm::Account,
        secrets: Option<&matrix_sdk_crypto::types::SecretsBundle>,
    ) -> Result<()> {
        let stores = Stores::of(data_dir, account_id);
        // Without a vault (never on Windows) it can only be the account's one unsealed store.
        let pickle = account.pickle();
        if Self::build(&stores, user_id, device_id, Some(account), secrets).await?.is_none() {
            stores.forget();
            let dir = stores.unsealed();
            tokio::fs::create_dir_all(&dir).await.context("creating matrix crypto store directory")?;
            let store = SqliteCryptoStore::open(&dir, None).await.context("opening matrix crypto store")?;
            let machine = OlmMachineBuilder::new(user_id, device_id).with_crypto_store(store).with_custom_account(Some(pickle.into())).build()
                .await
                .context("initializing OlmMachine with the QR sign-in's account")?;
            if let Some(secrets) = secrets {
                machine.store().import_secrets_bundle(secrets).await.context("importing the secrets the other device sent")?;
            }
        }
        Ok(())
    }

    /// Sends every request the machine currently wants sent (device key
    /// upload, key queries/claims, to-device messages) and feeds each
    /// response back in. Per the crate's own tutorial: a transient send
    /// failure for one request is logged and skipped rather than
    /// propagated - outgoing_requests() will just return it again next
    /// time this is called.
    pub async fn process_outgoing_requests(&self, homeserver_url: &str, access_token: &str) {
        let _guard = self.outgoing_lock.lock().await;
        let requests = match self.machine.outgoing_requests().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("matrix crypto: outgoing_requests() failed: {e}");
                return;
            }
        };
        for request in requests {
            if let Err(e) = self.send_one(homeserver_url, access_token, &request).await {
                tracing::warn!("matrix crypto: outgoing request failed (will retry next cycle): {e:#}");
            }
        }
    }

    /// Asks whoever has the key for a message this client cannot read.
    ///
    /// The one thing that makes an undecryptable message recoverable rather
    /// than permanent. Sent to our own other devices and to the sender's,
    /// any of which may still hold the Megolm session - and answered, if it
    /// is answered, by a forwarded key arriving as a to-device event on some
    /// later sync.
    ///
    /// The cancellation is sent first where there is one: it withdraws an
    /// earlier request for the same session, so a room full of unreadable
    /// history asks once per session rather than once per message.
    pub async fn request_room_key(&self, homeserver_url: &str, access_token: &str, event: &Value, room_id: &RoomId) -> Result<()> {
        let raw: Raw<matrix_sdk_crypto::types::events::room::encrypted::EncryptedEvent> =
            Raw::from_json_string(event.to_string()).context("re-serializing event to ask for its key")?;
        let (cancel, request) = self.machine.request_room_key(&raw, room_id).await.context("request_room_key")?;
        if let Some(cancel) = cancel {
            if let Err(e) = self.send_one(homeserver_url, access_token, &cancel).await {
                tracing::debug!("matrix crypto: withdrawing the older key request: {e:#}");
            }
        }
        self.send_one(homeserver_url, access_token, &request).await
    }

    /// Dispatches one `OutgoingVerificationRequest` - the kind returned
    /// directly by imperative verification calls (`request_verification()`,
    /// `VerificationRequest::accept()`/`start_sas()`, `Sas::confirm()`/
    /// `cancel()` - see verification.rs), as opposed to `KeysUpload`/
    /// `KeysQuery`/etc., which arrive via the queued `outgoing_requests()`
    /// path above. Reuses the exact same send_one dispatch (and, critically,
    /// its `mark_request_as_sent` call - required for the verification
    /// machine's own internal state to advance past "waiting to send", not
    /// just bookkeeping) rather than a separate code path.
    pub async fn send_verification_request(
        &self,
        homeserver_url: &str,
        access_token: &str,
        request: matrix_sdk_crypto::types::requests::OutgoingVerificationRequest,
    ) -> Result<()> {
        let outgoing: matrix_sdk_crypto::types::requests::OutgoingRequest = request.into();
        self.send_one(homeserver_url, access_token, &outgoing).await
    }

    /// Uploads any room keys that still need backing up, if this account
    /// has key backup enabled (see backup.rs's setup_recovery_key/
    /// restore_from_recovery_key). Unlike KeysUpload/KeysQuery/ToDevice/
    /// etc., a pending backup upload isn't part of the queued
    /// outgoing_requests() flow above - matrix-sdk-crypto's BackupMachine
    /// tracks it entirely separately (there's no `AnyOutgoingRequest`
    /// variant for it) - so this is its own dispatch call, not a new arm
    /// in send_one. A no-op (returns immediately) when backup isn't
    /// enabled or there's nothing new to back up.
    pub async fn run_pending_backup(&self, homeserver_url: &str, access_token: &str) {
        let backup_machine = self.machine.backup_machine();
        // Asked before backing up rather than after, because the crypto
        // machine warns every time it is asked to back up without a key -
        // once per sync cycle, per account, forever. That was 451 lines in
        // one session, which is how a log stops being somewhere anybody
        // looks for the warnings that matter.
        if !backup_machine.enabled().await {
            return;
        }
        let pending = match backup_machine.backup().await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("matrix crypto: backup_machine().backup() failed: {e}");
                return;
            }
        };
        let Some((request_id, request)) = pending else { return };

        let base = homeserver_url.trim_end_matches('/');
        let url = format!(
            "{base}/_matrix/client/v3/room_keys/keys?version={}",
            url::form_urlencoded::byte_serialize(request.version.as_bytes()).collect::<String>()
        );
        let body = serde_json::json!({ "rooms": request.rooms });
        let resp = match http::put_json(&url, access_token, body).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("matrix crypto: uploading backup keys failed (will retry next cycle): {e:#}");
                return;
            }
        };
        let etag = resp["etag"].as_str().unwrap_or_default().to_string();
        let count = resp["count"].as_u64().and_then(|n| UInt::try_from(n).ok()).unwrap_or_default();
        let response = ruma_client_api::backup::add_backup_keys::v3::Response::new(etag, count);
        if let Err(e) = self.machine.mark_request_as_sent(&request_id, &response).await {
            tracing::warn!("matrix crypto: mark_request_as_sent(KeysBackup) failed: {e}");
        }
    }

    async fn send_one(&self, homeserver_url: &str, access_token: &str, request: &matrix_sdk_crypto::types::requests::OutgoingRequest) -> Result<()> {
        let base = homeserver_url.trim_end_matches('/');
        match request.request() {
            AnyOutgoingRequest::KeysUpload(req) => {
                // Built field by field rather than as one literal, because a
                // literal turns an absent value into an explicit `null` and
                // the specification says these fields are *absent* when there
                // is nothing to send.
                //
                // Not a nicety. Synapse accepts `"device_keys": null` and
                // ignores it; a stricter homeserver validates the body and
                // refuses the whole request - poast.org answers
                // `M_INVALID_PARAM: device_keys must not be null`, on every
                // sync cycle, forever, because the retry never changes. The
                // consequence is that this device's identity is never
                // published at all: nobody else can start an Olm session with
                // it, so messages encrypted to it may be undecryptable and the
                // device is not properly announced to any room it is in.
                let mut body = serde_json::Map::new();
                if let Some(device_keys) = &req.device_keys {
                    body.insert("device_keys".into(), serde_json::to_value(device_keys)?);
                }
                // Empty maps are omitted for the same reason: "here are no
                // keys" and "I am not uploading keys" are different requests,
                // and only the second one is what an empty upload means.
                if !req.one_time_keys.is_empty() {
                    body.insert("one_time_keys".into(), serde_json::to_value(&req.one_time_keys)?);
                }
                if !req.fallback_keys.is_empty() {
                    body.insert("fallback_keys".into(), serde_json::to_value(&req.fallback_keys)?);
                }
                let body = serde_json::Value::Object(body);
                let resp = http::post_json(&format!("{base}/_matrix/client/v3/keys/upload"), Some(access_token), body).await.context("keys/upload")?;
                let mut one_time_key_counts: BTreeMap<OneTimeKeyAlgorithm, UInt> = BTreeMap::new();
                if let Some(obj) = resp["one_time_key_counts"].as_object() {
                    for (k, v) in obj {
                        if let Some(n) = v.as_u64() {
                            one_time_key_counts.insert(OneTimeKeyAlgorithm::from(k.as_str()), UInt::try_from(n).unwrap_or_default());
                        }
                    }
                }
                let response = upload_keys::v3::Response::new(one_time_key_counts);
                self.machine.mark_request_as_sent(request.request_id(), &response).await.context("mark_request_as_sent(KeysUpload)")?;
            }
            AnyOutgoingRequest::KeysQuery(req) => {
                let body = serde_json::json!({ "device_keys": req.device_keys });
                let resp = http::post_json(&format!("{base}/_matrix/client/v3/keys/query"), Some(access_token), body).await.context("keys/query")?;
                let mut response = get_keys::v3::Response::new();
                response.device_keys = raw_nested_map(&resp["device_keys"]);
                response.master_keys = raw_map(&resp["master_keys"]);
                response.self_signing_keys = raw_map(&resp["self_signing_keys"]);
                response.user_signing_keys = raw_map(&resp["user_signing_keys"]);
                if let Some(obj) = resp["failures"].as_object() {
                    for (k, v) in obj {
                        response.failures.insert(k.clone(), v.clone());
                    }
                }
                self.machine.mark_request_as_sent(request.request_id(), &response).await.context("mark_request_as_sent(KeysQuery)")?;
            }
            AnyOutgoingRequest::KeysClaim(req) => {
                self.send_keys_claim(homeserver_url, access_token, request.request_id(), req).await?;
            }
            AnyOutgoingRequest::ToDeviceRequest(req) => {
                self.send_to_device_request(homeserver_url, access_token, request.request_id(), req).await?;
            }
            // The signature that makes a verification mean something outside
            // this client. Skipped here for a long time, which is why a
            // device verified in moho still read as unverified in Element:
            // the emoji matched, both sides agreed, and nobody ever told the
            // homeserver.
            AnyOutgoingRequest::SignatureUpload(req) => {
                self.post_signatures(homeserver_url, access_token, req).await?;
                let response = upload_signatures::v3::Response::new();
                self.machine.mark_request_as_sent(request.request_id(), &response).await.context("mark_request_as_sent(SignatureUpload)")?;
            }
            // A verification step sent as a room event rather than to-device.
            //
            // This is what verifying *another person* looks like: Element and
            // every other client carry a cross-user verification in the room
            // the two of you share, because there is no device to address it
            // to until you have agreed which devices you are talking about.
            AnyOutgoingRequest::RoomMessage(req) => {
                let event_type = req.content.event_type().to_string();
                let url = format!(
                    "{base}/_matrix/client/v3/rooms/{}/send/{event_type}/{}",
                    url::form_urlencoded::byte_serialize(req.room_id.as_str().as_bytes()).collect::<String>(),
                    url::form_urlencoded::byte_serialize(req.txn_id.as_str().as_bytes()).collect::<String>(),
                );
                let body = serde_json::to_value(&req.content).context("serialising a verification step")?;
                let resp = http::put_json(&url, access_token, body).await.context("sending a verification step")?;
                let response = ruma_client_api::message::send_message_event::v3::Response::new(
                    ruma_common::OwnedEventId::try_from(resp["event_id"].as_str().unwrap_or("$unknown"))
                        .unwrap_or_else(|_| ruma_common::OwnedEventId::try_from("$unknown").expect("static event id")),
                );
                self.machine.mark_request_as_sent(request.request_id(), &response).await.context("mark_request_as_sent(RoomMessage)")?;
            }
            // Unreachable today and kept anyway: AnyOutgoingRequest is the
            // crate's enum, not ours, and a version that adds a variant
            // should leave this sending the ones it knows rather than
            // failing to compile.
            #[allow(unreachable_patterns)]
            _ => {}
        }
        Ok(())
    }

    /// Hands the machine a verification step that arrived as a room event.
    ///
    /// In-room verification is how one person verifies another: the events
    /// travel through the room the two of them share rather than to-device,
    /// so nothing in the ordinary to-device path ever sees them. The room id
    /// is put back on the event first - a sync timeline event does not carry
    /// the room it came from, and the machine needs it to know which flow
    /// this belongs to.
    pub async fn receive_room_verification(&self, event: &Value, room_id: &str) -> Result<()> {
        let mut event = event.clone();
        if let Some(object) = event.as_object_mut() {
            object.insert("room_id".to_string(), Value::from(room_id));
        }
        let parsed: ruma_events::AnyMessageLikeEvent =
            serde_json::from_value(event).context("reading a verification event")?;
        self.machine.receive_verification_event(&parsed).await.context("receive_verification_event")?;
        Ok(())
    }

    /// Publishes signatures over somebody's keys.
    ///
    /// This is what a verification is *for*: having agreed that a device is
    /// what it claims to be, this account signs it with its own cross-signing
    /// key so every other client of yours, and everyone who trusts you, can
    /// see that agreement without repeating it.
    ///
    /// Failures come back inside a 200 - per-key, per-user - and are reported
    /// rather than swallowed: a signature the server rejected is a device
    /// that will keep showing as unverified, and silence there is the bug
    /// this whole path exists to fix.
    pub async fn post_signatures(
        &self,
        homeserver_url: &str,
        access_token: &str,
        req: &upload_signatures::v3::Request,
    ) -> Result<()> {
        if req.signed_keys.is_empty() {
            return Ok(());
        }
        let base = homeserver_url.trim_end_matches('/');
        let body = serde_json::to_value(&req.signed_keys).context("serialising signatures")?;
        let resp = http::post_json(&format!("{base}/_matrix/client/v3/keys/signatures/upload"), Some(access_token), body)
            .await
            .context("keys/signatures/upload")?;
        if let Some(failures) = resp["failures"].as_object().filter(|f| !f.is_empty()) {
            tracing::warn!("matrix: the homeserver refused some signatures: {failures:?}");
        }
        Ok(())
    }

    /// Whether this account holds each of the three cross-signing keys.
    ///
    /// The master key signs the other two; the self-signing key is what signs
    /// your own devices; the user-signing key is what signs other people. A
    /// client holding none of them can verify nothing beyond its own screen.
    pub async fn cross_signing_status(&self) -> matrix_sdk_crypto::olm::CrossSigningStatus {
        self.machine.cross_signing_status().await
    }

    /// Creates this account's cross-signing identity and publishes it.
    ///
    /// Only where there is none: `bootstrap_cross_signing(false)` uploads the
    /// existing identity again rather than replacing it, and replacing one is
    /// destructive in a way no client should do quietly - every device you
    /// have verified anywhere becomes unverified, for everyone.
    ///
    /// Password-gated because the homeserver gates it: publishing signing keys
    /// is user-interactive auth, the same as removing a device.
    pub async fn bootstrap_cross_signing(
        &self,
        homeserver_url: &str,
        access_token: &str,
        user_id: &str,
        password: &str,
    ) -> Result<()> {
        let base = homeserver_url.trim_end_matches('/');

        // The guard that matters, and the reason this is not simply a call to
        // the crate's own bootstrap: `bootstrap_cross_signing(false)` decides
        // whether to create keys by looking at what *this* client holds, and
        // an identity created by Element sits on the homeserver with its
        // private half on Element's machine. This client holds nothing, so
        // the crate would happily mint a second identity - and publishing
        // that replaces the first, un-verifying every device the account has,
        // everywhere, for everyone. The way back into an existing identity is
        // to verify this session against one that holds the keys.
        let own = UserId::parse(user_id).context("invalid own user id")?;
        let published = self.machine.get_identity(&own, None).await.context("get_identity")?;
        let held = self.machine.cross_signing_status().await;
        if published.is_some() && !held.has_master {
            anyhow::bail!(
                "this account already has a cross-signing identity - verify this session against                  one that has the keys rather than replacing it"
            );
        }

        let requests = self.machine.bootstrap_cross_signing(false).await.context("bootstrap_cross_signing")?;

        // In the order the crate documents, which is the order the server
        // needs: the device's own keys, then the signing keys, then the
        // signatures that tie them together.
        if let Some(upload) = &requests.upload_keys_req {
            self.send_one(homeserver_url, access_token, upload).await.context("uploading device keys")?;
        }

        let mut body = serde_json::Map::new();
        let keys = &requests.upload_signing_keys_req;
        if let Some(master) = &keys.master_key {
            body.insert("master_key".into(), serde_json::to_value(master)?);
        }
        if let Some(self_signing) = &keys.self_signing_key {
            body.insert("self_signing_key".into(), serde_json::to_value(self_signing)?);
        }
        if let Some(user_signing) = &keys.user_signing_key {
            body.insert("user_signing_key".into(), serde_json::to_value(user_signing)?);
        }
        http::post_with_password_uia(
            &format!("{base}/_matrix/client/v3/keys/device_signing/upload"),
            access_token,
            user_id,
            password,
            serde_json::Value::Object(body),
        )
        .await
        .context("publishing cross-signing keys")?;

        self.post_signatures(homeserver_url, access_token, &requests.upload_signatures_req)
            .await
            .context("signing this device with the new identity")?;
        Ok(())
    }

    /// Writes every room key this session holds into Element's own encrypted
    /// export format.
    ///
    /// The point of a file, next to the server-side backup already here, is
    /// that it does not depend on the homeserver being up or reachable - it
    /// is how history moves to a client that cannot see the backup, and how
    /// somebody keeps a copy of their own.
    ///
    /// The passphrase is the whole of the protection: the file is readable by
    /// anybody who has it and the words, and by nobody else.
    pub async fn export_room_keys(&self, passphrase: &str) -> Result<(String, usize)> {
        if passphrase.is_empty() {
            anyhow::bail!("an export with no passphrase is a plain copy of your keys - choose one");
        }
        let keys = self.machine.store().export_room_keys(|_| true).await.context("reading this session's room keys")?;
        let count = keys.len();
        // The same work factor Element writes, so a file from here costs an
        // attacker what a file from there does.
        let text = matrix_sdk_crypto::encrypt_room_key_export(&keys, passphrase, EXPORT_ROUNDS)
            .context("encrypting the export")?;
        Ok((text, count))
    }

    /// Reads one back in.
    ///
    /// Returns how many keys the file held and how many were new, because
    /// those are different numbers and the second is the one that answers
    /// "did that do anything".
    pub async fn import_room_keys(&self, text: &str, passphrase: &str) -> Result<(usize, usize)> {
        let keys = matrix_sdk_crypto::decrypt_room_key_export(std::io::Cursor::new(text), passphrase)
            .map_err(|e| anyhow::anyhow!("that file would not open - wrong passphrase, or not a key export ({e})"))?;
        let total = keys.len();
        let result = self
            .machine
            .store()
            .import_exported_room_keys(keys, |_, _| {})
            .await
            .context("importing the keys")?;
        Ok((result.imported_count, total))
    }

    /// Sends a `/keys/claim` request and feeds the response back in.
    /// Shared by the general outgoing-request dispatch above (KeysClaim
    /// arrives via `outgoing_requests()` in the ordinary flow) and
    /// `share_and_encrypt` below (a fresh claim requested directly by
    /// `get_missing_sessions()`, which - unlike upload/query - hands back
    /// its request immediately rather than queuing it for the next
    /// `outgoing_requests()` call, per the crate's own API shape).
    async fn send_keys_claim(&self, homeserver_url: &str, access_token: &str, request_id: &ruma_common::TransactionId, req: &claim_keys::v3::Request) -> Result<()> {
        let base = homeserver_url.trim_end_matches('/');
        let body = serde_json::json!({ "one_time_keys": req.one_time_keys });
        let resp = http::post_json(&format!("{base}/_matrix/client/v3/keys/claim"), Some(access_token), body).await.context("keys/claim")?;
        let one_time_keys = parse_claimed_otks(&resp["one_time_keys"]);
        let response = claim_keys::v3::Response::new(one_time_keys);
        self.machine.mark_request_as_sent(request_id, &response).await.context("mark_request_as_sent(KeysClaim)")?;
        Ok(())
    }

    /// Sends one `/sendToDevice` request and feeds the (empty) response
    /// back in. Shared the same way send_keys_claim is - `share_room_key`
    /// below hands back its `ToDeviceRequest`s directly rather than
    /// queuing them.
    async fn send_to_device_request(&self, homeserver_url: &str, access_token: &str, request_id: &ruma_common::TransactionId, req: &matrix_sdk_crypto::types::requests::ToDeviceRequest) -> Result<()> {
        let base = homeserver_url.trim_end_matches('/');
        let mut messages_json = serde_json::Map::new();
        for (user_id, devices) in &req.messages {
            let mut device_map = serde_json::Map::new();
            for (device_id_or_all, content) in devices {
                let key = match device_id_or_all {
                    ruma_common::to_device::DeviceIdOrAllDevices::DeviceId(id) => id.to_string(),
                    ruma_common::to_device::DeviceIdOrAllDevices::AllDevices => "*".to_string(),
                };
                let content_value: Value = serde_json::from_str(content.json().get()).unwrap_or(Value::Null);
                device_map.insert(key, content_value);
            }
            messages_json.insert(user_id.to_string(), Value::Object(device_map));
        }
        let url = format!(
            "{base}/_matrix/client/v3/sendToDevice/{}/{}",
            url::form_urlencoded::byte_serialize(req.event_type.to_string().as_bytes()).collect::<String>(),
            url::form_urlencoded::byte_serialize(req.txn_id.to_string().as_bytes()).collect::<String>(),
        );
        let body = serde_json::json!({ "messages": Value::Object(messages_json) });
        http::put_json(&url, access_token, body).await.context("sendToDevice")?;
        let response = send_event_to_device::v3::Response::new();
        self.machine.mark_request_as_sent(request_id, &response).await.context("mark_request_as_sent(ToDevice)")?;
        Ok(())
    }

    /// Ensures we have Olm sessions with, and have shared this room's
    /// current Megolm session with, every given member - establishing
    /// sessions/sharing keys as needed. Call this before encrypt_raw for
    /// the same room/member set. Split out from encryption itself so
    /// edits/reactions (encrypt_raw with a different event_type/content)
    /// can reuse the same key-sharing step as a plain message send.
    async fn ensure_keys_shared(&self, homeserver_url: &str, access_token: &str, room_id: &RoomId, member_ids: &[OwnedUserId]) -> Result<()> {
        let members: Vec<&UserId> = member_ids.iter().map(|u| u.as_ref()).collect();

        // Queues a key query for this room's members if any are newly
        // tracked. It used to be left for the sync loop to flush on its next
        // cycle, on the grounds that a stale device list for a brand-new
        // member was a rare edge case.
        //
        // It is neither rare nor an edge case. It is the first thing that
        // happens in every encrypted room: somebody is invited, they join,
        // and the next message is sent before the sync loop has asked who
        // their devices are - so the room key is shared to nobody on their
        // side and the message cannot be read. Measured between two real
        // accounts on two homeservers: the first message each way was
        // permanently unreadable, every message after it fine.
        //
        // Permanently, because the usual repair does not reach this. A client
        // that cannot decrypt asks for the key (see relock.rs), but a room
        // key is forwarded only to the sender's *own* other devices, never to
        // another user - so there is nobody to answer. Prevention is the only
        // cure there is.
        //
        // The reentrancy that made this awkward is not in the way: the query
        // is queued here, before the lock below is taken, so flushing it is a
        // sequential call and not a nested one. It is close to free when
        // there is nothing to flush - `outgoing_requests()` answers with an
        // empty list, which is every message after the first.
        //
        // Passed as a concrete `Vec<&UserId>` (cloned - cheap, just
        // pointer copies), not an `.iter().map(...)` adaptor - unlike
        // get_missing_sessions/share_room_key below (which take `impl
        // Iterator`), update_tracked_users takes `impl IntoIterator`, and
        // feeding it a `Map<Iter<...>, Closure>` adaptor type instead of
        // a concrete collection tripped a real rustc HRTB/Send-inference
        // limitation once this whole call chain was nested inside
        // tokio::spawn (confirmed by bisection - swapping only this one
        // call's argument shape was what fixed a "Send is not general
        // enough" build failure reported all the way up at rpc/mod.rs's
        // connection-handler spawn).
        self.machine.update_tracked_users(members.clone()).await.context("update_tracked_users")?;

        // Takes and releases the lock itself, which is why it is called
        // here and not after the guard below.
        self.process_outgoing_requests(homeserver_url, access_token).await;

        let _guard = self.outgoing_lock.lock().await;
        if let Some((request_id, claim_request)) = self.machine.get_missing_sessions(members.iter().copied()).await.context("get_missing_sessions")? {
            self.send_keys_claim(homeserver_url, access_token, &request_id, &claim_request).await.context("establishing missing Olm sessions")?;
        }

        let to_device_requests =
            self.machine.share_room_key(room_id, members.iter().copied(), encryption_settings()).await.context("share_room_key")?;
        for req in &to_device_requests {
            self.send_to_device_request(homeserver_url, access_token, &req.txn_id, req).await.context("sharing room key")?;
        }
        Ok(())
    }

    /// Sends one event straight to named devices, encrypted to each of them.
    ///
    /// Not a room event: this goes to devices rather than to a room, which is
    /// what a call's media keys need - they are for the people in the call
    /// right now, not for anybody who will ever read the room. Element's own
    /// key transport is exactly this, so matching it is what makes a call
    /// with moho and Element in it audible to both.
    ///
    /// Olm to each device individually. A device with no session yet gets one
    /// claimed first, which is the same dance sharing a room key does.
    pub async fn send_to_device_encrypted(
        &self,
        homeserver_url: &str,
        access_token: &str,
        event_type: &str,
        content: &Value,
        targets: &[(OwnedUserId, String)],
    ) -> Result<usize> {
        if targets.is_empty() {
            return Ok(0);
        }
        let users: Vec<OwnedUserId> = {
            let mut users: Vec<OwnedUserId> = targets.iter().map(|(user, _)| user.clone()).collect();
            users.sort();
            users.dedup();
            users
        };
        // A concrete `Vec<&UserId>`, not an iterator adaptor, for the reason
        // ensure_keys_shared spells out above: the adaptor's type defeats
        // rustc's Send inference once this whole chain is inside a spawn.
        let members: Vec<&UserId> = users.iter().map(|u| u.as_ref()).collect();
        self.machine.update_tracked_users(members.clone()).await.context("update_tracked_users")?;

        // Takes and releases the lock itself, which is why it is called
        // here and not after the guard below.
        self.process_outgoing_requests(homeserver_url, access_token).await;

        let _guard = self.outgoing_lock.lock().await;
        if let Some((request_id, claim_request)) =
            self.machine.get_missing_sessions(members.iter().copied()).await.context("get_missing_sessions")?
        {
            self.send_keys_claim(homeserver_url, access_token, &request_id, &claim_request).await?;
        }

        // The devices as the machine knows them. One we have never heard of
        // is skipped rather than failing the send: a call carries on for
        // everybody else while one person's new phone is still unknown.
        let mut devices = Vec::new();
        for (user, device_id) in targets {
            let id: OwnedDeviceId = device_id.as_str().into();
            match self.machine.get_device(user, &id, None).await {
                // Deref: a `Device` is its data plus who is asking, and what
                // the encryptor wants is the data.
                Ok(Some(device)) => devices.push((*device).clone()),
                Ok(None) => tracing::debug!("matrix crypto: no such device {user}/{device_id} for a call key"),
                Err(e) => tracing::debug!("matrix crypto: looking up {user}/{device_id}: {e}"),
            }
        }
        if devices.is_empty() {
            return Ok(0);
        }
        let sent = devices.len();
        let (requests, withheld) = self
            .machine
            .encrypt_content_for_devices(
                devices,
                event_type,
                content,
                // Every device in the call, verified or not. A call's key is
                // not a secret kept from unverified devices - the people in
                // the room are the people in the call, and refusing to send
                // to somebody's unverified phone would mean they sit in the
                // call hearing nothing.
                matrix_sdk_crypto::CollectStrategy::AllDevices,
            )
            .await
            .context("encrypting a call key for its devices")?;
        for (device, code) in &withheld {
            tracing::debug!("matrix crypto: call key withheld from {}: {code}", device.device_id());
        }
        for req in &requests {
            self.send_to_device_request(homeserver_url, access_token, &req.txn_id, req).await.context("sending a call key")?;
        }
        Ok(sent)
    }

    /// Encrypts an arbitrary event (any type - `m.room.message` for a
    /// plain send/edit, `m.reaction` for a reaction) for the room, once
    /// ensure_keys_shared has already run for the same room/members.
    /// Returns the ready-to-PUT `m.room.encrypted` content JSON.
    async fn encrypt_raw(&self, room_id: &RoomId, event_type: &str, content: Value) -> Result<Value> {
        let raw = Raw::new(&content).context("serializing content for encryption")?.cast_unchecked();
        let encrypted = self.machine.encrypt_room_event_raw(room_id, event_type, &raw).await.context("encrypt_room_event_raw")?;
        serde_json::to_value(&encrypted.content).context("serializing encrypted content")
    }

    /// Ensures keys are shared, then encrypts an arbitrary event
    /// (`event_type`/`content`) for the room. The general form behind
    /// share_and_encrypt/share_and_encrypt_edit/share_and_encrypt_reaction
    /// below - exposed directly too for callers (e.g. a reply, which
    /// needs a plain `m.room.message` but with its own `m.relates_to`)
    /// that don't fit any of those three shapes exactly.
    pub async fn share_and_encrypt_content(&self, homeserver_url: &str, access_token: &str, room_id: &RoomId, member_ids: Vec<OwnedUserId>, event_type: &str, content: Value) -> Result<Value> {
        self.ensure_keys_shared(homeserver_url, access_token, room_id, &member_ids).await?;
        self.encrypt_raw(room_id, event_type, content).await
    }

    /// Ensures keys are shared, then encrypts `body` as a plain
    /// `m.room.message` for the room. Returns the ready-to-PUT
    /// `m.room.encrypted` content JSON. See `CollectStrategy::AllDevices`
    /// in `encryption_settings()` above for why every device (not just
    /// cross-signed ones) gets the key.
    /// Used by the live probes and the backup tests; the send path calls
    /// `share_and_encrypt_content` directly.
    #[cfg(test)]
    pub async fn share_and_encrypt(&self, homeserver_url: &str, access_token: &str, room_id: &RoomId, member_ids: Vec<OwnedUserId>, body: &str) -> Result<Value> {
        self.share_and_encrypt_content(homeserver_url, access_token, room_id, member_ids, "m.room.message", serde_json::json!({ "msgtype": "m.text", "body": body })).await
    }

    /// Like share_and_encrypt, but for an edit: `body` becomes the new
    /// `m.room.message` content under `m.new_content`, with a plain-text
    /// fallback body (`* body`) for clients that don't understand edits,
    /// matching the wire shape every other Matrix client sends.
    /// Takes the content ready-made, like share_and_encrypt_content does.
    /// An edit's shape is the same encrypted or not, and building it twice
    /// meant a formatted body reaching one kind of room and not the other.
    pub async fn share_and_encrypt_edit(&self, homeserver_url: &str, access_token: &str, room_id: &RoomId, member_ids: Vec<OwnedUserId>, content: Value) -> Result<Value> {
        self.ensure_keys_shared(homeserver_url, access_token, room_id, &member_ids).await?;
        self.encrypt_raw(room_id, "m.room.message", content).await
    }

    /// Like share_and_encrypt, but for a reaction (`m.reaction`) - no
    /// plain-text fallback body needed, reactions have no unencrypted
    /// rendering to fall back to.
    pub async fn share_and_encrypt_reaction(&self, homeserver_url: &str, access_token: &str, room_id: &RoomId, member_ids: Vec<OwnedUserId>, target_event_id: &str, emoji: &str) -> Result<Value> {
        self.ensure_keys_shared(homeserver_url, access_token, room_id, &member_ids).await?;
        let content = serde_json::json!({ "m.relates_to": { "rel_type": "m.annotation", "event_id": target_event_id, "key": emoji } });
        self.encrypt_raw(room_id, "m.reaction", content).await
    }
}

fn parse_claimed_otks(value: &Value) -> BTreeMap<OwnedUserId, BTreeMap<OwnedDeviceId, BTreeMap<OwnedOneTimeKeyId, Raw<ruma_common::encryption::OneTimeKey>>>> {
    let mut one_time_keys = BTreeMap::new();
    if let Some(users) = value.as_object() {
        for (user_id, devices) in users {
            let Ok(user_id) = OwnedUserId::try_from(user_id.as_str()) else { continue };
            let mut device_map = BTreeMap::new();
            if let Some(devices) = devices.as_object() {
                for (device_id, keys) in devices {
                    let device_id: OwnedDeviceId = device_id.as_str().into();
                    let mut key_map = BTreeMap::new();
                    if let Some(keys) = keys.as_object() {
                        for (key_id, key_value) in keys {
                            let Ok(key_id) = OwnedOneTimeKeyId::try_from(key_id.as_str()) else { continue };
                            if let Ok(raw) = Raw::from_json_string(key_value.to_string()) {
                                key_map.insert(key_id, raw);
                            }
                        }
                    }
                    device_map.insert(device_id, key_map);
                }
            }
            one_time_keys.insert(user_id, device_map);
        }
    }
    one_time_keys
}

fn raw_map<T>(value: &Value) -> BTreeMap<OwnedUserId, Raw<T>> {
    let mut out = BTreeMap::new();
    if let Some(obj) = value.as_object() {
        for (user_id, v) in obj {
            let Ok(user_id) = OwnedUserId::try_from(user_id.as_str()) else { continue };
            if let Ok(raw) = Raw::from_json_string(v.to_string()) {
                out.insert(user_id, raw);
            }
        }
    }
    out
}

fn raw_nested_map<T>(value: &Value) -> BTreeMap<OwnedUserId, BTreeMap<OwnedDeviceId, Raw<T>>> {
    let mut out = BTreeMap::new();
    if let Some(users) = value.as_object() {
        for (user_id, devices) in users {
            let Ok(user_id) = OwnedUserId::try_from(user_id.as_str()) else { continue };
            let mut device_map = BTreeMap::new();
            if let Some(devices) = devices.as_object() {
                for (device_id, v) in devices {
                    let device_id: OwnedDeviceId = device_id.as_str().into();
                    if let Ok(raw) = Raw::from_json_string(v.to_string()) {
                        device_map.insert(device_id, raw);
                    }
                }
            }
            out.insert(user_id, device_map);
        }
    }
    out
}

/// Feeds this sync response's to-device events + device-list/one-time-key
/// changes into the machine, per the crate's documented ordering
/// requirement: this MUST happen before the sync's `next_batch` token is
/// persisted, or a room key delivered in this batch can be lost on a
/// crash between the two (see mod.rs's run_sync).
pub async fn receive_sync_changes(session: &CryptoSession, sync_response: &Value) -> Vec<Value> {
    let to_device_events = sync_response["to_device"]["events"].as_array().cloned().unwrap_or_default();
    let to_device_events: Vec<Raw<ruma_events::AnyToDeviceEvent>> =
        to_device_events.into_iter().filter_map(|e| Raw::from_json_string(e.to_string()).ok()).collect();

    let device_lists = parse_device_lists(&sync_response["device_lists"]);
    let one_time_keys_counts = parse_otk_counts(&sync_response["device_one_time_keys_count"]);
    let unused_fallback_keys = sync_response["device_unused_fallback_key_types"].as_array().map(|arr| {
        arr.iter().filter_map(|v| v.as_str()).map(OneTimeKeyAlgorithm::from).collect::<Vec<_>>()
    });

    let changes = EncryptionSyncChanges {
        to_device_events,
        changed_devices: &device_lists,
        one_time_keys_counts: &one_time_keys_counts,
        unused_fallback_keys: unused_fallback_keys.as_deref(),
        next_batch_token: sync_response["next_batch"].as_str().map(String::from),
    };
    match session.machine.receive_sync_changes(changes, &decryption_settings()).await {
        // The decrypted to-device events, which used to be thrown away.
        // Almost all of them are the machine's own business - room keys,
        // verification - but a call's media keys arrive this way too, and
        // they are the client's.
        Ok((events, _room_keys)) => events
            .into_iter()
            .filter_map(|event| event.to_raw().deserialize_as::<Value>().ok())
            .collect(),
        Err(e) => {
            tracing::warn!("matrix crypto: receive_sync_changes failed: {e}");
            Vec::new()
        }
    }
}

fn parse_device_lists(value: &Value) -> DeviceLists {
    // DeviceLists (unlike the request/response wrapper types elsewhere in
    // this file) has real #[derive(Deserialize)] - it's a plain nested
    // body type, not one of the macro-generated HTTP-transport-tied
    // Request/Response structs (see this module's doc comment).
    serde_json::from_value(value.clone()).unwrap_or_default()
}

fn parse_otk_counts(value: &Value) -> BTreeMap<OneTimeKeyAlgorithm, UInt> {
    let mut out = BTreeMap::new();
    if let Some(obj) = value.as_object() {
        for (k, v) in obj {
            if let Some(n) = v.as_u64() {
                out.insert(OneTimeKeyAlgorithm::from(k.as_str()), UInt::try_from(n).unwrap_or_default());
            }
        }
    }
    out
}

/// Decrypts one `m.room.encrypted` timeline event. `event` is the raw
/// event JSON exactly as it appeared in the `/sync` timeline (including
/// `type`/`event_id`/`sender`/`origin_server_ts`/`content` - the machine
/// needs the whole envelope, not just `content`). Returns the decrypted
/// event's own JSON on success.
/// The same, plus whether the device that sent it has been verified.
///
/// The machine works this out as part of decrypting and it was being thrown
/// away: a message can only be attributed to a device the moment it is
/// decrypted, and asking again later is asking a different question.
pub async fn decrypt_room_event_with_trust(
    session: &CryptoSession,
    event: &Value,
    room_id: &RoomId,
) -> Result<(Value, bool)> {
    let raw: Raw<matrix_sdk_crypto::types::events::room::encrypted::EncryptedEvent> =
        Raw::from_json_string(event.to_string()).context("re-serializing event for decryption")?;
    let decrypted = session.machine.decrypt_room_event(&raw, room_id, &decryption_settings()).await.context("decrypt_room_event")?;
    let verified = matches!(
        decrypted.encryption_info.verification_state,
        matrix_sdk_common::deserialized_responses::VerificationState::Verified
    );
    let value: Value = serde_json::from_str(decrypted.event.json().get()).context("parsing decrypted event JSON")?;
    Ok((value, verified))
}

pub async fn decrypt_room_event(session: &CryptoSession, event: &Value, room_id: &RoomId) -> Result<Value> {
    // matrix-sdk-crypto uses its own lightweight `Event<C>` wrapper here
    // (types::events::room::encrypted::EncryptedEvent), not a ruma_events
    // type - Raw<T>'s phantom marker doesn't validate/parse eagerly, so
    // this is just a type-level relabeling of the same raw JSON bytes.
    let raw: Raw<matrix_sdk_crypto::types::events::room::encrypted::EncryptedEvent> =
        Raw::from_json_string(event.to_string()).context("re-serializing event for decryption")?;
    let decrypted = session.machine.decrypt_room_event(&raw, room_id, &decryption_settings()).await.context("decrypt_room_event")?;
    let value: Value = serde_json::from_str(decrypted.event.json().get()).context("parsing decrypted event JSON")?;
    Ok(value)
}

#[cfg(test)]
mod forget_tests {
    use super::{forget, sanitize_account_id};

    /// The name on disk, checked against the names actually there.
    ///
    /// `forget` deletes a directory computed from the account id, so the
    /// computation has to agree with the one that created it - and the two
    /// live in the same function, which is exactly the kind of agreement that
    /// looks proven and is not. These are the two directories in this
    /// installation's own store, read off the filesystem.
    #[test]
    fn the_directory_is_the_one_that_is_really_there() {
        assert_eq!(
            sanitize_account_id("matrix:@salastil:matrix.salastil.com"),
            "matrix__salastil_matrix.salastil.com"
        );
        assert_eq!(sanitize_account_id("matrix:@salastil:poa.st"), "matrix__salastil_poa.st");
    }

    /// The store is what makes this installation *that device*. The report
    /// that prompted this: an account removed and added again picked up its
    /// old device keys and Olm sessions, and rooms would not decrypt.
    use super::is_wrong_device;

    /// The message the SDK actually produced when an account was signed in
    /// again and the homeserver gave it a new device. Left unhandled it
    /// stopped the account syncing entirely, for ever, once a minute.
    #[test]
    fn a_store_from_a_replaced_device_is_recognised() {
        let real = "initializing OlmMachine: the account in the store doesn't match the account \
                    in the constructor: expected @mohotest1:matrix.org:IDKATNUEPP, got \
                    @mohotest1:matrix.org:viS2g66kqb";
        assert!(is_wrong_device(&real));
    }

    /// And nothing else is, because the answer to this one is to delete
    /// somebody's keys - which must not happen for a disk error or a locked
    /// database.
    #[test]
    fn an_ordinary_store_failure_keeps_the_keys() {
        for other in [
            "opening matrix crypto store: database is locked",
            "initializing OlmMachine: no space left on device",
            "permission denied",
        ] {
            assert!(!is_wrong_device(&other), "{other} must not throw the store away");
        }
    }

    #[test]
    fn removing_an_account_takes_its_crypto_store() {
        let data_dir = std::env::temp_dir().join(format!("nobilis-forget-{}", std::process::id()));
        let account = "matrix:@salastil:matrix.salastil.com";
        let neighbour = "matrix:@salastil:poa.st";

        for id in [account, neighbour] {
            let dir = data_dir.join("matrix-crypto").join(sanitize_account_id(id));
            std::fs::create_dir_all(&dir).unwrap();
            // What an actual store looks like from outside: a database and
            // the files SQLite keeps beside it.
            for file in ["matrix-sdk-crypto.sqlite3", "matrix-sdk-crypto.sqlite3-wal"] {
                std::fs::write(dir.join(file), b"not really a database").unwrap();
            }
        }

        forget(&data_dir, account);

        assert!(
            !data_dir.join("matrix-crypto").join(sanitize_account_id(account)).exists(),
            "the store outlived the account"
        );
        assert!(
            data_dir.join("matrix-crypto").join(sanitize_account_id(neighbour)).exists(),
            "the other account on the same machine lost its keys"
        );
        // Twice is not an error: removal has to be something that can be
        // repeated after a half-finished one.
        forget(&data_dir, account);
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
