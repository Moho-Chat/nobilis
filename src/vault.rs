//! Credentials sealed at rest (#357).
//!
//! `accounts.toml`, a Telegram session, a Telegram secret-chat file and an
//! XMPP OMEMO store each hold enough to *be* the user somewhere. `secure.rs`
//! keeps those files private to the user; this module keeps what is inside
//! them unreadable to anything that has the file but not the user's key.
//!
//! # The sealed form
//!
//! ```text
//! MAGIC (8) | VERSION (1) | NONCE (24) | XChaCha20-Poly1305 ciphertext + tag (16)
//! ```
//!
//! The magic starts with 0x89, which no TOML or JSON file - which is what
//! every one of these files was before - can begin with, so a plaintext file
//! and a sealed one are never mistaken for each other. The header and a label
//! naming what kind of file it is (`accounts`, `telegram-session`...) are the
//! associated data, so a changed header, a changed nonce, a changed byte of
//! ciphertext, or a sealed file moved into another file's place all fail the
//! tag check, rather than decrypting to something.
//!
//! # The key
//!
//! One random 32-byte key per data directory, in `vault.key` there.
//!
//! **Windows**: the key is wrapped with DPAPI (`CryptProtectData`, user scope,
//! UI forbidden). The file is useless without the user's Windows logon: a
//! copy of the profile directory, a backup, or another user - an administrator
//! included, short of resetting the user's password and with it their DPAPI
//! master keys - gets an encrypted blob and nothing else.
//!
//! **Linux, macOS, other Unix**: the key is stored as-is in a 0600 file. No
//! keyring daemon is assumed, because the daemon runs headless (servers,
//! CI, a desktop session that has not unlocked its keyring yet) and a vault
//! that refused to open there would lock people out of their accounts. What
//! that buys is narrower than on Windows, and is stated here so nobody reads
//! more into it: the key is a file of its own, so a sealed file on its own -
//! `accounts.toml` attached to a bug report, synced or committed with a
//! dotfiles repository, a session file copied somewhere - gives nothing away.
//! A copy of the whole data directory takes the key with it, and anything
//! that can read every file the user owns - root, or another process running
//! as the user - can read the key too, as it could read a keyring the session
//! has unlocked. A platform keystore would narrow those cases and is a
//! separate piece of work.
//!
//! # Upgrading
//!
//! A file written before this existed is plaintext. [`read`] takes it as it
//! is and immediately writes it back sealed, through a temporary file and a
//! rename, so an interrupted upgrade leaves either the old file or the new one
//! and never half of either.
//!
//! That is for a file this computer never sealed. Once one has been, plaintext
//! in its place is refused and left alone: see `atrest` for how that is known.

