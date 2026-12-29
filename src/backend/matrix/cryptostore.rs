//! Where an account's crypto store is, and how a sealed one takes an unsealed one's place (#372, D7).
//!
//! Until #372 an account had one folder, `matrix-crypto/<account>`, and the store in it was opened without a key. Those
//! stay in use as they are: an update changes nothing, and neither does a renewed token, which keeps its device.
//!
//! A store belongs to one device. So every store made now is sealed and has a folder of its own named for the device,
//! `matrix-crypto/<account>+<device>`, and which store is the account's follows from which device the account is signed
//! in as. Signing in again makes a new device, and with it a new store:
//!
//! - it is built beside the old one, under another name, given the old one's room keys so that old messages can still
//!   be read, opened once more from the disk to see that it is whole, and only then given its name;
//! - a stop anywhere before that leaves the old store as it was, and the next start builds it again;
//! - the old store is wiped once nothing has it open. The new one has a list of what is still to go.
//!
//! In place of the old folder's database a file that is not one is left. A moho from before this then fails to open it
//! and says so, instead of starting an empty store for a device that already has keys at the homeserver.

use crate::atrest;
use crate::vault::label::MATRIX_STORE;
use crate::vault::Vault;
use anyhow::{bail, Context, Result};
use matrix_sdk_crypto::store::CryptoStore;
use matrix_sdk_sqlite::SqliteCryptoStore;
use ruma_common::DeviceId;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub(super) const DATABASE: &str = "matrix-sdk-crypto.sqlite3";

/// In a store's folder: the folders it took the place of, a name to a line.
const REPLACES: &str = "replaces";

const LEFT_FOR_AN_OLDER_MOHO: &[u8] = b"This account's encryption keys are kept protected by a newer moho, in the folder beside this one. Update moho to use them.\n";

/// An account's stores.
#[derive(Clone, Debug)]
pub(super) struct Stores {
    root: PathBuf,
    account: String,
}

/// The store a device has.
#[derive(Debug, PartialEq)]
pub(super) enum Found {
    Sealed(PathBuf),
    /// One an older moho made. Whose device it is, only opening it tells.
    Unsealed(PathBuf),
    Nothing,
}

impl Stores {
    pub fn of(data_dir: &Path, account_id: &str) -> Self {
        Self { root: data_dir.join("matrix-crypto"), account: super::crypto::sanitize_account_id(account_id) }
    }

    pub fn unsealed(&self) -> PathBuf {
        self.root.join(&self.account)
    }

