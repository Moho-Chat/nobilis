//! What this computer remembers having sealed, and what happens when a file is no longer sealed (#372, D7 and D8).
//!
//! `vault` seals a file and opens it. It cannot say whether a file that is *not* sealed is one an older version wrote,
//! or something put in the place of one that was. That takes a memory of what was sealed, kept somewhere other than
//! beside the files: whoever can write the data directory could otherwise take the memory away with the file.
//!
//! # The ledger
//!
//! One small file per data directory, in this system's folder for local data and never in the data directory:
//!
//! - Linux: `~/.local/share/nobilis-state/` (or under `XDG_DATA_HOME`)
//! - macOS: `~/Library/Application Support/nobilis-state/`
//! - Windows: `%LOCALAPPDATA%\nobilis-state\`, which is not the roaming folder the data directory is in
//!
//! It holds hashes only, so it names no account. It is not a keystore: nobilis uses none (see `vault`), and a program
//! running as the user can write this folder as well as the other. What it stops is what D8 describes: a data
//! directory written to on its own, through a sync, a restored copy or a shared folder.
//!
//! Something that was never sealed is taken as it always was. Something that was sealed and is not any more is refused,
//! left where it is, and said to the person.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

const HEADER: &str = "nobilis sealed files, version 1";

/// What has been sealed in one data directory.
pub struct Ledger {
    file: PathBuf,
    known: Mutex<BTreeSet<String>>,
}

fn hash(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for part in parts {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

impl Ledger {
    /// The ledger for `data_dir`, kept in `state_dir`.
    pub fn open(state_dir: &Path, data_dir: &Path) -> Self {
        // The same directory by another spelling is the same directory.
        let named = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        let file = state_dir.join(format!("sealed-{}", hash(&[named.to_string_lossy().as_bytes()])));
        let known = match std::fs::read_to_string(&file) {
            Ok(text) => text.lines().skip(1).map(str::to_string).filter(|l| !l.is_empty()).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => {
                tracing::warn!("what was sealed before could not be read from {}: {e}", file.display());
                BTreeSet::new()
            }
        };
        Self { file, known: Mutex::new(known) }
    }

    fn known(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this was sealed before. `label` is the kind of thing (`vault::label`), `name` which one.
    pub fn was_sealed(&self, label: &str, name: &str) -> bool {
        self.known().contains(&hash(&[label.as_bytes(), name.as_bytes()]))
    }

    /// Remembers that this is sealed from now on.
    pub fn sealed(&self, label: &str, name: &str) {
        let mut known = self.known();
        if known.insert(hash(&[label.as_bytes(), name.as_bytes()])) {
            if let Err(e) = self.write(&known) {
                tracing::warn!("could not note in {} what is sealed: {e:#}", self.file.display());
            }
        }
    }

    /// Forgets everything: the person says the files that are there now are the ones they want.
    pub fn accept_what_is_there(&self) -> Result<()> {
        let mut known = self.known();
        known.clear();
        self.write(&known)
    }

    fn write(&self, known: &BTreeSet<String>) -> Result<()> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
            crate::secure::restrict_to_owner(dir)?;
        }
        let mut text = format!("{HEADER}\n");
        for id in known {
            text.push_str(id);
            text.push('\n');
        }
        let tmp = self.file.with_extension("tmp");
        let mut f = crate::secure::create_private_file(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &self.file).with_context(|| format!("writing {}", self.file.display()))
    }
}

fn state_dir() -> PathBuf {
    #[cfg(test)]
    {
        if let Some(dir) = std::env::var_os(killed::DIR) {
            return PathBuf::from(dir).join("state");
        }
        std::env::temp_dir().join(format!("nobilis-state-test-{}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        dirs::data_local_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local").join("share")).join("nobilis-state")
    }
}

/// The ledger of the daemon's own data directory.
pub fn ledger() -> &'static Ledger {
    static LEDGER: OnceLock<Ledger> = OnceLock::new();
    LEDGER.get_or_init(|| Ledger::open(&state_dir(), &crate::vault::key_dir()))
}

