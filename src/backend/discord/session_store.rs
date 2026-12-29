//! A gateway session kept on disk, so a restart can pick it up instead of logging in afresh.
//!
//! Discord keeps a dropped session for a few minutes and replays what it missed to a client that resumes it; its own
//! client resumes only when the last heartbeat was acknowledged under three minutes ago, and logs in afresh otherwise.
//! A restart of moho is a dropped connection like any other, so it does the same - for which the session has to
//! survive the process: what to resume (`Position`), and what a resume does *not* send again, because Discord sends
//! READY and GUILD_CREATE only to a fresh login (`State`). The state is replayed through the very code that handles
//! them live, so a resumed start ends up with the same friends, servers, mutes and plan as a fresh one.
//!
//! Two files per account, because the position changes every heartbeat and the state hardly ever.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;

/// How old the last acknowledged heartbeat may be for a session to be worth resuming. Discord's client uses three
/// minutes; a little under, since connecting takes time and a refused resume costs a fresh login.
pub const FRESH_FOR: i64 = 150;

/// Past this the state is not kept (and so nothing is resumed): a few huge servers are not worth a file that size
/// rewritten on every change.
const MAX_STATE_BYTES: usize = 24 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone)]
pub struct Position {
    pub user_id: String,
    /// Which token this session belongs to, as a hash - the token itself is not written here.
    pub token: String,
    pub session_id: String,
    pub url: String,
    pub seq: u64,
    /// When a heartbeat was last acknowledged, Unix seconds.
    pub acked_at: i64,
}

#[derive(Serialize, Deserialize, Default)]
pub struct State {
    pub session_id: String,
    /// READY's payload, with the direct messages found over REST added as `moho_dms`.
    pub ready: Value,
    /// Each server's GUILD_CREATE payload, by id.
    pub guilds: HashMap<String, Value>,
}

/// One account's session files, and what is known of them in memory.
#[derive(Default)]
pub struct SessionFile {
    /// Where the files go; the daemon's data directory unless a test says otherwise.
    root: Option<PathBuf>,
    account: String,
    user_id: String,
    token: String,
    position: Option<Position>,
    state: Option<State>,
    state_dirty: bool,
}

pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().take(12).map(|b| format!("{b:02x}")).collect()
}

fn default_dir() -> PathBuf {
    crate::default_data_dir().join("discord-sessions")
}

/// Whether a saved position can still be resumed at `now`, by this token.
pub fn resumable(position: &Position, user_id: &str, token: &str, now: i64) -> bool {
    position.user_id == user_id && position.token == token_hash(token) && now - position.acked_at < FRESH_FOR && position.acked_at <= now + 5
}

impl SessionFile {
    fn dir(&self) -> PathBuf {
        self.root.clone().unwrap_or_else(default_dir)
    }

    fn path(&self, what: &str) -> PathBuf {
        let safe: String = self.account.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        self.dir().join(format!("{safe}.{what}.json"))
    }

    pub fn new(account: &str, user_id: &str, token: &str) -> Self {
        SessionFile { account: account.to_string(), user_id: user_id.to_string(), token: token_hash(token), ..Default::default() }
    }

    /// The saved session as READY and GUILD_CREATE dispatches in the order they were first received, with the
    /// position to resume from; `None` when there is nothing fresh enough to resume.
    pub fn load(&mut self, token: &str, now: i64) -> Option<(Position, Vec<Value>)> {
        let position: Position = serde_json::from_slice(&read(&self.path("pos"))?).ok()?;
        if !resumable(&position, &self.user_id, token, now) {
            return None;
        }
        let state: State = serde_json::from_slice(&read(&self.path("state"))?).ok()?;
        if state.session_id != position.session_id || state.ready.is_null() {
            return None;
        }
        let mut replay = vec![dispatch("READY", position.seq, state.ready.clone())];
        replay.extend(state.guilds.values().map(|g| dispatch("GUILD_CREATE", position.seq, g.clone())));
        self.position = Some(position.clone());
        self.state = Some(state);
        Some((position, replay))
    }