use crate::atrest::Ledger;
use anyhow::{anyhow, bail, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::RngCore;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use zeroize::Zeroizing;

/// What a sealed file begins with. 0x89 is never the first byte of UTF-8 text.
pub const MAGIC: &[u8; 8] = b"\x89NBVAULT";
/// The sealed format. A later one would be read alongside this one, not instead.
pub const VERSION: u8 = 1;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + 1 + NONCE_LEN;

/// What each sealed file is, bound into it so one cannot stand in for another.
pub mod label {
    pub const ACCOUNTS: &str = "accounts";
    pub const TELEGRAM_SESSION: &str = "telegram-session";
    pub const TELEGRAM_SECRET: &str = "telegram-secret";
    pub const XMPP_OMEMO: &str = "xmpp-omemo";
    pub const DISCORD_SESSION: &str = "discord-session";
    /// Not files of the vault's but stores sealed under keys it gives out: see [`super::Vault::subkey`].
    pub const SIGNAL_STORE: &str = "signal-store";
    pub const MATRIX_STORE: &str = "matrix-store";
}

/// Whether these bytes are a sealed file (rather than the plaintext an older version wrote).
pub fn is_sealed(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// A key, and the sealing and opening it does.
pub struct Vault {
    key: Zeroizing<[u8; 32]>,
}

impl Vault {
    pub fn from_key(key: [u8; 32]) -> Self {
        Self { key: Zeroizing::new(key) }
    }

    fn random() -> Self {
        let mut key = Zeroizing::new([0u8; 32]);
        rand::rngs::OsRng.fill_bytes(key.as_mut());
        Self { key }
    }

    /// A key of its own for one purpose, for what is not a file the vault seals whole. Knowing it says nothing about
    /// the vault's key or another purpose's.
    pub fn subkey(&self, purpose: &str) -> Zeroizing<[u8; 32]> {
        use hmac012::Mac;
        let mut mac = <hmac012::Hmac<sha2::Sha256> as Mac>::new_from_slice(self.key.as_ref()).expect("HMAC takes a key of any length");
        mac.update(b"nobilis vault subkey v1\0");
        mac.update(purpose.as_bytes());
        Zeroizing::new(mac.finalize().into_bytes().into())
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(self.key.as_ref().into())
    }

    fn aad(header: &[u8], label: &str) -> Vec<u8> {
        let mut aad = Vec::with_capacity(header.len() + 1 + label.len());
        aad.extend_from_slice(header);
        aad.push(0);
        aad.extend_from_slice(label.as_bytes());
        aad
    }

    /// Seals `plain` as the kind of file `label` names, under a fresh random nonce.
    pub fn seal(&self, label: &str, plain: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let mut out = Vec::with_capacity(HEADER_LEN + plain.len() + TAG_LEN);
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&nonce);
        let aad = Self::aad(&out[..MAGIC.len() + 1], label);
        let sealed = self
            .cipher()
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: &aad })
            .expect("XChaCha20-Poly1305 cannot fail to encrypt an in-memory buffer");
        out.extend_from_slice(&sealed);
        out
    }

    /// Opens what [`seal`](Self::seal) made. Anything changed, or the wrong key or label, is an error.
    pub fn open(&self, label: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        if !is_sealed(sealed) {
            bail!("not a sealed file");
        }
        if sealed.len() < HEADER_LEN + TAG_LEN {
            bail!("sealed file is truncated");
        }
        let version = sealed[MAGIC.len()];
        if version != VERSION {
            bail!("sealed file is version {version}, which this build does not read");
        }
        let nonce = &sealed[MAGIC.len() + 1..HEADER_LEN];
        let aad = Self::aad(&sealed[..MAGIC.len() + 1], label);
        self.cipher()
            .decrypt(XNonce::from_slice(nonce), Payload { msg: &sealed[HEADER_LEN..], aad: &aad })
            .map_err(|_| anyhow!("sealed file does not open with this key: it was changed, or sealed under another key"))
    }
}

/// Reads a file that may be sealed. `None` when there is no file.
///
/// A plaintext file (one an older version wrote) is returned as it is and
/// rewritten sealed straight away; if that rewrite fails, the plaintext is
/// still returned and the next save seals it. Plaintext where this computer
/// has already sealed a file is not that: it is refused with
/// [`Refused`](crate::atrest::Refused), and stays as it is.
pub fn read_with(vault: &Vault, ledger: &Ledger, path: &Path, label: &str) -> Result<Option<Vec<u8>>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if is_sealed(&bytes) {
        let plain = vault.open(label, &bytes).with_context(|| format!("opening {}", path.display()))?;
        ledger.sealed(label, &name_of(path));
        finish_wiping(path);
        return Ok(Some(plain));
    }
    if ledger.was_sealed(label, &name_of(path)) {
        tracing::error!("{} was sealed before and is not now; it is refused", path.display());
        return Err(crate::atrest::refused_file(label).into());
    }
    let plain = Zeroizing::new(bytes);
    match write_with(vault, ledger, path, label, &plain) {
        Ok(()) => tracing::info!("sealed {} at rest", path.display()),
        Err(e) => tracing::warn!("could not seal {} at rest yet: {e:#}", path.display()),
    }
    Ok(Some(plain.to_vec()))
}