/// A file or store that was sealed before and now is not, or is not there. Its text is for the person.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Refused(String);

/// Refuses `what` ("the saved session of this Telegram account"), saying `then` to do about it.
pub fn refused(what: &str, then: &str) -> Refused {
    Refused(format!("moho did not open {what}. It was protected before and the copy there now is not, so something replaced it. {then}"))
}

/// Refuses to start `what` over when what was there is missing.
pub fn gone(what: &str, then: &str) -> Refused {
    Refused(format!("moho could not find {what} on this computer. {then}"))
}

/// The words for each kind of file the vault keeps.
pub fn refused_file(label: &str) -> Refused {
    use crate::vault::label::*;
    match label {
        ACCOUNTS => refused("your saved accounts", "If you put back a backup from an older moho, you can choose to use it."),
        TELEGRAM_SESSION => refused("this Telegram account's saved session", "It was left where it is."),
        TELEGRAM_SECRET => refused("this Telegram account's secret chats", "The copy was kept beside the new file. Start new secret chats to carry on."),
        XMPP_OMEMO => refused(
            "this XMPP account's encryption keys",
            "Until moho is started again it uses new keys. Remove the account and add it again if you do not have the right file.",
        ),
        _ => refused("a saved file", "It was left where it is."),
    }
}

// ---- what the person is told -----------------------------------------------------------------------------------------

static NOTICES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Something about the files on this computer the person has to know. Said once each until the daemon is started again.
pub fn tell(text: impl Into<String>) {
    let text = text.into();
    let mut notices = NOTICES.lock().unwrap_or_else(|e| e.into_inner());
    let id = hash(&[text.as_bytes()]);
    if notices.iter().all(|(known, _)| *known != id) {
        tracing::warn!("{text}");
        notices.push((id, text));
        TOLD.notify_one();
    }
}

static TOLD: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Sends `storageNotice` whenever there is another to tell. A frontend that connects later asks with `storageNotices`.
pub async fn announce(state: crate::state::AppState) {
    loop {
        TOLD.notified().await;
        state.events.emit("storageNotice", json!({ "notices": notices() }));
    }
}

/// What is waiting to be told, for a frontend to show: `[{ "id", "text" }]`.
pub fn notices() -> Value {
    let notices = NOTICES.lock().unwrap_or_else(|e| e.into_inner());
    json!(notices.iter().map(|(id, text)| json!({ "id": id, "text": text })).collect::<Vec<_>>())
}

// ---- when the daemon cannot start ------------------------------------------------------------------------------------

/// What the daemon exits with when the person has to decide or put something right first.
pub const NEEDS_THE_PERSON: i32 = 78;

/// Why the accounts could not be opened, in words for the person, as one line a frontend finds in the daemon's output:
/// `nobilis-startup-problem {"message", "detail", "accept"}`. `accept` is the label of the button that starts the
/// daemon again with `--accept-restored`, or null where there is nothing to accept.
pub fn startup_problem(data_dir: &Path, error: &anyhow::Error) -> Option<String> {
    let problem = if error.downcast_ref::<Refused>().is_some() {
        json!({
            "message": "Your saved accounts were replaced",
            "detail": "The accounts file was protected before and the one there now is not. If you put back a backup from an older moho, use it. If you did not, something else changed the file: quit, and put the right one back.",
            "accept": "Use the file that is there",
        })
    } else if crate::vault::is_sealed(&std::fs::read(data_dir.join("accounts.toml")).unwrap_or_default()) {
        json!({
            "message": "Your saved accounts could not be opened",
            "detail": format!(
                "The key that opens them is missing or is a different one. If you put back a backup, put back the file vault.key from the same backup too. Nothing was changed. The files are in {}",
                data_dir.display()
            ),
            "accept": Value::Null,
        })
    } else {
        return None;
    };
    Some(format!("nobilis-startup-problem {problem}"))
}