    /// A fresh READY: a new session, with nothing of the last one worth keeping.
    pub fn ready(&mut self, session_id: &str, url: &str, seq: u64, ready: Value) {
        self.position = Some(Position {
            user_id: self.user_id.clone(),
            token: self.token.clone(),
            session_id: session_id.to_string(),
            url: url.to_string(),
            seq,
            acked_at: chrono::Utc::now().timestamp(),
        });
        self.state = Some(State { session_id: session_id.to_string(), ready, guilds: HashMap::new() });
        self.state_dirty = true;
    }

    /// The direct messages listed over REST at READY, kept with it: a resume does not list them again.
    pub fn dms(&mut self, list: Vec<Value>) {
        if let Some(state) = self.state.as_mut() {
            state.ready["moho_dms"] = Value::Array(list);
            self.state_dirty = true;
        }
    }

    /// The order and folders of the servers after a change to them, kept with READY: a resume does not say them again.
    pub fn folders(&mut self, list: Vec<Value>) {
        if let Some(state) = self.state.as_mut() {
            state.ready[super::folders::KEPT] = Value::Array(list);
            self.state_dirty = true;
        }
    }

    pub fn guild(&mut self, id: &str, payload: &Value) {
        if let Some(state) = self.state.as_mut() {
            state.guilds.insert(id.to_string(), payload.clone());
            self.state_dirty = true;
        }
    }

    pub fn guild_gone(&mut self, id: &str) {
        if let Some(state) = self.state.as_mut() {
            if state.guilds.remove(id).is_some() {
                self.state_dirty = true;
            }
        }
    }

    /// Keeps a mid-session `CHANNEL_CREATE` / `CHANNEL_UPDATE` in the saved
    /// guild snapshot so a resumed restart does not drop channels created
    /// before the restart.
    pub fn channel_upsert(&mut self, guild_id: &str, channel: &Value) {
        let Some(state) = self.state.as_mut() else { return };
        if let Some(g) = state.guilds.get_mut(guild_id) {
            super::guilds::upsert_guild_channel(g, channel.clone());
            self.state_dirty = true;
            return;
        }
        if let Some(guilds) = state.ready["guilds"].as_array_mut() {
            if let Some(g) = guilds.iter_mut().find(|g| g["id"].as_str() == Some(guild_id)) {
                super::guilds::upsert_guild_channel(g, channel.clone());
                self.state_dirty = true;
            }
        }
    }

    /// Drops a deleted channel from the saved guild snapshot so a resumed
    /// restart does not resurrect it.
    pub fn channel_remove(&mut self, guild_id: &str, channel_id: &str) {
        let Some(state) = self.state.as_mut() else { return };
        if let Some(g) = state.guilds.get_mut(guild_id) {
            if super::guilds::remove_guild_channel(g, channel_id) {
                self.state_dirty = true;
            }
            return;
        }
        if let Some(guilds) = state.ready["guilds"].as_array_mut() {
            if let Some(g) = guilds.iter_mut().find(|g| g["id"].as_str() == Some(guild_id)) {
                if super::guilds::remove_guild_channel(g, channel_id) {
                    self.state_dirty = true;
                }
            }
        }
    }

    /// Merges a freshly-fetched guild snapshot (channels, roles, own member)
    /// into the saved session so a resumed restart does not replay stale
    /// permissions or resurrect channels that were hidden.
    pub fn guild_sync(&mut self, guild_id: &str, refreshed: &Value) {
        let Some(state) = self.state.as_mut() else { return };
        if let Some(g) = state.guilds.get_mut(guild_id) {
            super::guilds::merge_guild_snapshot(g, refreshed);
            self.state_dirty = true;
            return;
        }
        if let Some(guilds) = state.ready["guilds"].as_array_mut() {
            if let Some(g) = guilds.iter_mut().find(|g| g["id"].as_str() == Some(guild_id)) {
                super::guilds::merge_guild_snapshot(g, refreshed);
                self.state_dirty = true;
            }
        }
    }