/// Writes `plain` sealed: to a private temporary file beside it, then renamed over it.
pub fn write_with(vault: &Vault, ledger: &Ledger, path: &Path, label: &str, plain: &[u8]) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).with_context(|| format!("making {}", parent.display()))?;
    }
    let sealed = vault.seal(label, plain);
    let tmp = temporary_beside(path);
    let written = (|| -> Result<()> {
        let mut f = crate::secure::create_private_file(&tmp)?;
        f.write_all(&sealed)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    // What is about to be replaced, if it is plaintext, keeps a second name so that it can be overwritten once the
    // sealed file has taken its place. The rename itself stays the one step it was.
    finish_wiping(path);
    if starts_sealed(path) == Some(false) {
        if let Err(e) = std::fs::hard_link(path, plaintext_beside(path)) {
            tracing::debug!("{} will be deleted without being overwritten: {e}", path.display());
        }
    }
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    finish_wiping(path);
    // A file restored from a backup keeps whatever mode it had otherwise.
    crate::secure::restrict_file_to_owner(path)?;
    ledger.sealed(label, &name_of(path));
    Ok(())
}

/// What the ledger calls a file: where it is, however its folder was spelled.
fn name_of(path: &Path) -> String {
    let folder = path.parent().map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())).unwrap_or_default();
    folder.join(path.file_name().unwrap_or_default()).to_string_lossy().into_owned()
}

/// Whether the file there is sealed; `None` when there is none to read.
fn starts_sealed(path: &Path) -> Option<bool> {
    use std::io::Read;
    let mut start = Vec::with_capacity(MAGIC.len());
    std::fs::File::open(path).ok()?.take(MAGIC.len() as u64).read_to_end(&mut start).ok()?;
    Some(is_sealed(&start))
}

/// Overwrites and deletes the plaintext a sealed file replaced. Also what a stop half way through left: before the
/// rename both names are the one file still in use, and only the second name goes.
fn finish_wiping(path: &Path) {
    let old = plaintext_beside(path);
    if !old.exists() {
        return;
    }
    let done = if starts_sealed(path) == Some(true) { crate::atrest::wipe(&old) } else { std::fs::remove_file(&old) };
    if let Err(e) = done {
        tracing::warn!("{} is still there: {e}", old.display());
    }
}

fn plaintext_beside(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".vault-old");
    path.with_file_name(name)
}

fn temporary_beside(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".vault-tmp");
    path.with_file_name(name)
}

/// [`read_with`], under this data directory's key.
pub fn read(path: &Path, label: &str) -> Result<Option<Vec<u8>>> {
    read_with(&*vault()?, crate::atrest::ledger(), path, label)
}

/// [`write_with`], under this data directory's key.
pub fn write(path: &Path, label: &str, plain: &[u8]) -> Result<()> {
    write_with(&*vault()?, crate::atrest::ledger(), path, label, plain)
}

/// Seals something small that is kept inside another file, a database's row for one.
pub fn seal_value(label: &str, plain: &[u8]) -> Result<Vec<u8>> {
    Ok(vault()?.seal(label, plain))
}

/// Opens what [`seal_value`] made.
pub fn open_value(label: &str, sealed: &[u8]) -> Result<Vec<u8>> {
    vault()?.open(label, sealed)
}

// ---- the key -----------------------------------------------------------------

static KEY_DIR: OnceLock<PathBuf> = OnceLock::new();
static VAULT: Mutex<Option<std::sync::Arc<Vault>>> = Mutex::new(None);

/// Where `vault.key` lives: the daemon's data directory. Set once, at startup, before anything is read.
pub fn set_key_dir(dir: PathBuf) {
    let _ = KEY_DIR.set(dir);
}

