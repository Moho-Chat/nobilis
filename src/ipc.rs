//! Where a frontend and the daemon meet, on whichever system this is.
//!
//! nobilis talks newline-delimited JSON to local clients over a local IPC
//! primitive. Which primitive that is, is the only genuinely
//! operating-system-shaped decision in the daemon, so it lives here and
//! nowhere else: everything above this module - all ninety-odd RPC methods,
//! the event fan-out, the per-connection subscriptions - is written against
//! `Conn` and never learns what it actually is.
//!
//! Deliberately not a TCP socket on loopback, which would have been one
//! implementation for both. A loopback port is reachable by every process and
//! every user on the machine, so it would have to carry a token to be safe at
//! all, and the token would have to be stored somewhere with the very
//! filesystem permissions this arrangement is trying to rely on. Both systems
//! offer a local primitive that answers "who may connect" with the operating
//! system's own access control, so both use theirs:
//!
//!   - Unix domain socket in a 0700 directory, on Linux and macOS
//!   - Named pipe that only this user and the system may open, on Windows
//!
//! A named pipe is not a file, so on Windows the "path" is a pipe name.
//! `PathBuf` carries both because a pipe name is a perfectly good path string,
//! and using one type keeps the `--socket-path` option meaningful everywhere.
//!
//! ## Which pipe, and whose (#372, D6)
//!
//! Pipe names are one list for the whole machine and anybody may make one, so on Windows a name says nothing about who
//! answers on it. This is the one place the rule is written down; every frontend follows it.
//!
//!   1. The daemon makes the pipe `\\.\pipe\nobilis-<the user's SID>-<32 hex digits>`, another one at every start, as its
//!      first instance, with access for the user and SYSTEM only and none from the network.
//!   2. It then writes `ipc.json` into its data directory, which other users cannot read:
//!      `{"version": 1, "endpoint": "<the pipe>", "key": "<64 hex digits>"}`. The key is new at every start too, and the
//!      file goes when the daemon ends.
//!   3. A frontend reads that file, and nothing else, to find the daemon: from `%USERPROFILE%\.config\nobilis` if that
//!      folder exists, else from `%APPDATA%\nobilis`. That is `default_data_dir` in main.rs.
//!   4. On every connection it first calls `proveOwner {"nonce"}` with 32 random bytes in hex. The right answer is
//!      `{"proof"}`: the HMAC-SHA256, in hex, under the key's 32 bytes, of `nobilis ipc v1`, the endpoint and the nonce as
//!      sent, joined by newlines. Until it has come nothing else is sent and nothing that arrives is believed; without it
//!      the frontend hangs up.
//!
//! `\\.\pipe\nobilis`, the name before this, is not used any more. A frontend may ask what answers there to shut down
//! (that is a daemon from before, holding the lock) and nothing else.
//!
//! On Linux and macOS the socket's folder answers the question: it is the user's and nobody else may write to it.