// ---- new stores ------------------------------------------------------------------------------------------------------

/// The vault a store being made now is sealed with.
///
/// `None` is "make it as before, unsealed": Linux and macOS when the key cannot be read, said once. Windows makes no
/// store then, so what was there stays in use.
pub fn vault_for_new_store() -> Result<Option<std::sync::Arc<crate::vault::Vault>>> {
    or_unsealed(crate::vault::vault(), cfg!(windows))
}

fn or_unsealed<V>(vault: Result<V>, refuse: bool) -> Result<Option<V>> {
    match vault {
        Ok(vault) => Ok(Some(vault)),
        Err(e) if refuse => {
            tracing::error!("no store is made without the vault: {e:#}");
            Err(anyhow::anyhow!(
                "moho could not get at the key that protects this account's data, so nothing was changed. Sign out of Windows and in again, then try once more"
            ))
        }
        Err(e) => {
            tracing::error!("a store is made unsealed: {e:#}");
            tell("moho could not get at the key that protects saved keys, so this account's keys are saved without that protection. Sign in again later to protect them.");
            Ok(None)
        }
    }
}

// ---- taking files away -----------------------------------------------------------------------------------------------

/// Overwrites a file, then deletes it. Not there is done.
///
/// On a disk that writes in place, what it held is gone. An SSD, and a file system that copies on write (btrfs, ZFS,
/// APFS), may keep the old blocks until they are used again, and nothing a program does can prevent that.
pub fn wipe(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        // Never through a link: what it points at is not ours to overwrite.
        Ok(meta) if !meta.is_file() => return std::fs::remove_file(path),
        Ok(_) => {}
    }
    // Best effort: a file that cannot be overwritten is still deleted.
    let _ = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
        let mut left = f.metadata()?.len();
        let zeros = [0u8; 64 * 1024];
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            f.write_all(&zeros[..n])?;
            left -= n as u64;
        }
        f.sync_all()
    })();
    std::fs::remove_file(path)
}

/// A SQLite database and what SQLite keeps beside it.
pub fn wipe_database(path: &Path) -> std::io::Result<()> {
    let mut first = Ok(());
    for suffix in ["", "-wal", "-journal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        if let Err(e) = wipe(Path::new(&file)) {
            first = first.and(Err(e));
        }
    }
    first
}

/// Wipes every file in a folder, then the folder.
pub fn wipe_folder(dir: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            wipe_folder(&entry.path())?;
        } else {
            wipe(&entry.path())?;
        }
    }
    std::fs::remove_dir(dir)
}

// ---- which stores this process has open ------------------------------------------------------------------------------

/// A store that has been replaced is wiped only when nothing here still writes to it.
static OPEN: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

/// Held by a store for as long as its file is open.
pub struct Opened(PathBuf);

impl Opened {
    pub fn new(path: &Path) -> Self {
        *OPEN.lock().unwrap_or_else(|e| e.into_inner()).entry(path.to_path_buf()).or_default() += 1;
        Self(path.to_path_buf())
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.0);
            }
        }
    }
}