    /// A heartbeat was acknowledged: the session is alive as of now, and has seen events up to `seq`.
    pub fn acked(&mut self, seq: u64) {
        let Some(position) = self.position.as_mut() else { return };
        position.seq = seq;
        position.acked_at = chrono::Utc::now().timestamp();
        self.write();
    }

    /// The session is gone (refused, or ended by Discord): nothing is left to resume.
    pub fn clear(&mut self) {
        self.position = None;
        self.state = None;
        self.state_dirty = false;
        let _ = crate::atrest::wipe(&self.path("pos"));
        let _ = crate::atrest::wipe(&self.path("state"));
    }

    fn write(&mut self) {
        let (Some(position), Some(state)) = (self.position.as_ref(), self.state.as_ref()) else { return };
        let _ = std::fs::create_dir_all(self.dir());
        if self.state_dirty {
            match serde_json::to_string(state) {
                Ok(text) if text.len() <= MAX_STATE_BYTES => {
                    if write_sealed(&self.path("state"), &text) {
                        self.state_dirty = false;
                    }
                }
                _ => {
                    // Too big to keep: this session cannot be resumed after a restart, which is the cost of that
                    // many servers.
                    let _ = std::fs::remove_file(self.path("pos"));
                    self.position = None;
                    self.state = None;
                    return;
                }
            }
        }
        if let Ok(text) = serde_json::to_string(position) {
            write_sealed(&self.path("pos"), &text);
        }
    }
}

/// Removes whatever is kept for an account that has been taken away.
pub fn forget(account: &str) {
    let mut file = SessionFile { account: account.to_string(), ..Default::default() };
    file.clear();
}

fn dispatch(kind: &str, seq: u64, d: Value) -> Value {
    serde_json::json!({ "op": 0, "t": kind, "s": seq, "d": d, "moho_replay": true })
}

/// What a file here holds. Sealed since #372; one an older version left is read, and sealed as it is.
///
/// `None` for anything that does not open, a file replaced by an unsealed one included: this is a shortcut past a
/// login, and the login is always there.
fn read(path: &std::path::Path) -> Option<Vec<u8>> {
    match crate::vault::read(path, crate::vault::label::DISCORD_SESSION) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::info!("discord: the saved session is not used, logging in afresh: {e:#}");
            None
        }
    }
}