use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod imp {
    use anyhow::{Context, Result};
    use std::path::{Path, PathBuf};

    /// One client's connection.
    pub type Conn = tokio::net::UnixStream;

    pub struct Listener {
        inner: tokio::net::UnixListener,
    }

    impl Listener {
        pub async fn bind(path: &Path) -> Result<Self> {
            if let Some(dir) = path.parent() {
                tokio::fs::create_dir_all(dir)
                    .await
                    .with_context(|| format!("creating {}", dir.display()))?;
                // The directory is the access control: 0700 means only this
                // user can reach the socket inside it, whatever the socket's
                // own mode ends up being.
                crate::secure::restrict_to_owner(dir)?;
            }
            // A socket file left behind by a crash would refuse the bind. The
            // singleton lock in main.rs has already established that no other
            // instance is running, so anything still here is stale.
            if path.exists() {
                tokio::fs::remove_file(path).await.ok();
            }
            let inner = tokio::net::UnixListener::bind(path)
                .with_context(|| format!("binding {}", path.display()))?;
            Ok(Self { inner })
        }

        pub async fn accept(&mut self) -> Result<Conn> {
            let (stream, _addr) = self.inner.accept().await?;
            Ok(stream)
        }
    }

    /// The socket this system puts under the user's runtime directory.
    pub fn default_endpoint() -> PathBuf {
        // XDG_RUNTIME_DIR is a per-user directory the system already
        // guarantees is private and cleaned up at logout, which is exactly
        // what a socket wants. /tmp is the fallback for a session that has
        // none, where the 0700 directory above does the same job by hand.
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(dirs::runtime_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("nobilis")
            .join("nobilis.sock")
    }
}

#[cfg(windows)]
mod imp {
    use anyhow::{Context, Result};
    use std::path::{Path, PathBuf};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    /// One client's connection.
    pub type Conn = NamedPipeServer;

    /// A named pipe listener.
    ///
    /// Windows models this differently from a Unix socket in a way that
    /// cannot be hidden any further down: a pipe *instance* serves exactly one
    /// client, so accepting means handing over the instance that was waiting
    /// and immediately creating the next one. Getting that order wrong leaves
    /// a window with no instance listening, during which a connecting client
    /// is refused outright rather than queued - so the replacement is created
    /// before the connected instance is handed out.
    pub struct Listener {
        name: String,
        next: Option<NamedPipeServer>,
        access: Access,
    }

    /// Who may open the pipe: this user and SYSTEM. What a pipe gets without being told lets everyone on the machine
    /// read it.
    struct Access(*mut core::ffi::c_void);

    // SAFETY: it is memory the system allocated for the descriptor, which nothing changes until it is freed.
    #[allow(unsafe_code)]
    unsafe impl Send for Access {}

    impl Access {
        #[allow(unsafe_code)]
        fn only_this_user() -> Result<Self> {
            use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
            let rule: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;{})", user_sid()?).encode_utf16().chain([0]).collect();
            let mut descriptor = std::ptr::null_mut();
            // SAFETY: the string ends in a zero and outlives the call, which allocates what it answers with.
            let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(rule.as_ptr(), SDDL_REVISION_1, &mut descriptor, std::ptr::null_mut()) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error()).context("making the pipe's access list");
            }
            Ok(Self(descriptor))
        }

        /// One instance of the pipe. Every instance needs the list: the first one's is not handed on.
        #[allow(unsafe_code)]
        fn create(&self, name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
            use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            };
            // SAFETY: both the attributes and the descriptor they point to outlive the call.
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(first)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
            }
        }
    }

    impl Drop for Access {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: allocated by the call above, and freed once.
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
        }
    }

    /// The user this process runs as, as `S-1-5-21-...`.
    #[allow(unsafe_code)]
    pub(super) fn user_sid() -> Result<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let failed = || std::io::Error::last_os_error();
        let mut token = std::ptr::null_mut();
        // SAFETY: the handle of this process is always good, and `token` is written before it is used.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(failed()).context("asking who is running this");
        }
        // Room for the largest SID there is, aligned as the structure in front of it needs.
        let mut user = [0u64; 32];
        let mut length = 0;
        // SAFETY: the buffer is as long as is said; the token is closed once.
        let ok = unsafe {
            let ok = GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), std::mem::size_of_val(&user) as u32, &mut length);
            let error = failed();
            CloseHandle(token);
            if ok == 0 { Err(error) } else { Ok(()) }
        };
        ok.context("asking who is running this")?;
        let mut text = std::ptr::null_mut();
        // SAFETY: the call above filled the buffer with a TOKEN_USER whose SID lies in the same buffer. The string that
        // comes back ends in a zero, and is freed once.
        unsafe {
            if ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text) == 0 {
                return Err(failed()).context("writing out who is running this");
            }
            let length = (0..).take_while(|i| *text.add(*i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sid)
        }
    }

    impl Listener {
        pub async fn bind(path: &Path) -> Result<Self> {
            let name = path.to_string_lossy().into_owned();
            // first_pipe_instance refuses if another process already owns this
            // name, which is the same protection the Unix side gets from the
            // singleton lock plus an exclusive bind.
            let access = Access::only_this_user()?;
            let first = access.create(&name, true).with_context(|| format!("creating named pipe {name}"))?;
            Ok(Self { name, next: Some(first), access })
        }

        pub async fn accept(&mut self) -> Result<Conn> {
            let server = match self.next.take() {
                Some(s) => s,
                None => self.access.create(&self.name, false)?,
            };
            server.connect().await.context("waiting for a client on the named pipe")?;
            self.next = Some(
                self.access
                    .create(&self.name, false)
                    .with_context(|| format!("creating the next instance of {}", self.name))?,
            );
            Ok(server)
        }
    }

    /// The pipe name this daemon answers on.
    ///
    /// Another one at every start, so that nobody can be waiting on it; see
    /// the rule at the top.
    pub fn default_endpoint() -> PathBuf {
        let sid = user_sid().unwrap_or_else(|e| {
            tracing::warn!("ipc: {e:#}");
            "user".to_string()
        });
        PathBuf::from(format!(r"\\.\pipe\nobilis-{sid}-{:032x}", rand::random::<u128>()))
    }
}

pub use imp::{Conn, Listener};

/// Where a frontend should look for this daemon by default.
pub fn default_endpoint() -> PathBuf {
    imp::default_endpoint()
}

/// Opens the local endpoint clients connect to.
pub async fn listen(path: &Path) -> Result<Listener> {
    Listener::bind(path).await
}