pub fn key_dir() -> PathBuf {
    if let Some(dir) = KEY_DIR.get() {
        return dir.clone();
    }
    // Tests never touch the user's real key.
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("nobilis-vault-test-{}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        crate::default_data_dir()
    }
}

pub fn vault() -> Result<std::sync::Arc<Vault>> {
    let mut slot = VAULT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = slot.as_ref() {
        return Ok(v.clone());
    }
    refuse_to_replace_a_lost_key(&key_dir())?;
    let v = std::sync::Arc::new(load_or_create_key(&key_dir())?);
    *slot = Some(v.clone());
    Ok(v)
}

/// What a key file begins with, then one byte for how the key inside is kept.
const KEY_MAGIC: &[u8; 7] = b"\x89NBVKEY";
#[cfg_attr(windows, allow(dead_code))]
const KEY_SCHEME_FILE: u8 = 1;
#[cfg_attr(not(windows), allow(dead_code))]
const KEY_SCHEME_DPAPI: u8 = 2;

/// A new key beside accounts sealed under another would never open them, and would stand in the way of the right one
/// when it is put back.
fn refuse_to_replace_a_lost_key(dir: &Path) -> Result<()> {
    if !dir.join("vault.key").exists() && starts_sealed(&dir.join("accounts.toml")) == Some(true) {
        bail!("there is no vault.key in {}, and the accounts there are sealed under one", dir.display());
    }
    Ok(())
}