pub fn is_open(path: &Path) -> bool {
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).contains_key(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_sealed_is_remembered_outside_the_data_directory_and_names_nobody() {
        let (state, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ledger = Ledger::open(state.path(), data.path());
        assert!(!ledger.was_sealed("omemo", "alice@example.org.omemo"));
        ledger.sealed("omemo", "alice@example.org.omemo");
        assert!(ledger.was_sealed("omemo", "alice@example.org.omemo"));
        assert!(!ledger.was_sealed("omemo", "bob@example.org.omemo"));
        assert!(!ledger.was_sealed("other", "alice@example.org.omemo"));

        // Kept across a restart, per data directory, with nothing in the directory itself.
        assert!(Ledger::open(state.path(), data.path()).was_sealed("omemo", "alice@example.org.omemo"));
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(!Ledger::open(state.path(), elsewhere.path()).was_sealed("omemo", "alice@example.org.omemo"));
        assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
        for file in std::fs::read_dir(state.path()).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(!text.contains("alice") && !text.contains("example"), "{text}");
        }

        ledger.accept_what_is_there().unwrap();
        assert!(!Ledger::open(state.path(), data.path()).was_sealed("omemo", "alice@example.org.omemo"));
    }

    #[test]
    fn without_the_key_windows_makes_no_store_and_the_others_say_it_is_unprotected() {
        assert_eq!(or_unsealed(Ok(1), true).unwrap(), Some(1));
        let words = or_unsealed::<u8>(Err(anyhow::anyhow!("no key")), true).unwrap_err().to_string();
        assert!(words.contains("nothing was changed"), "{words}");
        assert_eq!(or_unsealed::<u8>(Err(anyhow::anyhow!("no key")), false).unwrap(), None);
        assert_eq!(or_unsealed::<u8>(Err(anyhow::anyhow!("no key")), false).unwrap(), None);
        let told = notices().as_array().unwrap().iter().filter(|n| n["text"].as_str().unwrap().contains("without that protection")).count();
        assert_eq!(told, 1, "said once");
    }

    #[cfg(unix)]
    #[test]
    fn wiping_overwrites_before_it_deletes_and_does_not_follow_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (file, other_name) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&file, b"hunter2").unwrap();
        std::fs::hard_link(&file, &other_name).unwrap();
        wipe(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(std::fs::read(&other_name).unwrap(), [0; 7], "what the file held was overwritten");

        let kept = dir.path().join("kept");
        std::fs::write(&kept, b"mine").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&kept, &link).unwrap();
        wipe(&link).unwrap();
        assert!(!link.exists() && std::fs::read(&kept).unwrap() == b"mine");
        wipe(&link).unwrap();
    }
}

/// Tests that kill a process in the middle of making a store, and look at what is left from another one.
///
/// The process is this test binary again, running only the test that asked, with the step to take in its environment.
#[cfg(test)]
pub mod killed {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Instant;

    pub const DIR: &str = "NOBILIS_TEST_KILLED_DIR";
    const STEP: &str = "NOBILIS_TEST_KILLED_STEP";
    const MOMENTS: u32 = 16;

    /// In the other process: which step to take, and in which folder. Its key and its ledger are in there too.
    pub fn step() -> Option<(String, PathBuf)> {
        let (step, dir) = (std::env::var(STEP).ok()?, PathBuf::from(std::env::var_os(DIR)?));
        crate::vault::set_key_dir(dir.join("key"));
        Some((step, dir.join("data")))
    }

    fn other(test: &str, step: &str, dir: &Path) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", test, "--nocapture"]).env(STEP, step).env(DIR, dir).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    fn whole(test: &str, step: &str, dir: &Path, when: &str) {
        let done = other(test, step, dir).output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr));
        assert!(done.status.success() && said.contains("1 passed"), "{step}, {when}: {said}");
    }

    /// Has `step` killed at moments spread over all the time it takes, each time in a folder `prepare` made, and `check`
    /// look at what is left.
    pub fn at_every_moment(test: &str, prepare: impl Fn(&Path), step: &str, check: &str) {
        let fresh = || {
            let dir = tempfile::tempdir().unwrap();
            for name in ["key", "data"] {
                std::fs::create_dir_all(dir.path().join(name)).unwrap();
            }
            prepare(&dir.path().join("data"));
            dir
        };
        let dir = fresh();
        let started = Instant::now();
        whole(test, step, dir.path(), "left alone");
        let takes = started.elapsed();
        whole(test, check, dir.path(), "after it was left alone");
        for moment in 0..MOMENTS {
            let dir = fresh();
            let mut child = other(test, step, dir.path()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let after = takes * moment / MOMENTS;
            std::thread::sleep(after);
            let _ = child.kill();
            child.wait().unwrap();
            whole(test, check, dir.path(), &format!("killed after {after:?} of {takes:?}"));
        }
    }
}