// ---- which daemon this is ----------------------------------------------------------------------------------------------

/// What a frontend finds the daemon by, and knows it by. Point 2 of the rule at the top.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Introduction {
    endpoint: String,
    key: [u8; 32],
    file: PathBuf,
}

static INTRODUCTION: std::sync::OnceLock<Introduction> = std::sync::OnceLock::new();

#[cfg_attr(not(windows), allow(dead_code))]
impl Introduction {
    /// Writes `ipc.json`. After the pipe is made: whoever reads the file finds the pipe there.
    pub fn write(data_dir: &Path, endpoint: &Path) -> Result<Self> {
        use std::io::Write;
        let new = Self { endpoint: endpoint.to_string_lossy().into_owned(), key: rand::random(), file: data_dir.join("ipc.json") };
        let part = new.file.with_extension("json.part");
        let mut file = crate::secure::create_private_file(&part)?;
        write!(file, "{}", serde_json::json!({ "version": 1, "endpoint": new.endpoint, "key": hex(&new.key) }))?;
        drop(file);
        std::fs::rename(&part, &new.file)?;
        Ok(new)
    }

    fn proof(&self, nonce: &str) -> String {
        use hmac012::Mac;
        let mut mac = <hmac012::Hmac<sha2::Sha256> as Mac>::new_from_slice(&self.key).expect("any length of key will do");
        mac.update(format!("nobilis ipc v1\n{}\n{nonce}", self.endpoint).as_bytes());
        hex(&mac.finalize().into_bytes())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lets frontends find this daemon, and know it. On Windows only: a socket's folder does both.
pub fn introduce(data_dir: &Path, endpoint: &Path) -> Result<()> {
    #[cfg(windows)]
    let _ = INTRODUCTION.set(Introduction::write(data_dir, endpoint)?);
    #[cfg(not(windows))]
    let _ = (data_dir, endpoint);
    Ok(())
}

/// Takes the file away when the daemon ends.
pub fn part() {
    if let Some(introduction) = INTRODUCTION.get() {
        let _ = std::fs::remove_file(&introduction.file);
    }
}

/// Answers `proveOwner`.
pub fn prove(nonce: &str) -> Result<serde_json::Value> {
    anyhow::ensure!((32..=128).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_hexdigit()), "the nonce is 32 to 128 hex digits");
    let introduction = INTRODUCTION.get().ok_or_else(|| anyhow::anyhow!("on this system the socket's folder says whose daemon this is"))?;
    Ok(serde_json::json!({ "proof": introduction.proof(nonce) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_is_known_by_the_key_in_its_own_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        let first = Introduction::write(dir.path(), Path::new(r"\\.\pipe\nobilis-S-1-5-21-1-x")).unwrap();
        let said: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.path().join("ipc.json")).unwrap()).unwrap();
        assert_eq!((&said["version"], &said["endpoint"], &said["key"]), (&1.into(), &r"\\.\pipe\nobilis-S-1-5-21-1-x".into(), &hex(&first.key).into()));
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&first.file).unwrap()) & 0o777, 0o600);

        // Another start has another key, and one pipe's proof is no good for another.
        let nonce = "00".repeat(32);
        let next = Introduction::write(dir.path(), Path::new(&first.endpoint)).unwrap();
        assert_ne!(first.proof(&nonce), next.proof(&nonce));
        assert_ne!(first.proof(&nonce), Introduction { endpoint: "other".into(), key: first.key, file: PathBuf::new() }.proof(&nonce));

        // The same numbers as in moho's src/main/endpoint.test.ts.
        let known = Introduction { endpoint: r"\\.\pipe\nobilis-S-1-5-21-1-x".into(), key: [7; 32], file: PathBuf::new() };
        assert_eq!(known.proof(&nonce), "b484356d59d5a94e3c20cabf15ee000450e0be4dd2a0b8a1e14eb51432f4fa12");
        assert!(prove("not hex").is_err());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn the_pipe_is_this_users_and_its_name_can_be_taken_once() {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        let name = default_endpoint();
        assert!(name.to_string_lossy().starts_with(r"\\.\pipe\nobilis-S-1-5-"));
        assert_ne!(name, default_endpoint());
        let mut listener = listen(&name).await.unwrap();
        let taken = tokio::net::windows::named_pipe::ServerOptions::new().first_pipe_instance(true).create(&name).unwrap_err();
        assert_eq!(taken.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        // Every instance takes this user in, not only the first.
        for _ in 0..3 {
            let client = tokio::net::windows::named_pipe::ClientOptions::new().open(&name).unwrap();
            listener.accept().await.unwrap();
            drop(client);
        }
    }
}