/// Sealed, written to a temporary file and renamed, so a restart in the middle of it never reads half a file: the
/// session is as good as a token for as long as it lives, and READY names everybody the account knows.
fn write_sealed(path: &std::path::Path, text: &str) -> bool {
    match crate::vault::write(path, crate::vault::label::DISCORD_SESSION, text.as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!("discord: the session was not kept for a restart: {e:#}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A directory of its own, gone when the test is.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nobilis-session-store-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Scratch(dir)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn in_dir(dir: &std::path::Path) -> SessionFile {
        SessionFile { root: Some(dir.to_path_buf()), ..SessionFile::new("discord:7", "7", "tok") }
    }

    #[test]
    fn a_change_to_the_folders_is_in_the_ready_that_is_replayed() {
        let dir = Scratch::new("folders");
        let mut first = in_dir(dir.path());
        first.ready("s", "wss://x", 3, json!({ "session_id": "s", "user_settings_proto": "" }));
        first.folders(vec![json!({ "guild_ids": ["1", "2"], "id": 5, "name": "Games" })]);
        first.acked(4);
        let (_, replay) = in_dir(dir.path()).load("tok", chrono::Utc::now().timestamp()).expect("fresh enough");
        assert_eq!(replay[0]["d"][crate::backend::discord::folders::KEPT][0]["name"], "Games");

        // Replayed, it is the change that is read, and not what READY said before it.
        let state = crate::backend::kick::testkit::simulated_daemon("discord-folders-replay");
        crate::backend::discord::folders::note_ready(&state, "discord:7", &replay[0]["d"]);
        assert_eq!(state.runtime.rail_folders("discord:7")[0]["members"], json!(["discord:7|guild:1", "discord:7|guild:2"]));
    }

    #[test]
    fn a_saved_session_comes_back_as_the_dispatches_it_was_made_of() {
        let dir = Scratch::new("comes_back");
        let mut first = in_dir(dir.path());
        first.ready("s", "wss://x", 3, json!({ "session_id": "s", "guilds": [] }));
        first.dms(vec![json!({ "id": "9" })]);
        first.guild("g1", &json!({ "id": "g1" }));
        first.acked(42);

        let (position, replay) = in_dir(dir.path()).load("tok", chrono::Utc::now().timestamp()).expect("fresh enough");
        assert_eq!((position.session_id.as_str(), position.seq), ("s", 42));
        // READY first, then the servers, each marked as saved and numbered where the session had got to.
        assert_eq!(replay[0]["t"], "READY");
        assert_eq!(replay[0]["d"]["moho_dms"][0]["id"], "9");
        assert_eq!(replay[1]["t"], "GUILD_CREATE");
        assert!(replay.iter().all(|m| m["s"] == 42 && m["moho_replay"] == true));
    }

    /// D7. The first half is what 1.7.1 wrote.
    #[test]
    fn an_old_plain_session_still_resumes_and_is_sealed_from_then_on() {
        let dir = Scratch::new("sealed");
        std::fs::create_dir_all(dir.path()).unwrap();
        let file = in_dir(dir.path());
        let now = chrono::Utc::now().timestamp();
        let state = json!({ "session_id": "s", "ready": { "session_id": "s", "relationships": ["Friend Name"] }, "guilds": {} });
        std::fs::write(file.path("pos"), json!({ "user_id": "7", "token": token_hash("tok"), "session_id": "s", "url": "wss://x", "seq": 3, "acked_at": now }).to_string()).unwrap();
        std::fs::write(file.path("state"), state.to_string()).unwrap();

        let mut resumed = in_dir(dir.path());
        assert!(resumed.load("tok", now).is_some(), "an update changes nothing for a session that was there");
        resumed.guild("g", &json!({ "id": "g", "name": "Server Name" }));
        resumed.acked(9);
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(crate::vault::is_sealed(&bytes));
            for private in ["Friend Name", "Server Name", "wss://x"] {
                assert!(!bytes.windows(private.len()).any(|w| w == private.as_bytes()));
            }
        }
        assert_eq!(in_dir(dir.path()).load("tok", now).unwrap().1.len(), 2);

        // And plaintext put back over it is not taken: the account logs in instead (D8).
        std::fs::write(in_dir(dir.path()).path("state"), state.to_string()).unwrap();
        assert!(in_dir(dir.path()).load("tok", now).is_none());
    }

    #[test]
    fn a_session_cleared_or_of_another_token_is_not_resumed() {
        let dir = Scratch::new("cleared");
        let mut file = in_dir(dir.path());
        file.ready("s", "wss://x", 1, json!({}));
        file.acked(2);
        let now = chrono::Utc::now().timestamp();
        assert!(in_dir(dir.path()).load("other", now).is_none());
        file.clear();
        assert!(in_dir(dir.path()).load("tok", now).is_none());
    }

    #[test]
    fn a_session_that_was_never_acknowledged_is_not_saved() {
        let dir = Scratch::new("never_acked");
        let mut file = in_dir(dir.path());
        file.ready("s", "wss://x", 1, json!({}));
        assert!(in_dir(dir.path()).load("tok", chrono::Utc::now().timestamp()).is_none());
    }

    fn pos(acked_at: i64) -> Position {
        Position { user_id: "7".into(), token: token_hash("tok"), session_id: "s".into(), url: "wss://x".into(), seq: 3, acked_at }
    }

    #[test]
    fn a_session_is_resumed_only_while_its_last_ack_is_fresh() {
        assert!(resumable(&pos(1000), "7", "tok", 1000 + FRESH_FOR - 1));
        assert!(!resumable(&pos(1000), "7", "tok", 1000 + FRESH_FOR));
        assert!(!resumable(&pos(1000), "7", "tok", 1000 + 3600));
    }

    #[test]
    fn a_session_belongs_to_one_account_and_one_token() {
        assert!(!resumable(&pos(1000), "8", "tok", 1010));
        assert!(!resumable(&pos(1000), "7", "other", 1010));
        // A clock set back is not a fresh session.
        assert!(!resumable(&pos(5000), "7", "tok", 1000));
    }

    #[test]
    fn the_token_itself_is_not_what_is_written() {
        assert!(!token_hash("tok").contains("tok"));
        assert_eq!(token_hash("tok"), token_hash("tok"));
        assert_ne!(token_hash("tok"), token_hash("tok2"));
    }

    #[test]
    fn mid_session_channel_changes_survive_a_resumed_restart() {
        let dir = Scratch::new("channel_changes");
        let mut first = in_dir(dir.path());
        first.ready(
            "s",
            "wss://x",
            3,
            json!({ "session_id": "s", "guilds": [{ "id": "g1", "channels": [{ "id": "v1", "type": 2, "name": "VC-1" }] }] }),
        );
        first.channel_upsert("g1", &json!({ "id": "v2", "type": 2, "name": "booting up GTA VI (on linux)" }));
        first.acked(10);

        let (_, replay) = in_dir(dir.path()).load("tok", chrono::Utc::now().timestamp()).expect("fresh");
        let chans = replay[0]["d"]["guilds"][0]["channels"].as_array().unwrap();
        assert_eq!(chans.len(), 2);
        assert_eq!(chans[1]["id"], "v2");

        first.channel_remove("g1", "v2");
        first.acked(11);
        let (_, replay) = in_dir(dir.path()).load("tok", chrono::Utc::now().timestamp()).expect("fresh");
        let chans = replay[0]["d"]["guilds"][0]["channels"].as_array().unwrap();
        assert_eq!(chans.len(), 1);
        assert_eq!(chans[0]["id"], "v1");
    }

    #[test]
    fn guild_sync_updates_saved_channels_roles_and_own_member() {
        let dir = Scratch::new("guild_sync");
        let mut first = in_dir(dir.path());
        first.ready(
            "s",
            "wss://x",
            3,
            json!({
                "session_id": "s",
                "guilds": [{
                    "id": "g1",
                    "name": "chasm server",
                    "channels": [
                        { "id": "c1", "type": 0, "name": "announcements" },
                        { "id": "c2", "type": 0, "name": "general" }
                    ],
                    "roles": [{ "id": "g1", "permissions": "1024" }],
                    "members": [{ "user": { "id": "7" }, "roles": ["r1"] }],
                    "voice_states": [{ "user_id": "9", "channel_id": "v1" }]
                }]
            }),
        );
        first.guild_sync(
            "g1",
            &json!({
                "id": "g1",
                "name": "chasm server",
                "channels": [
                    { "id": "c1", "type": 0, "name": "announcements" }
                ],
                "roles": [{ "id": "g1", "permissions": "0" }],
                "members": [{ "user": { "id": "7" }, "roles": [] }]
            }),
        );
        first.acked(12);

        let (_, replay) = in_dir(dir.path()).load("tok", chrono::Utc::now().timestamp()).expect("fresh");
        let guild = &replay[0]["d"]["guilds"][0];
        assert_eq!(guild["channels"].as_array().unwrap().len(), 1);
        assert_eq!(guild["channels"][0]["id"], "c1");
        assert_eq!(guild["roles"][0]["permissions"], "0");
        assert_eq!(guild["members"][0]["roles"], json!([]));
        // Gateway-only fields not returned by REST are preserved.
        assert_eq!(guild["voice_states"][0]["user_id"], "9");
    }
}