/// The key in `dir/vault.key`, made the first time.
pub fn load_or_create_key(dir: &Path) -> Result<Vault> {
    let path = dir.join("vault.key");
    match std::fs::read(&path) {
        Ok(bytes) => return unwrap_key(&bytes).with_context(|| format!("reading the vault key in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    let vault = Vault::random();
    let mut stored = KEY_MAGIC.to_vec();
    stored.extend_from_slice(&Zeroizing::new(wrap_key(&vault.key)?));
    // Created exclusively: if another process got there first, its key is the key.
    let created = {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path)
    };
    match created {
        Ok(mut f) => {
            use std::io::Write;
            let written = f.write_all(&stored).and_then(|_| f.sync_all());
            if let Err(e) = written {
                drop(f);
                let _ = std::fs::remove_file(&path);
                return Err(e).with_context(|| format!("writing {}", path.display()));
            }
            crate::secure::restrict_file_to_owner(&path)?;
            tracing::info!("made the vault key at {}", path.display());
            Ok(vault)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            unwrap_key(&bytes)
        }
        Err(e) => Err(e).with_context(|| format!("creating {}", path.display())),
    }
}

fn unwrap_key(bytes: &[u8]) -> Result<Vault> {
    let Some(rest) = bytes.strip_prefix(KEY_MAGIC.as_slice()) else { bail!("not a vault key file") };
    let Some((&scheme, payload)) = rest.split_first() else { bail!("vault key file is truncated") };
    let key = unwrap_key_payload(scheme, payload)?;
    Ok(Vault::from_key(*key))
}

#[cfg(not(windows))]
fn wrap_key(key: &[u8; 32]) -> Result<Vec<u8>> {
    let mut out = vec![KEY_SCHEME_FILE];
    out.extend_from_slice(key);
    Ok(out)
}

#[cfg(not(windows))]
fn unwrap_key_payload(scheme: u8, payload: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    match scheme {
        KEY_SCHEME_FILE => {
            let key: [u8; 32] = payload.try_into().map_err(|_| anyhow!("vault key is the wrong length"))?;
            Ok(Zeroizing::new(key))
        }
        KEY_SCHEME_DPAPI => bail!("this vault key is protected by Windows DPAPI and opens only on the Windows account that made it"),
        other => bail!("unknown vault key scheme {other}"),
    }
}

#[cfg(windows)]
fn wrap_key(key: &[u8; 32]) -> Result<Vec<u8>> {
    let mut out = vec![KEY_SCHEME_DPAPI];
    out.extend_from_slice(&dpapi::protect(key)?);
    Ok(out)
}

#[cfg(windows)]
fn unwrap_key_payload(scheme: u8, payload: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    match scheme {
        KEY_SCHEME_DPAPI => {
            let plain = Zeroizing::new(dpapi::unprotect(payload)?);
            let key: [u8; 32] = plain.as_slice().try_into().map_err(|_| anyhow!("vault key is the wrong length"))?;
            Ok(Zeroizing::new(key))
        }
        KEY_SCHEME_FILE => bail!("this vault key is not DPAPI-protected; refusing a key that was not made on this Windows account"),
        other => bail!("unknown vault key scheme {other}"),
    }
}

/// Windows DPAPI, the two calls this needs and nothing else.
#[cfg(windows)]
#[allow(unsafe_code)]
mod dpapi {
    use anyhow::{bail, Result};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// Mixed into DPAPI so that a blind `CryptUnprotectData` by another program of the same user does not open it.
    const ENTROPY: &[u8] = b"nobilis vault key v1";

    fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 }
    }

    /// Copies DPAPI's output out and frees it with `LocalFree`, as DPAPI requires.
    ///
    /// SAFETY: `out` must be a blob DPAPI filled in on success: `pbData` points at
    /// `cbData` bytes it allocated with `LocalAlloc`.
    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if out.pbData.is_null() {
            return Vec::new();
        }
        // SAFETY: per this function's contract, pbData..pbData+cbData is valid for reads.
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        // SAFETY: the buffer was allocated by DPAPI with LocalAlloc and is freed exactly once here.
        unsafe { LocalFree(out.pbData as _) };
        bytes
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: every pointer is to a live local; DPAPI only reads `input` and `entropy`
        // (the *mut in the struct is the C header's, not a write) and fills `out`.
        let ok = unsafe {
            CryptProtectData(&input, std::ptr::null(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        if ok == 0 {
            bail!("CryptProtectData failed: {}", std::io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so `out` is DPAPI's allocation.
        Ok(unsafe { take(out) })
    }

    pub fn unprotect(sealed: &[u8]) -> Result<Vec<u8>> {
        let input = blob(sealed);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: as in `protect`; the description out-pointer is null, which DPAPI allows.
        let ok = unsafe {
            CryptUnprotectData(&input, std::ptr::null_mut(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        if ok == 0 {
            bail!("CryptUnprotectData failed (was the key made under another Windows account?): {}", std::io::Error::last_os_error());
        }
        // SAFETY: the call succeeded, so `out` is DPAPI's allocation.
        Ok(unsafe { take(out) })
    }
}

#[cfg(test)]
pub mod testing {
    /// The plaintext of a sealed file, for a test that checks what was written.
    pub fn read_text(path: &std::path::Path, label: &str) -> String {
        let bytes = std::fs::read(path).expect("the file is there");
        assert!(super::is_sealed(&bytes), "{} is sealed on disk", path.display());
        String::from_utf8(super::read(path, label).unwrap().unwrap()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nobilis-vault-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn vault() -> Vault {
        Vault::from_key([7; 32])
    }

    /// A ledger beside the test's folder, not in it.
    fn ledger(dir: &Path) -> Ledger {
        Ledger::open(&dir.with_extension("state"), dir)
    }

    #[test]
    fn what_is_sealed_opens_and_looks_nothing_like_what_went_in() {
        let v = vault();
        let sealed = v.seal(label::ACCOUNTS, b"token = \"hunter2\"");
        assert!(is_sealed(&sealed));
        assert_eq!(sealed[MAGIC.len()], VERSION);
        assert!(!sealed.windows(7).any(|w| w == b"hunter2"));
        assert_eq!(v.open(label::ACCOUNTS, &sealed).unwrap(), b"token = \"hunter2\"");
        assert_ne!(v.seal(label::ACCOUNTS, b"x"), v.seal(label::ACCOUNTS, b"x"), "a fresh nonce each time");
        assert_eq!(v.open(label::ACCOUNTS, &v.seal(label::ACCOUNTS, b"")).unwrap(), b"");
    }

    #[test]
    fn plaintext_is_never_taken_for_sealed() {
        assert!(!is_sealed(b"[[irc_account]]\n"));
        assert!(!is_sealed(b"{\"home_dc\":2}"));
        assert!(!is_sealed(b""));
        assert!(vault().open(label::ACCOUNTS, b"[[irc_account]]").is_err());
    }

    #[test]
    fn any_change_anywhere_is_refused() {
        let v = vault();
        let sealed = v.seal(label::ACCOUNTS, b"secret material");
        for i in 0..sealed.len() {
            let mut t = sealed.clone();
            t[i] ^= 0x01;
            assert!(v.open(label::ACCOUNTS, &t).is_err(), "a flipped bit at {i} was accepted");
        }
        assert!(v.open(label::ACCOUNTS, &sealed[..sealed.len() - 1]).is_err(), "truncated");
        assert!(v.open(label::ACCOUNTS, &sealed[..HEADER_LEN + TAG_LEN - 1]).is_err(), "shorter than a header and tag");
        let mut longer = sealed.clone();
        longer.push(0);
        assert!(v.open(label::ACCOUNTS, &longer).is_err(), "extended");
        assert!(Vault::from_key([8; 32]).open(label::ACCOUNTS, &sealed).is_err(), "another key");
        assert!(v.open(label::XMPP_OMEMO, &sealed).is_err(), "one kind of file cannot stand in for another");
    }

    #[test]
    fn a_plaintext_file_is_read_and_sealed_on_first_load_and_left_alone_after() {
        let dir = dir("migrate");
        let path = dir.join("accounts.toml");
        std::fs::write(&path, b"[[irc_account]]\npassword = \"hunter2\"\n").unwrap();
        let v = vault();
        let first = read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).unwrap().unwrap();
        assert_eq!(first, b"[[irc_account]]\npassword = \"hunter2\"\n");
        let on_disk = std::fs::read(&path).unwrap();
        assert!(is_sealed(&on_disk), "resealed in place");
        assert!(!on_disk.windows(7).any(|w| w == b"hunter2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!temporary_beside(&path).exists(), "no temporary file left behind");
        // Idempotent: the second load reads the sealed file and does not rewrite it.
        let second = read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).unwrap().unwrap();
        assert_eq!(second, first);
        assert_eq!(std::fs::read(&path).unwrap(), on_disk, "a sealed file is not rewritten by reading it");
        std::fs::remove_dir_all(dir).ok();
    }

    /// D8: what was sealed once is not taken unsealed again, whoever put it there.
    #[test]
    fn plaintext_in_place_of_a_file_that_was_sealed_is_refused_and_left_alone() {
        let dir = dir("downgrade");
        let path = dir.join("accounts.toml");
        let v = vault();
        write_with(&v, &ledger(&dir), &path, label::ACCOUNTS, b"mine").unwrap();
        std::fs::write(&path, b"planted").unwrap();
        // Opened afresh, as after a restart.
        let error = read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).unwrap_err();
        assert!(error.downcast_ref::<crate::atrest::Refused>().is_some(), "{error:#}");
        assert_eq!(std::fs::read(&path).unwrap(), b"planted");
        // Another file of the same kind that never was sealed is an old one, and taken.
        let other = dir.join("other.toml");
        std::fs::write(&other, b"old").unwrap();
        assert_eq!(read_with(&v, &ledger(&dir), &other, label::ACCOUNTS).unwrap().unwrap(), b"old");
        // The person says it is theirs: a backup from before there was a vault.
        ledger(&dir).accept_what_is_there().unwrap();
        assert_eq!(read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).unwrap().unwrap(), b"planted");
        assert!(is_sealed(&std::fs::read(&path).unwrap()));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The plaintext a sealed file replaces is overwritten, and a stop at any step leaves a file that opens.
    #[test]
    fn a_stop_between_any_two_steps_of_sealing_leaves_the_file_whole() {
        let dir = dir("stops");
        let path = dir.join("f");
        let old = plaintext_beside(&path);
        let v = vault();
        // Stopped before the rename: both names are the plaintext in use.
        std::fs::write(&path, b"secret").unwrap();
        std::fs::hard_link(&path, &old).unwrap();
        std::fs::write(temporary_beside(&path), b"half").unwrap();
        assert_eq!(read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).unwrap().unwrap(), b"secret");
        assert!(is_sealed(&std::fs::read(&path).unwrap()) && !old.exists() && !temporary_beside(&path).exists());
        // Stopped after it: the second name is all that is left of the plaintext.
        std::fs::write(&old, b"secret").unwrap();
        assert_eq!(read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).unwrap().unwrap(), b"secret");
        assert!(!old.exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_missing_file_is_none_and_a_tampered_one_is_an_error() {
        let dir = dir("missing");
        let v = vault();
        assert!(read_with(&v, &ledger(&dir), &dir.join("nope"), label::ACCOUNTS).unwrap().is_none());
        let path = dir.join("f");
        write_with(&v, &ledger(&dir), &path, label::ACCOUNTS, b"abc").unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x80;
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_with(&v, &ledger(&dir), &path, label::ACCOUNTS).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "a file that fails to open is left as it is");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_key_is_made_once_kept_private_and_the_same_next_time() {
        let dir = dir("key");
        let a = load_or_create_key(&dir).unwrap();
        let b = load_or_create_key(&dir).unwrap();
        assert_eq!(*a.key, *b.key);
        let sealed = a.seal(label::ACCOUNTS, b"x");
        assert_eq!(b.open(label::ACCOUNTS, &sealed).unwrap(), b"x");
        let stored = std::fs::read(dir.join("vault.key")).unwrap();
        assert!(stored.starts_with(KEY_MAGIC));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("vault.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        assert!(!stored.windows(32).any(|w| w == a.key.as_slice()), "DPAPI wraps the key");
        // Another directory, another key.
        let other = dir.join("other");
        assert_ne!(*load_or_create_key(&other).unwrap().key, *a.key);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_lost_key_is_not_replaced_while_there_are_accounts_sealed_under_it() {
        let dir = dir("lostkey");
        assert!(refuse_to_replace_a_lost_key(&dir).is_ok(), "nothing there yet");
        write_with(&load_or_create_key(&dir).unwrap(), &ledger(&dir), &dir.join("accounts.toml"), label::ACCOUNTS, b"x").unwrap();
        assert!(refuse_to_replace_a_lost_key(&dir).is_ok());
        std::fs::remove_file(dir.join("vault.key")).unwrap();
        let error = refuse_to_replace_a_lost_key(&dir).unwrap_err();
        let line = crate::atrest::startup_problem(&dir, &error).unwrap();
        assert!(line.contains("vault.key") && line.contains("\"accept\":null"), "{line}");
        let refused = anyhow::Error::from(crate::atrest::refused_file(label::ACCOUNTS)).context("opening account store");
        assert!(crate::atrest::startup_problem(&dir, &refused).unwrap().contains("Use the file that is there"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_damaged_key_file_is_an_error_not_a_new_key() {
        let dir = dir("badkey");
        std::fs::write(dir.join("vault.key"), b"garbage").unwrap();
        assert!(load_or_create_key(&dir).is_err());
        assert_eq!(std::fs::read(dir.join("vault.key")).unwrap(), b"garbage", "never overwritten");
        let mut truncated = KEY_MAGIC.to_vec();
        truncated.push(KEY_SCHEME_FILE);
        truncated.extend_from_slice(&[1; 16]);
        std::fs::write(dir.join("vault.key"), &truncated).unwrap();
        assert!(load_or_create_key(&dir).is_err());
        std::fs::remove_dir_all(dir).ok();
    }
}