    fn sealed(&self, device: &DeviceId) -> PathBuf {
        let device: String = Sha256::digest(device.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect();
        self.root.join(format!("{}+{device}", self.account))
    }

    /// The folders of the sealed stores there are, whole or not. No account's name has a `+` in it.
    fn folders(&self) -> Vec<PathBuf> {
        let prefix = format!("{}+", self.account);
        let entries = std::fs::read_dir(&self.root).into_iter().flatten().flatten();
        entries.filter(|e| e.file_name().to_string_lossy().starts_with(&prefix)).map(|e| e.path()).collect()
    }

    fn ledger_name(&self, device: Option<&DeviceId>) -> String {
        let root = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let account = root.join(&self.account).to_string_lossy().into_owned();
        device.map(|d| format!("{account}+{d}")).unwrap_or(account)
    }

    /// Whether the account has had a sealed store, or this device of it.
    fn was_sealed(&self, device: Option<&DeviceId>) -> bool {
        atrest::ledger().was_sealed(MATRIX_STORE, &self.ledger_name(device))
    }

    /// Said when a sealed store is put to use, not when it is made: a sign-in can still come to nothing after that, and
    /// the account is then on the store it had.
    pub fn note_sealed(&self, device: &DeviceId) {
        atrest::ledger().sealed(MATRIX_STORE, &self.ledger_name(None));
        atrest::ledger().sealed(MATRIX_STORE, &self.ledger_name(Some(device)));
    }

    /// What there is for this device. Refuses what is not sealed and should be.
    pub async fn find(&self, device: &DeviceId) -> Result<Found> {
        let sealed = self.sealed(device);
        if sealed.join(DATABASE).exists() {
            if !has_cipher(&sealed.join(DATABASE)) {
                return Err(self.refused().into());
            }
            return Ok(Found::Sealed(sealed));
        }
        let had_one = self.was_sealed(Some(device));
        let unsealed = self.unsealed();
        if has_store(&unsealed) {
            if !self.was_sealed(None) {
                return Ok(Found::Unsealed(unsealed));
            }
            // The account has had a sealed store, so this one was put here since. It is not used, and if it is this
            // device's there is no starting over beside it either. Another device's is left where it is.
            let other = matches!(device_of(&unsealed).await, Ok(Some(of)) if of != device);
            if had_one || !other {
                return Err(self.refused().into());
            }
        }
        if had_one {
            // Never an empty store for a device that has keys at the homeserver.
            return Err(atrest::gone("this Matrix account's encryption keys", "Sign in to the account again to carry on.").into());
        }
        Ok(Found::Nothing)
    }

    fn refused(&self) -> atrest::Refused {
        atrest::refused("this Matrix account's encryption keys", "It was left where it is. Sign in to the account again to carry on.")
    }

    /// The stores whose room keys a new one takes over, which it then replaces.
    fn sources(&self, building: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = self.folders().into_iter().filter(|f| f != building && f.extension().is_none_or(|e| e != "part") && has_store(f)).collect();
        // Not one that turned up where a sealed store had taken over.
        if has_store(&self.unsealed()) && !self.was_sealed(None) {
            found.push(self.unsealed());
        }
        found
    }

    /// Deletes everything the account has.
    pub fn forget(&self) {
        for dir in self.folders().into_iter().chain([self.unsealed()]).filter(|d| d.exists()) {
            match atrest::wipe_folder(&dir) {
                Ok(()) => tracing::info!("matrix crypto: removed a store of the account"),
                Err(e) => tracing::warn!("matrix crypto: could not remove a store of the account: {e}"),
            }
        }
    }

    /// Makes the sealed store of a new device. `fill` starts the device in it; what the account's other stores know of
    /// rooms is brought over after that.
    ///
    /// `None` when there is no vault and a store may be made without (never on Windows): then nothing was made.
    pub async fn build<F, Fut>(&self, device: &DeviceId, fill: F) -> Result<Option<PathBuf>>
    where
        F: FnOnce(SqliteCryptoStore) -> Fut,
        Fut: std::future::Future<Output = Result<String>>,
    {
        let Some(vault) = atrest::vault_for_new_store()? else { return Ok(None) };
        let done = self.sealed(device);
        let part = done.with_file_name(format!("{}.part", done.file_name().unwrap_or_default().to_string_lossy()));
        // What a build that was stopped left.
        for stale in [&part, &done] {
            atrest::wipe_folder(stale).with_context(|| format!("clearing {}", stale.display()))?;
        }
        std::fs::create_dir_all(&part).context("creating matrix crypto store directory")?;

        let key = key(&vault);
        let store = SqliteCryptoStore::open_with_key(&part, Some(&*key)).await.context("making the crypto store")?;
        let identity = fill(store.clone()).await?;
        let sources = self.sources(&done);
        let mut replaced = Vec::new();
        for source in &sources {
            match carry(&vault, source, &store).await {
                Ok(brought) => {
                    tracing::info!("matrix crypto: {brought} room key(s) brought over from the earlier store");
                    replaced.push(source.clone());
                }
                // It stays, then: it may be all there is of those messages.
                Err(e) => {
                    tracing::error!("matrix crypto: the earlier store could not be read: {e:#}");
                    atrest::tell("moho could not bring over the keys of older messages of a Matrix account, so some of them may not open. The old key store was kept. Your recovery key can bring the messages back.");
                }
            }
        }
        store.close().await.context("closing the new crypto store")?;
        drop(store);

        // From the disk, as the next start will.
        let again = SqliteCryptoStore::open_with_key(&part, Some(&*key)).await.context("opening the new crypto store again")?;
        let account = again.load_account().await?.context("the new crypto store has no device in it")?;
        if account.identity_keys().ed25519.to_base64() != identity {
            bail!("the new crypto store does not hold what was put in it");
        }
        again.close().await.context("closing the new crypto store")?;
        drop(again);
        if !has_cipher(&part.join(DATABASE)) {
            bail!("the new crypto store is not sealed");
        }

        let names: Vec<String> = replaced.iter().filter_map(|p| Some(format!("{}\n", p.file_name()?.to_str()?))).collect();
        if !names.is_empty() {
            std::fs::write(part.join(REPLACES), names.concat()).context("noting what the new crypto store replaces")?;
        }
        sync(&part);
        rename(&part, &done).await.context("putting the new crypto store in place")?;
        sync(&self.root);
        if !self.unsealed().join(DATABASE).exists() {
            self.leave_word();
        }
        Ok(Some(done))
    }

    /// What the store in `dir` still has to wipe.
    fn replaced_by(&self, dir: &Path) -> Vec<PathBuf> {
        let ours: HashSet<PathBuf> = self.folders().into_iter().chain([self.unsealed()]).collect();
        let named = std::fs::read_to_string(dir.join(REPLACES)).unwrap_or_default();
        named.lines().map(|name| self.root.join(name)).filter(|p| ours.contains(p) && p != dir).collect()
    }

    /// Room keys that came to an earlier device after this store was built and before it was put to use.
    pub async fn catch_up(&self, dir: &Path, vault: &Vault, store: &SqliteCryptoStore) {
        for source in self.replaced_by(dir).iter().filter(|s| has_store(s)) {
            if let Err(e) = carry(vault, source, store).await {
                tracing::warn!("matrix crypto: looking for later room keys in the earlier store: {e:#}");
            }
        }
    }

    /// Wipes what the store in `dir` took the place of. Answers whether that is done: one that is still open waits.
    pub fn retire(&self, dir: &Path) -> bool {
        if !dir.join(REPLACES).exists() {
            return true;
        }
        for old in self.replaced_by(dir) {
            if atrest::is_open(&old) {
                return false;
            }
            if let Err(e) = atrest::wipe_folder(&old) {
                tracing::info!("matrix crypto: an earlier store is still there, trying again later: {e}");
                return false;
            }
        }
        self.leave_word();
        tracing::info!("matrix crypto: the store from before the account was signed in again is wiped");
        std::fs::remove_file(dir.join(REPLACES)).is_ok()
    }

    /// The file under the old name.
    fn leave_word(&self) {
        let left = std::fs::create_dir_all(self.unsealed()).and_then(|()| std::fs::write(self.unsealed().join(DATABASE), LEFT_FOR_AN_OLDER_MOHO));
        if let Err(e) = left {
            tracing::debug!("matrix crypto: nothing was left for an older moho to find: {e}");
        }
    }
}

/// What a sealed store is opened with.
pub(super) fn key(vault: &Vault) -> Zeroizing<[u8; 32]> {
    vault.subkey("matrix crypto store")
}

/// Whether a folder holds a store, and not the word left for an older moho.
fn has_store(dir: &Path) -> bool {
    use std::io::Read;
    let mut start = Vec::new();
    let Ok(file) = std::fs::File::open(dir.join(DATABASE)) else { return false };
    // An empty file is an empty database, as SQLite has it.
    file.take(16).read_to_end(&mut start).is_ok() && (start.is_empty() || start == b"SQLite format 3\0")
}

/// Whether a store is sealed. The library would make an unsealed one half sealed by opening it with a key.
fn has_cipher(database: &Path) -> bool {
    let look = || -> rusqlite::Result<bool> {
        let db = rusqlite::Connection::open(database)?;
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        db.query_row("SELECT EXISTS (SELECT 1 FROM kv WHERE key = 'cipher')", [], |row| row.get(0))
    };
    look().unwrap_or(false)
}

/// Which device an unsealed store belongs to.
async fn device_of(dir: &Path) -> Result<Option<ruma_common::OwnedDeviceId>> {
    let store = SqliteCryptoStore::open(dir, None).await?;
    let device = store.load_account().await?.map(|account| account.device_id().to_owned());
    let _ = store.close().await;
    Ok(device)
}

/// Copies the room keys one store has and the other has not. Answers how many.
async fn carry(vault: &Vault, from: &Path, to: &SqliteCryptoStore) -> Result<usize> {
    let key = has_cipher(&from.join(DATABASE)).then(|| key(vault));
    let old = SqliteCryptoStore::open_with_key(from, key.as_ref().map(|k| k.as_slice())).await.context("opening it")?;
    let name = |s: &matrix_sdk_crypto::olm::InboundGroupSession| (s.room_id().to_owned(), s.session_id().to_owned());
    let known: HashSet<_> = to.get_inbound_group_sessions().await?.iter().map(name).collect();
    let theirs = old.get_inbound_group_sessions().await.context("reading its room keys")?;
    let missing: Vec<_> = theirs.into_iter().filter(|s| !known.contains(&name(s))).collect();
    // The new device has no backup yet; whichever it gets, it is to be asked again whether it has these.
    missing.iter().for_each(|s| s.reset_backup_state());
    let (count, names) = (missing.len(), missing.iter().map(name).collect::<Vec<_>>());
    if count > 0 {
        to.save_inbound_group_sessions(missing, None).await.context("writing its room keys")?;
        let now: HashSet<_> = to.get_inbound_group_sessions().await?.iter().map(name).collect();
        if !names.iter().all(|n| now.contains(n)) {
            bail!("not every room key was written");
        }
    }
    let _ = old.close().await;
    Ok(count)
}

fn sync(dir: &Path) {
    #[cfg(unix)]
    for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).chain([dir.to_path_buf()]) {
        if let Ok(file) = std::fs::File::open(path) {
            let _ = file.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Windows will not rename a folder while a file in it is open, and the library's connections, or a virus scanner, may
/// take a moment to let go.
async fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(_) if tries < 50 && cfg!(windows) => tries += 1,
            done => return done,
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::crypto::{decrypt_room_event, forget, CryptoSession};
    use super::*;
    use ruma_common::{RoomId, UserId};
    use serde_json::Value;

    const ACCOUNT: &str = "matrix:@alice:example.org";

    /// A data directory with a store matrix-sdk-sqlite 0.19.1 made, unsealed, of the device MOHO.
    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            home.put_old_store(&home.stores().unsealed());
            home
        }

        fn stores(&self) -> Stores {
            Stores::of(self.0.path(), ACCOUNT)
        }

        fn put_old_store(&self, dir: &Path) {
            std::fs::create_dir_all(dir).unwrap();
            for file in std::fs::read_dir(dir).unwrap() {
                std::fs::remove_file(file.unwrap().path()).unwrap();
            }
            let gz = &include_bytes!("testdata/store-0.19.1.sqlite3.gz")[..];
            std::io::copy(&mut flate2::read::GzDecoder::new(gz), &mut std::fs::File::create(dir.join(DATABASE)).unwrap()).unwrap();
        }

        async fn open(&self, device: &str) -> Result<CryptoSession> {
            CryptoSession::open(self.0.path(), ACCOUNT, <&UserId>::try_from("@alice:example.org").unwrap(), device.into()).await
        }

        async fn sign_in_by_qr(&self, device: &str) -> String {
            let account = matrix_sdk_crypto::vodozemac::olm::Account::new();
            let key = account.identity_keys().ed25519.to_base64();
            CryptoSession::create_with_account(self.0.path(), ACCOUNT, <&UserId>::try_from("@alice:example.org").unwrap(), device.into(), account, None).await.unwrap();
            key
        }

        fn in_use(&self, device: &str) -> PathBuf {
            self.stores().sealed(device.into())
        }

        fn old_is_whole(&self) -> bool {
            has_store(&self.stores().unsealed())
        }

        /// Whether any file of the account's stores has these bytes in it.
        fn on_disk(&self, what: &str) -> bool {
            let folders = std::fs::read_dir(self.0.path().join("matrix-crypto")).unwrap();
            let files = folders.flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap());
            files.into_iter().any(|f| std::fs::read(f.unwrap().path()).unwrap_or_default().windows(what.len()).any(|w| w == what.as_bytes()))
        }
    }

    fn was() -> Value {
        serde_json::from_str(include_str!("testdata/store-0.19.1.json")).unwrap()
    }

    fn key_of(session: &CryptoSession) -> String {
        session.machine.identity_keys().ed25519.to_base64()
    }

    /// Reads the message the old store had the room key of.
    async fn reads_the_old_message(session: &CryptoSession) -> bool {
        let event = &was()["event"];
        decrypt_room_event(session, event, <&RoomId>::try_from("!room:example.org").unwrap()).await.is_ok_and(|e| e["content"]["body"] == "before the upgrade")
    }

    /// A room key that comes to a session while it runs.
    async fn a_new_room_key(session: &CryptoSession) {
        let room = <&RoomId>::try_from("!later:example.org").unwrap();
        session.machine.share_room_key(room, std::iter::empty(), matrix_sdk_crypto::EncryptionSettings::default()).await.unwrap();
    }

    async fn room_keys(session: &CryptoSession) -> usize {
        session.machine.store().export_room_keys(|_| true).await.unwrap().len()
    }

    /// An update, and every renewed token after it, is the same device: the store stays what and where it was.
    #[tokio::test]
    async fn an_update_or_a_renewed_token_leaves_the_store_alone() {
        let home = Home::new();
        for _ in 0..3 {
            let session = home.open("MOHO").await.unwrap();
            assert_eq!(key_of(&session), was()["ed"]);
            assert!(reads_the_old_message(&session).await);
        }
        assert!(home.stores().folders().is_empty() && home.old_is_whole());
        assert!(!has_cipher(&home.stores().unsealed().join(DATABASE)));
    }

    #[tokio::test]
    async fn signing_in_again_makes_a_sealed_store_that_reads_the_old_messages() {
        let home = Home::new();
        let old = home.open("MOHO").await.unwrap();
        assert!(home.on_disk("BOBPC"));

        // The connection before it is still closing down.
        let new = home.open("AGAIN").await.unwrap();
        assert_ne!(key_of(&new), was()["ed"]);
        assert!(reads_the_old_message(&new).await);
        assert_eq!(room_keys(&new).await, 2);
        assert!(home.old_is_whole());
        let key = key_of(&new);
        drop((old, new));

        // Stopped there. The next start finishes it, and the ones after that find nothing to do.
        for _ in 0..2 {
            let again = home.open("AGAIN").await.unwrap();
            assert_eq!(key_of(&again), key);
            assert!(reads_the_old_message(&again).await);
            assert!(!home.old_is_whole() && !home.in_use("AGAIN").join(REPLACES).exists());
        }
        for private in ["BOBPC", "@bob:example.org", "!room:example.org", "ed25519"] {
            assert!(!home.on_disk(private), "{private}");
        }

        // What an older moho makes of it: an error, and not a new store for a device that has keys already.
        assert!(SqliteCryptoStore::open(home.stores().unsealed(), None).await.is_err());

        // And again, from a sealed store.
        drop(home.open("THIRD").await.unwrap());
        let third = home.open("THIRD").await.unwrap();
        assert!(reads_the_old_message(&third).await);
        assert_eq!(home.stores().folders(), [home.in_use("THIRD")]);
    }

    /// Stopped while the store was built, and once it was built but before the account was saved as the new device.
    #[tokio::test]
    async fn a_sign_in_that_stops_part_way_leaves_the_store_in_use() {
        let home = Home::new();
        let part = home.in_use("AGAIN").with_extension("org+x.part");
        for half in [part, home.0.path().join("matrix-crypto").join(format!("{}.part", home.in_use("AGAIN").file_name().unwrap().to_str().unwrap()))] {
            std::fs::create_dir_all(&half).unwrap();
            std::fs::write(half.join(DATABASE), b"SQLite format 3\0 and no more").unwrap();
        }
        assert_eq!(key_of(&home.open("MOHO").await.unwrap()), was()["ed"]);

        let qr = home.sign_in_by_qr("AGAIN").await;
        let old = home.open("MOHO").await.unwrap();
        assert_eq!(key_of(&old), was()["ed"], "the account was never saved as the other device");
        a_new_room_key(&old).await;
        drop(old);
        // Tried once more, and this time it is saved. The key that came in between is there too.
        let new = home.open("AGAIN").await.unwrap();
        assert_eq!(key_of(&new), qr);
        assert!(reads_the_old_message(&new).await);
        assert_eq!(room_keys(&new).await, 3);
        assert!(!home.old_is_whole());
    }

    #[tokio::test]
    async fn an_unsealed_store_in_place_of_a_sealed_one_is_refused_and_so_is_a_missing_one() {
        let home = Home::new();
        drop(home.open("AGAIN").await.unwrap());
        drop(home.open("AGAIN").await.unwrap());
        let sealed = home.in_use("AGAIN");
        let kept = home.0.path().join("kept");
        let refused = |r: Result<CryptoSession>| r.err().unwrap().downcast_ref::<atrest::Refused>().unwrap().to_string();

        // In its place.
        std::fs::rename(&sealed, &kept).unwrap();
        home.put_old_store(&sealed);
        let planted = std::fs::read(sealed.join(DATABASE)).unwrap();
        for device in ["AGAIN", "AGAIN"] {
            let said = refused(home.open(device).await);
            assert!(said.contains("Sign in to the account again") && !said.contains('\u{2014}'), "{said}");
        }
        assert_eq!(std::fs::read(sealed.join(DATABASE)).unwrap(), planted, "it is left as it was");
        // Gone.
        std::fs::remove_dir_all(&sealed).unwrap();
        refused(home.open("AGAIN").await);
        assert!(!sealed.exists(), "nothing was started in its place");
        // Under the name it had before stores were sealed, for its own device and for the one signed in.
        home.put_old_store(&home.stores().unsealed());
        refused(home.open("AGAIN").await);
        refused(home.open("MOHO").await);

        // Put back, it is all there. The other one is not used and not touched.
        std::fs::rename(&kept, &sealed).unwrap();
        assert!(reads_the_old_message(&home.open("AGAIN").await.unwrap()).await);
        assert!(home.old_is_whole());
        // Signing in again is the way on when it is lost, and takes nothing from what was put there.
        std::fs::remove_dir_all(&sealed).unwrap();
        let third = home.open("THIRD").await.unwrap();
        assert_eq!(room_keys(&third).await, 0);
        assert!(home.old_is_whole());
    }

    #[tokio::test]
    async fn removing_the_account_takes_every_store_of_it_and_no_other() {
        let home = Home::new();
        let other = Stores::of(home.0.path(), "matrix:@alice:example.org2");
        home.put_old_store(&other.unsealed());
        let old = home.open("MOHO").await.unwrap();
        drop(home.open("AGAIN").await.unwrap());
        drop(old);
        home.sign_in_by_qr("NEVER").await;
        forget(home.0.path(), ACCOUNT);
        let left: Vec<_> = std::fs::read_dir(home.0.path().join("matrix-crypto")).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(left, [other.unsealed()]);
    }

    /// Killed at any moment: signing in again is finished by the next start, with the old messages; and by QR, where the
    /// account is saved last, the account as it was goes on with the store and the keys it had.
    #[tokio::test]
    async fn killed_at_any_moment_the_account_has_a_store_that_works() {
        const THIS: &str = "backend::matrix::cryptostore::tests::killed_at_any_moment_the_account_has_a_store_that_works";
        let Some((step, dir)) = atrest::killed::step() else {
            let prepare = |data: &Path| {
                let home = Home(tempfile::tempdir().unwrap());
                home.put_old_store(&Stores::of(data, ACCOUNT).unsealed());
            };
            let both = [("again", "is again"), ("qr", "is as it was")];
            std::thread::scope(|s| both.map(|(step, check)| s.spawn(move || atrest::killed::at_every_moment(THIS, prepare, step, check))).map(|t| t.join().unwrap()));
            return;
        };
        let user = <&UserId>::try_from("@alice:example.org").unwrap();
        let open = |device: &'static str| CryptoSession::open(&dir, ACCOUNT, user, device.into());
        match step.as_str() {
            "again" => drop(open("AGAIN").await.unwrap()),
            "qr" => {
                let account = matrix_sdk_crypto::vodozemac::olm::Account::new();
                CryptoSession::create_with_account(&dir, ACCOUNT, user, "AGAIN".into(), account, None).await.unwrap();
            }
            "is again" => {
                let session = open("AGAIN").await.unwrap();
                assert!(reads_the_old_message(&session).await);
                assert_eq!(room_keys(&session).await, 2);
                assert!(!has_store(&Stores::of(&dir, ACCOUNT).unsealed()), "the old store is wiped in the end");
            }
            _ => {
                let session = open("MOHO").await.unwrap();
                assert_eq!(key_of(&session), was()["ed"]);
                assert!(reads_the_old_message(&session).await);
            }
        }
    }
}
