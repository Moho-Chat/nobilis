//! The connection everything else hangs off.
//!
//! One websocket per account, carrying every event Discord has for it: the
//! initial READY with the whole account's shape, then dispatches for as long
//! as it stays up. This module owns the socket, the heartbeat, the resume,
//! and the dispatch table that decides what each event means.

use crate::net::body::Bounded as _;
use super::*;

pub(super) const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json&compress=zlib-stream";

/// The same address asking for the stream compressed, as Discord's web client and Dissent do: what a session was last
/// given to resume at (kept on disk) may not say so, and a gateway that is not asked to compress does not.
fn compressed(url: &str) -> String {
    if url.contains("compress=zlib-stream") {
        url.to_string()
    } else if url.contains('?') {
        format!("{url}&compress=zlib-stream")
    } else {
        format!("{url}?compress=zlib-stream")
    }
}

/// Discord's `zlib-stream`: every message is a piece of one zlib stream that lasts as long as the connection, each
/// ending in the four bytes of a sync flush (`00 00 FF FF`) - a message may arrive in several frames, and is whole when
/// the last of them ends so. Inflating needs the whole stream so far, not the frame alone.
pub(super) struct Inflater {
    inflate: flate2::Decompress,
    pending: Vec<u8>,
}

impl Inflater {
    const SYNC_FLUSH: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

    pub(super) fn new() -> Self {
        Inflater { inflate: flate2::Decompress::new(true), pending: Vec::new() }
    }

    /// Takes a frame; hands back the message it completes, if it does.
    pub(super) fn push(&mut self, frame: &[u8]) -> Result<Option<String>> {
        self.pending.extend_from_slice(frame);
        if !self.pending.ends_with(&Self::SYNC_FLUSH) {
            return Ok(None);
        }
        let input = std::mem::take(&mut self.pending);
        let mut out: Vec<u8> = Vec::with_capacity(input.len() * 4);
        let start = self.inflate.total_in();
        loop {
            let consumed = (self.inflate.total_in() - start) as usize;
            if out.capacity() == out.len() {
                out.reserve(input.len().max(4096));
            }
            let (before_in, before_out) = (self.inflate.total_in(), out.len());
            self.inflate.decompress_vec(&input[consumed..], &mut out, flate2::FlushDecompress::Sync).context("inflating the gateway's stream")?;
            let all_in = (self.inflate.total_in() - start) as usize >= input.len();
            // Done when everything given has been taken and the output stopped for want of input, not of room: while
            // the buffer is full there may be more to come out of what was taken.
            if all_in && out.len() < out.capacity() {
                break;
            }
            if self.inflate.total_in() == before_in && out.len() == before_out {
                bail!("the gateway's stream stopped making sense");
            }
        }
        Ok(Some(String::from_utf8(out).context("the gateway's message was not text")?))
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::heartbeat_message;

    #[test]
    fn a_heartbeat_says_how_far_the_connection_has_got() {
        assert_eq!(heartbeat_message(0), r#"{"d":null,"op":1}"#);
        assert_eq!(heartbeat_message(42), r#"{"d":42,"op":1}"#);
    }
}

#[cfg(test)]
mod inflate_tests {
    use super::*;

    /// A zlib stream the way Discord makes one: one compressor, each message flushed (sync) at its end.
    fn frames(messages: &[&str]) -> Vec<Vec<u8>> {
        let mut compress = flate2::Compress::new(flate2::Compression::default(), true);
        messages
            .iter()
            .map(|m| {
                let mut out = Vec::with_capacity(m.len() + 64);
                let start = compress.total_in();
                while ((compress.total_in() - start) as usize) < m.len() {
                    let done = (compress.total_in() - start) as usize;
                    compress.compress_vec(&m.as_bytes()[done..], &mut out, flate2::FlushCompress::None).unwrap();
                    if out.capacity() == out.len() {
                        out.reserve(64);
                    }
                }
                loop {
                    compress.compress_vec(&[], &mut out, flate2::FlushCompress::Sync).unwrap();
                    if out.ends_with(&Inflater::SYNC_FLUSH) {
                        break;
                    }
                    out.reserve(64);
                }
                out
            })
            .collect()
    }

    #[test]
    fn messages_of_one_stream_are_read_in_turn() {
        let big = format!(r#"{{"op":0,"t":"READY","d":{{"name":"{}"}}}}"#, "x".repeat(50_000));
        let sent = [r#"{"op":10,"d":{"heartbeat_interval":41250}}"#, big.as_str(), r#"{"op":11}"#];
        let mut inflater = Inflater::new();
        for (frame, want) in frames(&sent).iter().zip(sent) {
            assert_eq!(inflater.push(frame).unwrap().as_deref(), Some(want));
        }
    }

    #[test]
    fn a_message_in_two_frames_is_whole_when_the_second_arrives() {
        let sent = [r#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"hello hello hello hello"}}"#];
        let all = &frames(&sent)[0];
        let (first, second) = all.split_at(all.len() / 2);
        let mut inflater = Inflater::new();
        assert_eq!(inflater.push(first).unwrap(), None, "not yet");
        assert_eq!(inflater.push(second).unwrap().as_deref(), Some(sent[0]));
    }

    #[test]
    fn the_address_asks_for_the_stream_compressed_once() {
        assert_eq!(compressed("wss://x/?v=10&encoding=json"), "wss://x/?v=10&encoding=json&compress=zlib-stream");
        assert_eq!(compressed(GATEWAY_URL), GATEWAY_URL);
        assert_eq!(compressed("wss://x"), "wss://x?compress=zlib-stream");
    }
}

/// Discord's gateway close code for "the token in your IDENTIFY payload is
/// invalid/revoked" - documented at discord.com/developers/docs/topics/
/// opcodes-and-status-codes#gateway-close-event-codes, and confirmed live
/// against this project's own account going through exactly this (see
/// GatewayAuthFailed's doc comment). Distinct from op 9 "invalid session"
/// (a resumable-session issue mid-connection, already handled by the plain
/// reconnect-with-backoff path below) - this one means the *credential*
/// itself is dead, not just this particular session.
pub(super) const CLOSE_CODE_AUTH_FAILED: u16 = 4004;

/// Marker error so run_gateway_with_retry can tell "the token is
/// permanently dead" apart from every other (transient, worth retrying)
/// failure via a plain downcast, without run_gateway itself needing to
/// know anything about retry policy. Surfaced after this backend's own
/// account got deauthed mid-session (2026-08-20) with no clear signal
/// beyond the raw close frame - previously indistinguishable from any
/// other dropped connection, so the account just sat retrying the same
/// dead token forever, showing a generic "connecting".
#[derive(Debug)]
pub(super) struct GatewayAuthFailed;

impl std::fmt::Display for GatewayAuthFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Discord rejected this login (session revoked) - reconnect from the Accounts pane")
    }
}

impl std::error::Error for GatewayAuthFailed {}

/// Discord's close code for "you are sending to the gateway too fast": more
/// commands than it allows in a window, or too many logins close together.
pub(super) const CLOSE_CODE_RATE_LIMITED: u16 = 4008;

/// How long to stay away after being told so. Its window is a minute; trying
/// again in a couple of seconds, as any other dropped connection would, is
/// answered the same way and keeps the account in a loop of its own making.
const RATE_LIMITED_WAIT: Duration = Duration::from_secs(75);

/// The gateway closed the connection for being asked too often.
#[derive(Debug)]
pub(super) struct GatewayRateLimited;

impl std::fmt::Display for GatewayRateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Discord says this account is connecting or sending too often - waiting a little over a minute before trying again")
    }
}

impl std::error::Error for GatewayRateLimited {}

/// Close codes that say the session is gone and cannot be resumed: not authenticated, an invalid sequence number, a
/// session that timed out. The next connection logs in afresh.
const SESSION_LOST_CODES: [u16; 3] = [4003, 4007, 4009];

/// The gateway closed the connection and ended the session with it.
#[derive(Debug)]
pub(super) struct SessionLost(u16);

impl std::fmt::Display for SessionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the gateway ended the session (close code {})", self.0)
    }
}

impl std::error::Error for SessionLost {}

/// Discord's op 7: move to another server, resuming where this left off.
/// Its own type so the retry loop can tell it from a failure.
#[derive(Debug)]
pub(super) struct ReconnectRequested;

impl std::fmt::Display for ReconnectRequested {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "gateway requested a reconnect")
    }
}

impl std::error::Error for ReconnectRequested {}

pub(super) async fn next_json<S>(stream: &mut S) -> Result<Value>
where
    S: futures::Stream<Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    next_json_inflating(stream, None).await
}

/// `next_json` for a connection that was asked to compress its stream: binary frames are pieces of it.
pub(super) async fn next_json_inflating<S>(stream: &mut S, mut inflater: Option<&mut Inflater>) -> Result<Value>
where
    S: futures::Stream<Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match stream.next().await {
            Some(Ok(WsMessage::Text(text))) => return serde_json::from_str(&text).context("parsing gateway JSON"),
            Some(Ok(WsMessage::Binary(frame))) if inflater.is_some() => {
                if let Some(text) = inflater.as_mut().expect("checked").push(&frame)? {
                    return serde_json::from_str(&text).context("parsing gateway JSON");
                }
            }
            Some(Ok(WsMessage::Close(frame))) => {
                if frame.as_ref().is_some_and(|f| u16::from(f.code) == CLOSE_CODE_AUTH_FAILED) {
                    return Err(GatewayAuthFailed.into());
                }
                if frame.as_ref().is_some_and(|f| u16::from(f.code) == CLOSE_CODE_RATE_LIMITED) {
                    return Err(GatewayRateLimited.into());
                }
                if let Some(code) = frame.as_ref().map(|f| u16::from(f.code)).filter(|c| SESSION_LOST_CODES.contains(c)) {
                    return Err(SessionLost(code).into());
                }
                bail!("connection closed: {frame:?}")
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => bail!("websocket error: {e}"),
            None => bail!("connection ended unexpectedly"),
        }
    }
}

/// Spawns the background task that keeps a Discord account's gateway
/// connection alive - the real-time equivalent of backend::irc::spawn.
/// Called both right after a fresh QR login and, from main.rs, for every
/// saved Discord account on daemon startup.
pub fn spawn(state: AppState, config: DiscordAccountConfig) {
    let account_id = config.account_id();
    // What this account's requests are routed by: its id, and the token
    // every API request carries.
    let router = crate::net::route::router();
    router.mark(&account_id, config.use_tor);
    router.mark(&config.token, config.use_tor);
    let any = state.accounts.all_discord().iter().any(|a| a.use_tor) || config.use_tor;
    router.mark(super::http::SHARED_KEY, any);
    // Guarantee at most one live gateway session per account - the same
    // guard backend::irc::spawn() needed (see Runtime::reset_connection's
    // doc comment): without this, a stale/zombie session left over from an
    // earlier connect (one whose socket silently died without the read
    // loop ever erroring - confirmed live: an account that still showed
    // "connected" kept a channel_map from hours earlier and simply stopped
    // receiving *any* live gateway dispatches for it) could sit alongside
    // a fresh one, or an old task's eventual cleanup could stomp a newer
    // connection's state. A no-op for the common case (nothing to reset).
    // Also what makes disconnect()/removeAccount reliably stop the retry
    // loop below - it works by aborting this same task_handle, regardless
    // of whether that loop is mid-connection or mid-backoff-sleep.
    state.runtime.reset_connection(&account_id);
    let join_handle = tokio::spawn({
        let account_id = account_id.clone();
        let state = state.clone();
        async move {
            run_gateway_with_retry(&state, &config, &account_id).await;
            state.runtime.remove_task_handle(&account_id);
        }
    });
    state.runtime.insert_task_handle(&account_id, join_handle.abort_handle());
}

pub(super) const RECONNECT_INITIAL_DELAY: Duration = Duration::from_secs(4);

pub(super) const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(60);

/// Target time for one full background sweep across every guild's channel list,
/// catching any channel or permission change whose gateway event was missed or
/// replayed stale across a resumed restart.
pub(super) const CHANNEL_POLL_SWEEP: Duration = Duration::from_secs(5 * 60);

/// Never poll more than one guild every five seconds during background sweeps,
/// keeping REST traffic gentle even for accounts in many servers.
pub(super) const CHANNEL_POLL_MIN_GAP: Duration = Duration::from_secs(5);

/// Poll at least one guild per minute even for accounts in very few servers.
pub(super) const CHANNEL_POLL_MAX_GAP: Duration = Duration::from_secs(60);

/// Short per-guild pacing right after a resumed session (`RESUMED`), so a
/// restart that replayed a cached guild snapshot catches up with current
/// server channels and permissions within seconds.
pub(super) const RESUME_POLL_GAP: Duration = Duration::from_secs(2);

/// Schedules round-robin guild channel-list polls on the gateway loop.
#[derive(Default)]
pub(super) struct GuildPoller {
    queue: std::collections::VecDeque<String>,
    fast_remaining: usize,
}

impl GuildPoller {
    pub(super) fn schedule_resume_sweep(&mut self, guild_ids: impl IntoIterator<Item = String>) {
        let mut ids: Vec<String> = guild_ids.into_iter().collect();
        ids.sort();
        self.fast_remaining = ids.len();
        self.queue = ids.into();
    }

    pub(super) fn next_delay(&self, guild_count: usize) -> Duration {
        if self.fast_remaining > 0 {
            return RESUME_POLL_GAP;
        }
        if guild_count == 0 {
            return CHANNEL_POLL_MAX_GAP;
        }
        (CHANNEL_POLL_SWEEP / (guild_count as u32)).clamp(CHANNEL_POLL_MIN_GAP, CHANNEL_POLL_MAX_GAP)
    }

    pub(super) fn next_guild(&mut self, known_guilds: &HashMap<String, Value>) -> Option<String> {
        while let Some(id) = self.queue.pop_front() {
            if self.fast_remaining > 0 {
                self.fast_remaining -= 1;
            }
            if known_guilds.contains_key(&id) {
                return Some(id);
            }
        }
        if known_guilds.is_empty() {
            return None;
        }
        let mut ids: Vec<String> = known_guilds.keys().cloned().collect();
        ids.sort();
        self.queue = ids.into();
        self.queue.pop_front()
    }
}

/// Keeps re-establishing the gateway connection for as long as this task
/// lives - a fresh attempt (after a backoff wait, past the first) on every
/// disconnect: a network blip, Discord requesting a reconnect (op 7), an
/// invalidated session (op 9), or a detected-zombie connection (missed
/// heartbeat ack - see run_gateway). No "give up permanently" case for an
/// ordinary transient failure - it just keeps failing visibly (the account
/// shows "connecting" with the last error as detail) rather than settling
/// into a silent, permanently-stuck state, matching what a real Discord
/// client does.
///
/// The one deliberate exception is GatewayAuthFailed (gateway close code
/// 4004 - the token itself is dead, not just this session): retrying with
/// the exact same credential can never succeed, so this loop stops and
/// leaves the account in ConnState::AuthFailed instead of retrying forever
/// against a token that will keep getting rejected. The only way out is a
/// fresh login (spawn() gets called again from there, replacing this task) -
/// see accounts.rs's add_discord doc comment for why that upserts the
/// same account id (same buffers/scrollback) rather than creating a new one.
///
/// Otherwise only stops when this task itself is aborted from outside: an
/// explicit disconnect, account removal, or a newer spawn() superseding it
/// via reset_connection().
/// What survives a dropped gateway connection.
///
/// Two things live here for the same reason. Discord can *resume* a session
/// rather than starting a new one, which replays what was missed instead of
/// re-sending the whole account - but a resumed connection sends no READY
/// and no GUILD_CREATE, so the channel and guild maps those normally build
/// have to come across too or every message would arrive for a channel this
/// connection has never heard of.
#[derive(Default)]
pub(super) struct GatewaySession {
    resume: Option<Resume>,
    /// channel_id -> (buffer name, buffer kind).
    channel_map: HashMap<String, (String, String)>,
    /// Each guild's payload as GUILD_CREATE delivered it.
    guild_context: HashMap<String, Value>,
    /// The session as kept on disk, for a restart to resume.
    persist: super::session_store::SessionFile,
    /// What a resumed session is not sent again - READY and the GUILD_CREATEs saved from the last run - to be handled
    /// as though they had just arrived, before anything is read from the socket.
    pending: std::collections::VecDeque<Value>,
    /// The guilds above came from disk, saved by the last run, and have not
    /// been read afresh since. Only then is a resume followed by a sweep of
    /// every guild: within one run the maps are kept current by the events
    /// themselves, and sweeping after every reconnect is many requests each
    /// time for nothing.
    snapshot_from_disk: bool,
}

/// Enough to pick a session back up: what it was called, where to reconnect,
/// and how far through its event stream we got.
pub(super) struct Resume {
    session_id: String,
    url: String,
    seq: u64,
}

/// A heartbeat: its data is the number of the last dispatch received, and null before there has been one.
pub(super) fn heartbeat_message(seq: u64) -> String {
    json!({ "op": 1, "d": if seq == 0 { Value::Null } else { Value::from(seq) } }).to_string()
}

/// The gateway capabilities this client declares in IDENTIFY, as a user client does (Dissent's `ningen` sends the same
/// six of the seven it knows): notes fetched lazily, read states and guild settings in their versioned form, user
/// objects deduplicated, guild experiments as populations, and read states for things that are not channels. Each
/// changes only the shape of a field READY carries and this client either ignores (`read_state`, notes, experiments),
/// reads in both shapes (`user_guild_settings`, see `mutes::note_settings`) or has put back (the deduplicated users,
/// see `ready_shape`).
///
/// Not declared: PRIORITIZED_READY_PAYLOAD (32). It splits what READY carries in two, the second part (presences, the
/// rest of each guild's members, who is in which voice channel) arriving as READY_SUPPLEMENTAL after the guilds are
/// registered, and every one of those is read at the moment of registering here. It buys the client a faster first
/// event; the identity it adds is the one bit.
pub(super) const CAPABILITIES: u32 = (1 << 0) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 6) | (1 << 7);

/// What IDENTIFY says this client is: moho, on Linux, in this machine's language.
fn identify_properties() -> Value {
    let mut properties = json!({ "os": "linux", "browser": "nobilis", "device": "nobilis" });
    if let Some(locale) = super::install_headers::locale() {
        properties["system_locale"] = Value::from(locale);
    }
    properties
}

/// Conversations asked about this run, found or not: one that Discord will not describe is not asked about again for
/// every message in it.
static ASKED_ABOUT: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);

/// Looks up a direct message that READY did not list - the one request it costs is made when somebody speaks in it,
/// which is the moment it matters - and registers it like any other.
async fn unknown_dm(state: &AppState, config: &DiscordAccountConfig, channel_id: &str, channel_map: &mut HashMap<String, (String, String)>) {
    let first = ASKED_ABOUT.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(format!("{}:{channel_id}", config.user_id));
    if !first {
        return;
    }
    let resp = http_client_for(&config.token).get(format!("{API_BASE}/channels/{channel_id}")).header("Authorization", &config.token).send_paced().await;
    let Ok(resp) = resp else { return };
    if !resp.status().is_success() {
        return;
    }
    let Ok(channel) = resp.read_json::<Value>().await else { return };
    // 1 is a direct message and 3 a group.
    if matches!(channel["type"].as_i64(), Some(1) | Some(3)) {
        register_dm_channel(state, &config.account_id(), &channel, channel_map, &HashMap::new());
    }
}

pub(super) async fn run_gateway_with_retry(state: &AppState, config: &DiscordAccountConfig, account_id: &str) {
    let mut delay = RECONNECT_INITIAL_DELAY;
    let mut session = GatewaySession {
        persist: super::session_store::SessionFile::new(account_id, &config.user_id, &config.token),
        ..Default::default()
    };
    // A restart within a few minutes of the last session picks it up, as Discord's own client does, rather than
    // logging in afresh: see session_store.
    if let Some((position, replay)) = session.persist.load(&config.token, chrono::Utc::now().timestamp()) {
        tracing::info!("discord[{account_id}]: resuming the session from before the restart");
        session.resume = Some(Resume { session_id: position.session_id, url: position.url, seq: position.seq });
        session.pending = replay.into();
        session.snapshot_from_disk = true;
    }
    // A login Discord has already refused is not tried again: the person signs in afresh, which is a new token.
    if token_is_halted(&config.token) {
        state.runtime.set_conn_state(state, account_id, ConnState::AuthFailed, Some("Discord has refused this account's login - sign in again from Accounts"));
        return;
    }
    state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
    loop {
        // A connection that will log in afresh (not pick a session back up) is counted, and held when the account has
        // made too many lately: see identify_budget.
        if session.resume.is_none() {
            hold_for_login_budget(state, account_id).await;
        }
        let result = std::panic::AssertUnwindSafe(run_gateway(state, config, &mut session)).catch_unwind().await;
        let requested_reconnect =
            matches!(&result, Ok(Err(e)) if e.downcast_ref::<ReconnectRequested>().is_some());
        let rate_limited = matches!(&result, Ok(Err(e)) if e.downcast_ref::<GatewayRateLimited>().is_some());
        // A session Discord has ended is not resumed, here or after a restart: the next connection is a login.
        if matches!(&result, Ok(Err(e)) if e.downcast_ref::<SessionLost>().is_some()) {
            session.resume = None;
            session.persist.clear();
            session.pending.clear();
            session.channel_map.clear();
            session.guild_context.clear();
        }
        let detail = match result {
            Ok(Ok(())) => "gateway session ended".to_string(),
            Ok(Err(e)) => {
                if e.downcast_ref::<GatewayAuthFailed>().is_some() {
                    tracing::warn!("discord[{account_id}]: {e} - giving up, needs a fresh login");
                    // Every other request with it stops too: see http::Safety.
                    halt_token(&config.token);
                    state.runtime.set_conn_state(state, account_id, ConnState::AuthFailed, Some(&e.to_string()));
                    return;
                }
                tracing::warn!("discord[{account_id}]: {e}");
                e.to_string()
            }
            Err(_) => {
                tracing::error!("discord[{account_id}]: connection task panicked");
                "internal error (see nobilis logs)".to_string()
            }
        };
        let wait = state.runtime.next_retry_delay(account_id, &mut delay, RECONNECT_INITIAL_DELAY, RECONNECT_MAX_DELAY);
        // Told to slow down: not before the window it speaks of is over.
        let wait = if rate_limited { wait.max(RATE_LIMITED_WAIT) } else { wait };
        // Discord asking for a reconnect (op 7) is routine - it does it to
        // every client every hour or so, to move it between servers - and
        // asks that it be done at once, picking the session up where it
        // left off. A session that was working goes straight back without
        // passing through "connecting": nothing has gone wrong to show. If
        // the resume is refused, the next time round is an ordinary failure.
        if requested_reconnect && wait == RECONNECT_INITIAL_DELAY && session.resume.is_some() {
            continue;
        }
        // set_conn_state() first (in case run_gateway got as far as
        // Connected before dying, which report_retry() alone can't correct -
        // it only ever re-stamps an *already*-"connecting" state).
        state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
        state.runtime.report_retry(state, account_id, &detail, wait);
        tokio::time::sleep(wait).await;
    }
}

/// Waits until the account may make a fresh login, saying in the window why it is waiting. The person may let it
/// through sooner ("Connect anyway"); that login is still counted.
async fn hold_for_login_budget(state: &AppState, account_id: &str) {
    loop {
        match super::identify_budget::ask(account_id) {
            Ok(()) => return,
            Err(wait) => {
                let detail = super::identify_budget::explain(wait);
                tracing::warn!("discord[{account_id}]: {detail}");
                state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
                state.runtime.report_retry(state, account_id, &detail, Duration::from_secs(wait.max(1) as u64));
                let pass = super::identify_budget::begin_hold(account_id);
                let let_through = tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(wait.max(1) as u64)) => false,
                    _ = pass.notified() => true,
                };
                super::identify_budget::end_hold(account_id);
                if let_through {
                    tracing::warn!("discord[{account_id}]: connecting past the login limit, as asked");
                    super::identify_budget::record(account_id);
                    return;
                }
            }
        }
    }
}

pub(super) async fn run_gateway(state: &AppState, config: &DiscordAccountConfig, session: &mut GatewaySession) -> Result<()> {
    // Disjoint borrows, so the resume state can be updated while the maps
    // are being passed around mutably.
    let GatewaySession { resume, channel_map, guild_context, persist, pending, snapshot_from_disk } = session;
    // Discord asks that a resume go to the url it handed out with the
    // session rather than to the front door.
    let connect_url = compressed(&resume.as_ref().map(|r| r.url.clone()).unwrap_or_else(|| GATEWAY_URL.to_string()));
    // One stream for the whole connection, and a new one for the next: the compressor at the far end starts afresh.
    let mut inflater = Inflater::new();
    let (ws, _resp) = tokio::time::timeout(CONNECT_TIMEOUT, crate::net::route::websocket(&config.token, connect_url.as_str()))
        .await
        .map_err(|_| anyhow!("timed out connecting to Discord's gateway"))?
        .context("connecting to Discord's gateway")?;
    let (sink, mut stream) = ws.split();

    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let forwarder = tokio::spawn(async move {
        let mut sink = sink;
        while let Some(text) = out_rx.recv().await {
            if sink.send(WsMessage::Text(text)).await.is_err() {
                break;
            }
        }
    });
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _forwarder_guard = AbortOnDrop(forwarder);

    let hello = next_json_inflating(&mut stream, Some(&mut inflater)).await.context("waiting for gateway hello")?;
    let heartbeat_interval = hello["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250).max(1);

    // Discord's own documented client contract: if an ack (op 11) hasn't
    // arrived by the time the next heartbeat is due, the connection is
    // "zombied" and must be dropped and re-established, not just
    // heartbeat-retried forever - the read loop's own next_json().await
    // would otherwise wait on a socket that looks alive (never errors,
    // never closes) but has simply stopped receiving anything at all, the
    // exact "shows connected, never gets another message" failure this
    // whole retry mechanism exists to catch. ack_pending starts true so
    // the very first tick (before any heartbeat has been sent) can't
    // false-positive as a missed ack.
    let ack_pending = Arc::new(AtomicBool::new(false));
    let stale_notify = Arc::new(Notify::new());
    // The number of the last dispatch received, which a heartbeat says: it tells Discord how far this connection has
    // got, as it does for every client. (A resume starts from where the saved session had got to.)
    let last_seq = Arc::new(std::sync::atomic::AtomicU64::new(resume.as_ref().map(|r| r.seq).unwrap_or(0)));
    let hb_seq = last_seq.clone();
    let hb_tx = out_tx.clone();
    let hb_ack_pending = ack_pending.clone();
    let hb_stale_notify = stale_notify.clone();
    let heartbeat_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(rand::random::<u64>() % heartbeat_interval)).await;
        let mut ticker = tokio::time::interval(Duration::from_millis(heartbeat_interval));
        loop {
            ticker.tick().await;
            if hb_ack_pending.swap(true, Ordering::SeqCst) {
                hb_stale_notify.notify_one();
                break;
            }
            if hb_tx.send(heartbeat_message(hb_seq.load(Ordering::SeqCst))).is_err() {
                break;
            }
        }
    });
    let _heartbeat_guard = AbortOnDrop(heartbeat_task);

    // Deliberately minimal - no "intents" field (that's a bot-gateway-only
    // concept; a user token gets everything its own account can see
    // regardless), matching what working self-bot clients send.
    // Exposed so setAccountStatus can push a presence update onto this
    // connection rather than waiting for a reconnect to carry it.
    let account_id = config.account_id();
    // A connection starts with no subscriptions.
    super::presence::forget_member_subscriptions(&account_id);
    state.runtime.set_discord_gateway_sender(&account_id, out_tx.clone());
    struct ClearSenderOnDrop<'a>(&'a AppState, String);
    impl Drop for ClearSenderOnDrop<'_> {
        fn drop(&mut self) {
            self.0.runtime.clear_discord_gateway_sender(&self.1);
        }
    }
    let _sender_guard = ClearSenderOnDrop(state, account_id.clone());

    // A resume replays what was missed instead of re-sending the whole
    // account; an identify starts fresh. Either way the server decides -
    // op 9 below says a resume was refused.
    if let Some(r) = resume.as_ref() {
        out_tx.send(json!({ "op": 6, "d": { "token": config.token, "session_id": r.session_id, "seq": r.seq } }).to_string())?;
    } else {
    out_tx.send(
        json!({
            "op": 2,
            "d": {
                "token": config.token,
                "properties": identify_properties(),
                "capabilities": CAPABILITIES,
                "compress": false,
                "large_threshold": 50,
                // Carried in IDENTIFY as well as pushed live, so a status set
                // before a reconnect survives it.
                "presence": presence_payload(&state.runtime.effective_status(state, &account_id), &state.runtime.account_status_text(&account_id)),
            }
        })
        .to_string(),
    )?;
    }

    // channel_id -> (buffer name, buffer kind), rebuilt fresh from READY/
    // GUILD_CREATE each connection - see runtime.rs's discord_channels for
    // the reverse (persistent) mapping sendMessage needs.
    // channel_map and guild_context are carried in from GatewaySession above:
    // a resumed connection is sent neither READY nor GUILD_CREATE, so
    // rebuilding them here would leave every incoming message addressed to a
    // channel this connection had never heard of.

    // What this connection has been handed, by kind, said once a minute. A
    // gateway that stays connected and heartbeating while the messages stop
    // looks the same from outside as a quiet night, and this is what tells the
    // two apart in the log afterwards.
    let mut tally: HashMap<String, u32> = HashMap::new();
    let mut tally_since = std::time::Instant::now();
    let mut poller = GuildPoller::default();
    // Guild re-reads run beside this loop and come back here: see ResyncInbox.
    let (resync_tx, mut resync_inbox) = super::guilds::ResyncInbox::new(state, &account_id);
    let mut next_poll = tokio::time::Instant::now() + CHANNEL_POLL_MAX_GAP;

    loop {
        // What a resume does not send comes first, from the last run; `replaying` says so to the handlers.
        let (msg, replaying) = match pending.front().cloned() {
            Some(saved) => {
                pending.pop_front();
                (saved, true)
            }
            None => {
                let msg = tokio::select! {
                    result = next_json_inflating(&mut stream, Some(&mut inflater)) => result?,
                    _ = stale_notify.notified() => bail!("no heartbeat ack received - connection is zombied"),
                    _ = tokio::time::sleep_until(next_poll), if !guild_context.is_empty() => {
                        if let Some(guild_id) = poller.next_guild(guild_context) {
                            resync_guild(state, config, &guild_id, &resync_tx);
                        }
                        next_poll = tokio::time::Instant::now() + poller.next_delay(guild_context.len());
                        continue;
                    }
                    Some(result) = resync_inbox.rx.recv() => {
                        super::guilds::finish_guild_resync(state, config, result, channel_map, guild_context, persist, &resync_tx).await;
                        continue;
                    }
                };
                (msg, false)
            }
        };
        let op = msg.get("op").and_then(|v| v.as_i64()).unwrap_or(-1);
        // Every dispatch is numbered, and a resume says how far it got.
        // Tracked before the match so it counts events this client chose
        // not to handle - the server's count includes them either way, and
        // resuming from a lower number would replay what was already seen.
        if let Some(seq) = msg.get("s").and_then(|v| v.as_u64()) {
            last_seq.store(seq, Ordering::SeqCst);
            if let Some(r) = resume.as_mut() {
                r.seq = seq;
            }
        }
        match op {
            0 => {
                let t = msg.get("t").and_then(|v| v.as_str()).unwrap_or("");
                let d = &msg["d"];
                *tally.entry(t.to_string()).or_default() += 1;
                if tally_since.elapsed() >= Duration::from_secs(60) {
                    let mut kinds: Vec<_> = tally.iter().collect();
                    kinds.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                    let line: Vec<String> = kinds.iter().take(8).map(|(k, n)| format!("{k}={n}")).collect();
                    tracing::info!("discord[{account_id}]: the last minute, by kind: {} ({} channels known)", line.join(", "), channel_map.len());
                    tally.clear();
                    tally_since = std::time::Instant::now();
                }
                match t {
                    // A resume taken up. Discord sends no READY for it - the
                    // session carries on, and what was missed is replayed as
                    // ordinary dispatches after this - so this is the only
                    // word that the account is back. Unhandled, every resume
                    // left the account showing "connecting", banner and all,
                    // while it was receiving perfectly well: for a whole day
                    // of Discord's hourly reconnects, until something forced
                    // a fresh login.
                    "RESUMED" => {
                        state.runtime.set_conn_state(state, &account_id, ConnState::Connected, None);
                        tracing::info!("discord[{account_id}]: resumed");
                        // A resumed session replays a cached guild snapshot
                        // rather than fresh READY/GUILD_CREATE payloads. Sweep
                        // the guild channel lists shortly after resume so any
                        // permission or channel changes missed or saved stale
                        // are corrected right away.
                        // Only for a snapshot saved by the last run: see
                        // snapshot_from_disk.
                        if *snapshot_from_disk && !guild_context.is_empty() {
                            *snapshot_from_disk = false;
                            poller.schedule_resume_sweep(guild_context.keys().cloned());
                            next_poll = tokio::time::Instant::now() + RESUME_POLL_GAP;
                        }
                    }
                    "READY" => {
                        // A new login has missed what the last one did not: what was asked about is asked afresh.
                        if !replaying {
                            super::history::forget_asked(&account_id);
                            // Everything is about to arrive afresh.
                            *snapshot_from_disk = false;
                        }
                        // Kept as it came (it is what a resume replays), and read with its users put back: see
                        // ready_shape. A READY that was not dehydrated is read as it is.
                        let raw = d;
                        let hydrated = super::ready_shape::rehydrate(raw);
                        let d = hydrated.as_ref().unwrap_or(raw);
                        let username = d["user"]["global_name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| d["user"]["username"].as_str())
                            .unwrap_or("me")
                            .to_string();
                        state.runtime.set_own_identity(&account_id, &username);
                        // What the account can say of itself to a server's rules: a verified email or phone, how old.
                        super::send_guard::note_account(&account_id, &d["user"]);
                        // Nitro, which is what lets this account's emoji be
                        // used away from the guild they belong to. Read here
                        // because READY is the only place the payload carries
                        // it - `premium_type` 1 is Classic, 2 is Nitro, 3 is
                        // Basic, and all three buy the cross-guild use this
                        // cares about; 0 or absent is none.
                        let premium = d["user"]["premium_type"].as_u64().unwrap_or(0).min(255) as u8;
                        // And which tier, because a stream's ceiling differs
                        // between them where emoji do not.
                        state.runtime.set_discord_premium(&account_id, premium);
                        let nitro = premium > 0;
                        state.runtime.set_emoji_unrestricted(&account_id, nitro);
                        // What a later reconnect needs to pick this session
                        // back up rather than starting over.
                        if let Some(session_id) = d["session_id"].as_str() {
                            // Also what an interaction has to name - see
                            // Runtime::set_discord_gateway_session.
                            state.runtime.set_discord_gateway_session(&account_id, session_id);
                            let next = Resume {
                                session_id: session_id.to_string(),
                                url: d["resume_gateway_url"]
                                    .as_str()
                                    .map(|u| format!("{u}/?v=10&encoding=json&compress=zlib-stream"))
                                    .unwrap_or_else(|| GATEWAY_URL.to_string()),
                                seq: msg.get("s").and_then(|v| v.as_u64()).unwrap_or(0),
                            };
                            // A new session replaces what was kept; the saved one handled again is that same one.
                            if !replaying {
                                persist.ready(&next.session_id, &next.url, next.seq, raw.clone());
                            }
                            *resume = Some(next);
                        }
                        if let Some(hash) = d["user"]["avatar"].as_str() {
                            let url = format!("https://cdn.discordapp.com/avatars/{}/{hash}.png", config.user_id);
                            if state.accounts.set_discord_avatar_url(&account_id, &url).unwrap_or(false) {
                                state.events.emit("accountAvatarChanged", json!({ "accountId": account_id, "avatarUrl": url }));
                            }
                        }

                        // What this account has silenced on Discord itself.
                        // Read before the guilds arrive, and applied again as
                        // each one does - see `mutes::apply`.
                        if !d["user_guild_settings"].is_null() {
                            mutes::note_settings(state, &account_id, &d["user_guild_settings"]);
                        }

                        // Friends list: READY's own `relationships` array
                        // (type 1 = friend - 2/3/4 are blocked/incoming-
                        // request/outgoing-request, not shown here) plus
                        // whatever initial status `presences` already
                        // carries for each. Not every friend necessarily has
                        // a presences entry yet at this point (Discord only
                        // guarantees one once a PRESENCE_UPDATE has actually
                        // been seen for them this session) - those default
                        // to "offline" until their first PRESENCE_UPDATE
                        // arrives, same as a real client briefly shows before
                        // its own presence subscription catches up.
                        // Whatever READY already knows about who is around.
                        // Used for the friends list and for direct message
                        // rosters alike: without it every conversation opens
                        // showing the other person offline until they happen
                        // to change status, which for somebody idle all day
                        // is never.
                        let presences: HashMap<&str, &str> = d["presences"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|p| Some((p["user"]["id"].as_str()?, p["status"].as_str().unwrap_or("offline"))))
                            .collect();

                        if let Some(relationships) = d["relationships"].as_array() {
                            let friends: Vec<Value> = relationships
                                .iter()
                                // 1 is a friend, 3 a request somebody sent
                                // this account, 4 one it sent. All three
                                // belong in the list: an incoming request
                                // that is not shown is one that cannot be
                                // answered, which is how it used to be.
                                // 2 is blocked, which is not a friend and is
                                // not waiting for anything.
                                .filter(|r| matches!(r["type"].as_i64(), Some(1) | Some(3) | Some(4)))
                                .filter_map(|r| friend_json(r, &presences))
                                .collect();
                            state.runtime.set_discord_friends(&account_id, friends);
                        }

                        let mut new_dm_buffers: Vec<(String, String)> = Vec::new();
                        // What Discord says each conversation's newest message
                        // is, so catching up asks only about the ones that
                        // have something newer than is stored.
                        let mut newest_in: HashMap<String, Option<String>> = HashMap::new();
                        if let Some(dms) = d["private_channels"].as_array() {
                            for ch in dms {
                                note_newest(&mut newest_in, ch);
                                if let Some(pair) = register_dm_channel(state, &account_id, ch, channel_map, &presences) {
                                    new_dm_buffers.push(pair);
                                }
                            }
                        }
                        // What they are doing, now that their conversations exist
                        // to say it in: READY's presences carry it with the
                        // status, and the rosters above were made with the
                        // status alone.
                        for p in d["presences"].as_array().into_iter().flatten() {
                            let Some(user_id) = p["user"]["id"].as_str() else { continue };
                            if let Some(activity) = super::presence::activity_of(&p["activities"]) {
                                update_presence_in_rosters(state, user_id, p["status"].as_str().unwrap_or("offline"), Some(activity));
                            }
                        }
                        // Saved ready is not yet accepted by Discord: RESUMED says when it is.
                        if !replaying {
                            state.runtime.set_conn_state(state, &account_id, ConnState::Connected, None);
                        }
                        tracing::info!("discord[{account_id}]: ready{}", if replaying { " (from the last run)" } else { "" });

                        // For an account in relatively few guilds, READY's own
                        // `guilds` array already carries full guild objects
                        // (name + channels) directly - confirmed live, zero
                        // GUILD_CREATE dispatches ever arrived for a 4-guild
                        // account despite ready.guilds having all 4 with
                        // channels embedded. GUILD_CREATE (below) still
                        // exists as a fallback for accounts where Discord
                        // *does* send guilds separately (a documented
                        // behavior for large accounts) or a guild joined
                        // mid-session - register_guild_channels no-ops
                        // harmlessly on a guild it's already seen via either
                        // path (channel_map dedup).
                        if let Some(guilds) = d["guilds"].as_array() {
                            // Our own membership of each, from READY's list of them, so that no guild is asked about.
                            let merged = d["merged_members"].as_array();
                            for (i, g) in guilds.iter().enumerate() {
                                let with_me = guild_with_own_member(g, merged.and_then(|m| m.get(i)), &config.user_id);
                                let full = with_me.as_ref().unwrap_or(g);
                                let visible = register_guild_channels(state, config, full, channel_map).await;
                                // Kept just as GUILD_CREATE keeps it: for accounts whose guilds arrive in READY,
                                // GUILD_CREATE never fires, so later CHANNEL_CREATE / THREAD_CREATE / role events
                                // need the guild context recorded here.
                                if let Some(guild_id) = full["id"].as_str() {
                                    prune_guild_buffers(state, &account_id, guild_id, &visible, channel_map);
                                    guild_context.insert(guild_id.to_string(), full.clone());
                                }
                            }
                        }
                        // The order and folders the account keeps them in.
                        super::folders::note_ready(state, &account_id, d);
                        if !replaying && !guild_context.is_empty() {
                            next_poll = tokio::time::Instant::now() + poller.next_delay(guild_context.len());
                        }

                        // READY's own private_channels array isn't reliably
                        // complete for user accounts (confirmed live: two
                        // active DM conversations kept getting MESSAGE_UPDATE
                        // traffic for channel ids that never appeared there) -
                        // fetch the full list over REST as a follow-up rather
                        // than trusting the gateway snapshot alone.
                        //
                        // A session picked up again after a restart already
                        // has that list, kept with the rest of it - asking
                        // again is a request for nothing.
                        let listed: Option<Vec<Value>> = if replaying {
                            d["moho_dms"].as_array().cloned()
                        } else if d["private_channels"].as_array().is_some_and(|l| !l.is_empty()) {
                            // READY names the account's conversations, as it does for Discord's own clients, and
                            // any it leaves out is found when somebody speaks in it (see `unknown_dm`): no request
                            // for a list that was just sent.
                            None
                        } else {
                            match http_client_for(&config.token).get(format!("{API_BASE}/users/@me/channels")).header("Authorization", &config.token).send_paced().await {
                                Ok(resp) => {
                                    let body = resp.read_text().await.unwrap_or_default();
                                    match serde_json::from_str::<Vec<Value>>(&body) {
                                        Ok(channels) => Some(channels),
                                        Err(e) => {
                                            tracing::warn!("discord[{account_id}]: parsing /users/@me/channels: {e}");
                                            None
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("discord[{account_id}]: fetching /users/@me/channels: {e}");
                                    None
                                }
                            }
                        };
                        for ch in listed.iter().flatten() {
                            note_newest(&mut newest_in, ch);
                            if let Some(pair) = register_dm_channel(state, &account_id, ch, channel_map, &presences) {
                                new_dm_buffers.push(pair);
                            }
                        }
                        if !replaying {
                            persist.dms(listed.unwrap_or_default());
                        }

                        // The direct messages now exist, so the settings
                        // read at the top of READY have somewhere to land.
                        mutes::apply(state, &account_id);

                        // Conversations are the ones people notice a gap in,
                        // and there are few enough of them to ask about
                        // directly - and only the ones Discord says have
                        // moved on. Channels wait until opened: a few hundred
                        // requests on every connect would be rate-limited and
                        // mostly wasted.
                        // (A resumed session is replayed what it missed.)
                        if !replaying {
                            spawn_dm_catch_up(state.clone(), config.clone(), channel_map.clone(), newest_in);
                        }

                        // Nor is any conversation's history fetched here: it is read when it is opened (see getBacklog).
                        let _ = new_dm_buffers;
                    }
                    "GUILD_CREATE" => {
                        if let (false, Some(id)) = (replaying, d["id"].as_str()) {
                            persist.guild(id, d);
                        }
                        let visible = register_guild_channels(state, config, d, channel_map).await;
                        // The channels this guild's settings were about now
                        // exist. READY carried the mutes before any of them
                        // did, so this is where most of them actually land.
                        mutes::apply(state, &account_id);
                        // Kept so a channel created later can be placed
                        // without re-fetching the guild: naming it and
                        // deciding whether this account may see it both
                        // need the guild's roles and our own membership,
                        // which arrive only here.
                        if let Some(guild_id) = d["id"].as_str() {
                            prune_guild_buffers(state, &account_id, guild_id, &visible, channel_map);
                            // Kept in the runtime as well as here: the
                            // gateway task owns this map, and a profile
                            // asked for from an RPC needs the same roles to
                            // say what somebody is in a guild.
                            state.runtime.set_discord_guild_roles(guild_id, d["roles"].as_array().cloned().unwrap_or_default());
                            guild_context.insert(guild_id.to_string(), d.clone());
                        }
                    }

                    // A channel appearing, being renamed, or going away
                    // while connected. Without these the channel list was
                    // whatever it had been at connect: a new channel never
                    // showed, a deleted one stayed, and a rename never
                    // landed - all of it only fixed by restarting.
                    // A thread started, renamed, or gone. Unhandled until
                    // now, which is why a thread only ever appeared if this
                    // account was already in it when the client connected.
                    "THREAD_CREATE" | "THREAD_UPDATE" | "THREAD_LIST_SYNC" => {
                        let Some(guild_id) = d["guild_id"].as_str() else { continue };
                        let Some(guild) = guild_context.get(guild_id).cloned() else { continue };
                        // Registered by re-running the guild with these
                        // threads on it, so the naming, the heading and the
                        // permission check are the same code that ran at
                        // connect rather than a second copy of it.
                        let threads = match t {
                            "THREAD_LIST_SYNC" => d["threads"].as_array().cloned().unwrap_or_default(),
                            _ => vec![d.clone()],
                        };
                        // A rename is a new name, and a buffer's identity is
                        // its name - so the old one goes first or both would
                        // sit in the list.
                        if t == "THREAD_UPDATE" {
                            if let Some(id) = d["id"].as_str() {
                                if let Some((old_name, _)) = channel_map.get(id).cloned() {
                                    let renamed = d["name"].as_str().map(|n| format!("{}/#{n}", guild["name"].as_str().unwrap_or("guild")));
                                    if renamed.as_deref() != Some(old_name.as_str()) {
                                        state.runtime.remove_buffer(state, &crate::model::buffer_id(&account_id, &old_name));
                                        channel_map.remove(id);
                                    }
                                }
                            }
                        }
                        let mut one = guild.clone();
                        one["threads"] = serde_json::Value::Array(threads);
                        register_guild_channels(state, config, &one, channel_map).await;
                    }

                    // Deleted, or archived out of reach. Either way it is no
                    // longer somewhere to talk, and a buffer left behind
                    // would be one whose sends all fail.
                    "THREAD_DELETE" => {
                        let Some(id) = d["id"].as_str() else { continue };
                        if let Some((name, _)) = channel_map.remove(id) {
                            state.runtime.remove_buffer(state, &crate::model::buffer_id(&account_id, &name));
                        }
                    }

                    "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                        let Some(channel_id) = d["channel_id"].as_str().or_else(|| d["id"].as_str()) else { continue };
                        match d["guild_id"].as_str() {
                            // A guild channel is placed by re-running the
                            // guild's own registration with this one channel
                            // in it, so naming, category ordering and the
                            // permission check are the same code that ran at
                            // connect rather than a second copy of it.
                            Some(guild_id) => {
                                let Some(guild) = guild_context.get_mut(guild_id) else { continue };
                                let prev = guild["channels"]
                                    .as_array()
                                    .and_then(|list| list.iter().find(|c| c["id"].as_str() == Some(channel_id)))
                                    .cloned();
                                let structure_changed = channel_structure_changed(prev.as_ref(), d);
                                upsert_guild_channel(guild, d.clone());
                                let updated = guild.clone();
                                persist.channel_upsert(guild_id, d);
                                // A rename has to drop the old buffer first:
                                // the buffer's identity is its name, so the
                                // new one would otherwise appear alongside
                                // the old rather than replace it.
                                if let Some((old_name, _)) = channel_map.get(channel_id).cloned() {
                                    let new_name = d["name"].as_str().map(|n| format!("{}/#{n}", updated["name"].as_str().unwrap_or("guild")));
                                    if new_name.as_deref() == Some(old_name.as_str()) {
                                        // Nothing to re-register, but the topic is edited
                                        // in place and arrives this way.
                                        if let Some(topic) = d.get("topic") {
                                            state.runtime.set_buffer_topic(state, &crate::model::buffer_id(&account_id, &old_name), topic.as_str().unwrap_or_default());
                                        }
                                        // And so is a channel's slowmode.
                                        if let Some(seconds) = d["rate_limit_per_user"].as_u64() {
                                            super::send_guard::set_slowmode(&crate::model::buffer_id(&account_id, &old_name), seconds);
                                        }
                                        // Only skip the full visibility/resync pass when nothing
                                        // affecting permissions, category, order, or kind changed:
                                        // hiding a channel via permission_overwrites keeps the same
                                        // name and must remove the buffer.
                                        if !structure_changed {
                                            continue;
                                        }
                                    } else {
                                        state.runtime.remove_buffer(state, &crate::model::buffer_id(&account_id, &old_name));
                                        channel_map.remove(channel_id);
                                    }
                                }
                                let visible = register_guild_channels(state, config, &updated, channel_map).await;
                                prune_guild_buffers(state, &account_id, guild_id, &visible, channel_map);
                                // A channel made while connected inherits its
                                // guild's mute, which is already known - so
                                // it arrives quiet rather than becoming quiet
                                // after the first thing said in it.
                                mutes::apply(state, &account_id);
                                // An update can also be a permission change,
                                // which can take access away as easily as
                                // give it - and taking it away means removing
                                // a channel, which the single-channel path
                                // above cannot do.
                                if t == "CHANNEL_UPDATE" {
                                    resync_guild(state, config, guild_id, &resync_tx);
                                }
                            }
                            // A DM or group DM opened from another client.
                            // No presence snapshot to seed it with - that
                            // only exists in READY - and none is needed:
                            // PRESENCE_UPDATE fills it in from here on.
                            None => {
                                let presences: HashMap<&str, &str> = HashMap::new();
                                register_dm_channel(state, &account_id, d, channel_map, &presences);
                                mutes::apply(state, &account_id);
                            }
                        }
                    }

                    // Somebody started typing. Discord sends no matching
                    // "stopped" event - a client is expected to forget after
                    // about ten seconds, or when a message from that person
                    // arrives - so the expiry is carried rather than left for
                    // each frontend to invent its own.
                    "TYPING_START" => {
                        let Some(channel_id) = d["channel_id"].as_str() else { continue };
                        let Some(user_id) = d["user_id"].as_str() else { continue };
                        if user_id == config.user_id {
                            continue;
                        }
                        let Some((name, _)) = channel_map.get(channel_id) else { continue };
                        // A guild event carries the member; a DM carries no
                        // member object at all, which is why the remembered
                        // name matters rather than being a nicety. Empty
                        // strings are skipped so a blank nickname does not
                        // win over a name we actually know.
                        let nick = d["member"]["nick"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| d["member"]["user"]["global_name"].as_str().filter(|s| !s.is_empty()))
                            .or_else(|| d["member"]["user"]["username"].as_str().filter(|s| !s.is_empty()))
                            .map(str::to_string)
                            .or_else(|| state.runtime.discord_known_name(&account_id, user_id))
                            .unwrap_or_else(|| "Someone".to_string());
                        state.events.emit(
                            "typing",
                            json!({
                                "accountId": account_id,
                                "bufferId": crate::model::buffer_id(&account_id, name),
                                "nick": nick,
                                "expiresInMs": TYPING_TTL_MS,
                            }),
                        );
                    }

                    // Read somewhere else. Discord sends this to every one
                    // of an account's sessions, including the one that did
                    // the acking, so a client acting on it also settles its
                    // own state rather than needing to guess.
                    "MESSAGE_ACK" => {
                        let Some(channel_id) = d["channel_id"].as_str() else { continue };
                        // Remembered, so what is read here to the same point is not told to Discord a second time.
                        if let Some(message_id) = d["message_id"].as_str() {
                            super::send::acked_elsewhere(channel_id, message_id);
                        }
                        let Some((name, _)) = channel_map.get(channel_id) else { continue };
                        state.events.emit(
                            "bufferRead",
                            json!({
                                "accountId": account_id,
                                "bufferId": crate::model::buffer_id(&account_id, name),
                            }),
                        );
                    }

                    // Somebody asked to be friends, was accepted, or is
                    // gone. Unhandled until now, so a request that arrived
                    // while the client was running stayed invisible until the
                    // next restart - and one answered elsewhere stayed in the
                    // list until then too.
                    "RELATIONSHIP_ADD" => {
                        let mut friends = state.runtime.get_discord_friends(&account_id);
                        if let Some(user_id) = d["user"]["id"].as_str() {
                            friends.retain(|f| f["userId"].as_str() != Some(user_id));
                        }
                        if let Some(row) = friend_json(d, &HashMap::new()) {
                            friends.push(row);
                        }
                        state.runtime.set_discord_friends(&account_id, friends.clone());
                        state.events.emit("discordFriends", json!({ "accountId": account_id, "friends": friends }));
                    }

                    "RELATIONSHIP_REMOVE" => {
                        let Some(user_id) = d["id"].as_str() else { continue };
                        let mut friends = state.runtime.get_discord_friends(&account_id);
                        friends.retain(|f| f["userId"].as_str() != Some(user_id));
                        state.runtime.set_discord_friends(&account_id, friends.clone());
                        state.events.emit("discordFriends", json!({ "accountId": account_id, "friends": friends }));
                    }

                    // Somebody joined or left a group message. Not
                    // necessarily by anything this client did: the whole
                    // point is the change made from a phone, or by another
                    // person in the group, which this had no way to hear.
                    "CHANNEL_RECIPIENT_ADD" | "CHANNEL_RECIPIENT_REMOVE" => {
                        let Some(channel_id) = d["channel_id"].as_str() else { continue };
                        people::recipient_changed(
                            state,
                            &account_id,
                            channel_id,
                            &d["user"],
                            t == "CHANNEL_RECIPIENT_ADD",
                        );
                    }

                    "CHANNEL_DELETE" => {
                        let Some(channel_id) = d["id"].as_str() else { continue };
                        if let Some((name, _)) = channel_map.remove(channel_id) {
                            state.runtime.remove_buffer(state, &crate::model::buffer_id(&account_id, &name));
                        }
                        if let Some(guild_id) = d["guild_id"].as_str() {
                            persist.channel_remove(guild_id, channel_id);
                            if let Some(guild) = guild_context.get_mut(guild_id) {
                                let removed = remove_guild_channel(guild, channel_id);
                                if removed && matches!(d["type"].as_i64(), Some(2) | Some(13)) {
                                    let updated = guild.clone();
                                    state.runtime.set_discord_stage_topic(&account_id, channel_id, None);
                                    register_guild_channels(state, config, &updated, channel_map).await;
                                }
                            }
                        }
                    }

                    // Left from another client, kicked, or the guild itself
                    // deleted. The "unavailable" form is an outage rather
                    // than a departure, and taking the channels away for
                    // one would look identical to being removed.
                    // A role's permissions changed, or a role appeared or
                    // went away. Any of those can change which channels this
                    // account may read, and the list is otherwise whatever
                    // it was at connect.
                    "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" | "GUILD_ROLE_DELETE" => {
                        let Some(guild_id) = d["guild_id"].as_str() else { continue };
                        if guild_context.contains_key(guild_id) {
                            resync_guild(state, config, guild_id, &resync_tx);
                        }
                    }

                    // What this account may see inside a guild has changed.
                    // Agreeing to a server's rules is the case that matters:
                    // every channel becomes visible at once, and the list
                    // here was built at connect and never revisited.
                    //
                    // Handled as an event rather than after our own accept
                    // call, so it also covers the rules being agreed to in
                    // Discord's own client while this one is running.
                    "GUILD_MEMBER_UPDATE" => {
                        let Some(guild_id) = d["guild_id"].as_str() else { continue };
                        if d["user"]["id"].as_str() != Some(config.user_id.as_str()) {
                            continue;
                        }
                        // What the server's rules ask of the account: pending, flags, roles, a timeout.
                        super::send_guard::note_member(state, &account_id, guild_id, Some(d));
                        if d["pending"].as_bool().unwrap_or(false) {
                            continue;
                        }
                        state.runtime.clear_discord_guild_pending(state, &account_id, guild_id);
                        // The gate lifting is one reason to re-read; our own
                        // roles changing is the other, since that is what
                        // decides which channels are permitted. A nickname
                        // change arrives here too and is no reason at all,
                        // so the roles are compared rather than assumed.
                        let was_gated = state.runtime.take_discord_gated(&guild_group_id(&account_id, guild_id));
                        let roles_now: Vec<String> = d["roles"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(String::from)).collect();
                        let roles_changed = state.runtime.set_discord_own_roles(&guild_group_id(&account_id, guild_id), roles_now);
                        if was_gated || roles_changed {
                            resync_guild(state, config, guild_id, &resync_tx);
                        }
                    }

                    "GUILD_DELETE" => {
                        if let Some(id) = d["id"].as_str() {
                            persist.guild_gone(id);
                            if d["unavailable"].as_bool() != Some(true) {
                                super::send_guard::forget_guild(&account_id, id);
                            }
                        }
                        let Some(guild_id) = d["id"].as_str() else { continue };
                        if d["unavailable"].as_bool() == Some(true) {
                            continue;
                        }
                        guild_context.remove(guild_id);
                        for buffer_id in state.runtime.discord_buffers_in_guild(&account_id, guild_id) {
                            if let Some(channel_id) = state.runtime.get_discord_channel(&buffer_id) {
                                channel_map.remove(&channel_id);
                            }
                            state.runtime.remove_buffer(state, &buffer_id);
                        }
                        state.runtime.remove_buffer_group(state, &guild_group_id(&account_id, guild_id));
                        super::folders::place(state, &account_id);
                    }
                    "MESSAGE_CREATE" => {
                        let channel_id = d["channel_id"].as_str().unwrap_or_default();
                        // A conversation READY did not name: asked about, once, when it first speaks.
                        if !channel_map.contains_key(channel_id) && d["guild_id"].is_null() {
                            unknown_dm(state, config, channel_id, channel_map).await;
                        }
                        let Some((buffer_name, kind)) = channel_map.get(channel_id).cloned() else {
                            tracing::info!("discord[{account_id}]: a message in {channel_id} was dropped - that channel is not one this connection knows ({} are)", channel_map.len());
                            continue;
                        };
                        super::send_guard::heard(state, config, d, &model::buffer_id(&account_id, &buffer_name), kind == "dm");
                        let author = &d["author"];
                        let from = author["global_name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| author["username"].as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let embeds = extract_embeds(d);
                        let attachments = all_attachments(d);
                        let body = extract_body(d).unwrap_or_default();
                        if is_empty_message(&body, &embeds, &attachments) {
                            tracing::info!("discord[{account_id}]: a message in {channel_id} was dropped - it has nothing to show (type {})", d["type"]);
                            continue;
                        }
                        let body = resolve_mentions(&body, d, &config.user_id, config.display_name.as_deref());
                        let is_mention = mentions_own_user(d, &config.user_id);
                        let reply_to = extract_reply(d);
                        let real_msg_id = d["id"].as_str().map(|s| s.to_string());
                        let avatar_url = author_avatar_url(author);
                        if author["system"].as_bool() == Some(true) && kind == "dm" {
                            super::send_guard::set_permission(state, &account_id, &model::buffer_id(&account_id, &buffer_name), Some(super::people::OFFICIAL_ONLY));
                        }
                        // Kept against their id as well as put on the message.
                        // A direct call's voice states carry no member object,
                        // so a face seen here is the only one its call view
                        // will ever have to show.
                        if let (Some(id), Some(url)) = (author["id"].as_str(), avatar_url.as_deref()) {
                            state.runtime.remember_discord_avatar(&account_id, id, url);
                        }
                        // Discord's gateway echoes a user's own sent messages
                        // back through this same dispatch (that's how its
                        // official multi-device sync works) - unlike IRC,
                        // sendMessage below deliberately does NOT also
                        // record locally, so this is the only place a sent
                        // message gets appended, exactly once. Passing
                        // Discord's own id through (rather than letting
                        // record_message generate one) is what lets a later
                        // edit/delete/reaction on this exact message find it.
                        // Cache previews before the links expire, so this
                        // message still shows its pictures when it is read
                        // back out of scrollback tomorrow.
                        let thumb_target = (
                            model::buffer_id(&account_id, &buffer_name),
                            real_msg_id.clone().unwrap_or_default(),
                            attachments.clone(),
                        );
                        // The author's id travels with the message. It is what a profile
                        // lookup asks Discord about - a display name is not something
                        // the API accepts - and what a moderation action would need.
                        let badges = author_badges(author);
                        let style = if badges.is_empty() { None } else { Some(model::SenderStyle { color: None, badges }) };
                        state.runtime.record_message_at(state, &account_id, &buffer_name, &kind, &from, &body, false, "chat", reply_to, real_msg_id.clone(), is_mention, avatar_url, embeds, attachments, author["id"].as_str().map(str::to_string), None, None, style);
                        // Who wrote a forwarded message, which the snapshot
                        // does not say. A read of the original, so it happens
                        // after the message is already on screen rather than
                        // holding it up.
                        if d["message_snapshots"].is_array() {
                            if let Some(msg_id) = real_msg_id {
                                let state = state.clone();
                                let account_id = account_id.clone();
                                let buffer_id = model::buffer_id(&account_id, &buffer_name);
                                let reference = d["message_reference"].clone();
                                tokio::spawn(async move {
                                    name_forward(&state, &account_id, &buffer_id, &msg_id, &reference).await;
                                });
                            }
                        }
                        // The buttons under it, if it has any. After the
                        // message rather than with it: they are written onto
                        // the row that was just made, and a great many bot
                        // messages are nothing but their buttons.
                        if let Some(id) = d["id"].as_str() {
                            note_components(state, &thumb_target.0, id, d);
                            // A poll is drawn on a card as well as written
                            // into the log: the log records what was asked,
                            // the card is the thing that can be answered.
                            if polls::has_poll(d) {
                                polls::announce(state, &thumb_target.0, id, d);
                            }
                        }
                        if !thumb_target.1.is_empty() {
                            cache_thumbnails(state.clone(), thumb_target.0, thumb_target.1, thumb_target.2);
                        }
                    }
                    "MESSAGE_UPDATE" => {
                        let channel_id = d["channel_id"].as_str().unwrap_or_default();
                        let Some((buffer_name, _)) = channel_map.get(channel_id).cloned() else { continue };
                        let Some(msg_id) = d["id"].as_str() else { continue };
                        let buffer_id = model::buffer_id(&account_id, &buffer_name);
                        // A vote - anybody's - comes back as an update to the
                        // message carrying the poll, with a recounted
                        // `results` in it. Before everything below, because
                        // that update has no edit stamp and no embeds, and
                        // would otherwise be dropped as nothing having
                        // happened.
                        if polls::has_poll(d) {
                            polls::announce(state, &buffer_id, msg_id, d);
                        }
                        // No edited_timestamp means nobody edited anything:
                        // this is Discord re-sending the message once it has
                        // finished unfurling a link. That used to be dropped,
                        // so a preview that took a second to resolve never
                        // appeared at all - and most of them take a second.
                        //
                        // Only the embeds are taken from it. The update is a
                        // partial object: it carries no content, and reading
                        // a body out of it would replace what somebody wrote
                        // with nothing.
                        if d["edited_timestamp"].is_null() {
                            let embeds = extract_embeds(d);
                            if embeds.is_empty() {
                                continue;
                            }
                            let Ok(Some(stored)) = state.store.get_message(&buffer_id, msg_id) else { continue };
                            state.runtime.update_message(state, &buffer_id, msg_id, &stored.body, &embeds, &stored.attachments);
                            continue;
                        }
                        let embeds = extract_embeds(d);
                        let attachments = all_attachments(d);
                        let body = extract_body(d).unwrap_or_default();
                        let body = resolve_mentions(&body, d, &config.user_id, config.display_name.as_deref());
                        state.runtime.update_message(state, &buffer_id, msg_id, &body, &embeds, &attachments);
                        // A bot editing its own message routinely swaps the
                        // buttons - a poll that closes, a page that turns.
                        note_components(state, &buffer_id, msg_id, d);
                    }
                    "MESSAGE_DELETE" => {
                        let channel_id = d["channel_id"].as_str().unwrap_or_default();
                        let Some((buffer_name, _)) = channel_map.get(channel_id).cloned() else { continue };
                        let Some(msg_id) = d["id"].as_str() else { continue };
                        let buffer_id = model::buffer_id(&account_id, &buffer_name);
                        state.runtime.delete_message(state, &buffer_id, msg_id);
                    }
                    "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" => {
                        let channel_id = d["channel_id"].as_str().unwrap_or_default();
                        let Some((buffer_name, _)) = channel_map.get(channel_id).cloned() else { continue };
                        let Some(msg_id) = d["message_id"].as_str() else { continue };
                        // Discord's own `<:name:id>` shorthand for custom
                        // emoji - unambiguous, and lets the frontend later
                        // regex-detect it to render the actual image via
                        // the emoji CDN. Plain unicode emoji (no id) pass
                        // through as-is and render natively in any font.
                        let emoji_name = d["emoji"]["name"].as_str().unwrap_or("?");
                        let emoji_key = match d["emoji"]["id"].as_str() {
                            Some(id) => format!("<:{emoji_name}:{id}>"),
                            None => emoji_name.to_string(),
                        };
                        let is_me = d["user_id"].as_str() == Some(config.user_id.as_str());
                        let buffer_id = model::buffer_id(&account_id, &buffer_name);
                        state.runtime.update_reaction(state, &buffer_id, msg_id, &emoji_key, is_me, t == "MESSAGE_REACTION_ADD");
                    }
                    // A server renamed, re-iconed, or changed its emoji. All
                    // three live in the guild object this client registered
                    // at connect, so the cheapest correct answer is to
                    // register it again - which is what the role events
                    // already do for the same reason.
                    // A guild's calendar changing, and people marking
                    // themselves interested in what is on it.
                    "GUILD_SCHEDULED_EVENT_CREATE" | "GUILD_SCHEDULED_EVENT_UPDATE" | "GUILD_SCHEDULED_EVENT_DELETE" => {
                        super::events::note_change(state, &account_id, t, d);
                    }
                    "GUILD_SCHEDULED_EVENT_USER_ADD" | "GUILD_SCHEDULED_EVENT_USER_REMOVE" => {
                        super::events::note_user(state, &account_id, &config.user_id, t == "GUILD_SCHEDULED_EVENT_USER_ADD", d);
                    }

                    // A guild's soundboard: the whole list, asked for or
                    // replaced, and single sounds coming and going.
                    "SOUNDBOARD_SOUNDS" | "GUILD_SOUNDBOARD_SOUNDS_UPDATE" => {
                        if let Some(guild) = d["guild_id"].as_str() {
                            super::soundboard::note_guild_sounds(&account_id, guild, &d["soundboard_sounds"]);
                        }
                    }
                    "GUILD_SOUNDBOARD_SOUND_CREATE" | "GUILD_SOUNDBOARD_SOUND_UPDATE" | "GUILD_SOUNDBOARD_SOUND_DELETE" => {
                        super::soundboard::note_sound_change(&account_id, t, d);
                    }
                    // Somebody set a soundboard sound off in a voice channel.
                    // Each client plays it itself; this is how it is told to.
                    "VOICE_CHANNEL_EFFECT_SEND" => {
                        let (s, a, d) = (state.clone(), account_id.clone(), d.clone());
                        tokio::spawn(async move { super::soundboard::heard(&s, &a, &d).await });
                    }

                    // A stage going live, changing its topic, or ending.
                    // The channel exists either way; what this says is
                    // whether anything is on in it.
                    "STAGE_INSTANCE_CREATE" | "STAGE_INSTANCE_UPDATE" | "STAGE_INSTANCE_DELETE" => {
                        let Some(channel) = d["channel_id"].as_str() else { continue };
                        let topic = (t != "STAGE_INSTANCE_DELETE").then(|| d["topic"].as_str().unwrap_or_default());
                        state.runtime.set_discord_stage_topic(&account_id, channel, topic);
                        announce_voice_membership(state, &account_id, d["guild_id"].as_str(), Some(channel));
                    }

                    "GUILD_UPDATE" | "GUILD_EMOJIS_UPDATE" | "GUILD_STICKERS_UPDATE" => {
                        let Some(guild_id) = d["guild_id"].as_str().or_else(|| d["id"].as_str()) else { continue };
                        if guild_context.contains_key(guild_id) {
                            resync_guild(state, config, guild_id, &resync_tx);
                        }
                    }

                    // Our own name or picture changed - which is on every
                    // message we send, and was invisible here until a
                    // restart.
                    "USER_UPDATE" => {
                        if d["id"].as_str() != Some(config.user_id.as_str()) {
                            continue;
                        }
                        let name = d["global_name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .or_else(|| d["username"].as_str())
                            .unwrap_or_default();
                        if !name.is_empty() {
                            let _ = state.accounts.set_display_name(&account_id, name);
                        }
                        if let (Some(avatar), Some(id)) = (d["avatar"].as_str(), d["id"].as_str()) {
                            let url = format!("https://cdn.discordapp.com/avatars/{id}/{avatar}.png?size=128");
                            if state.accounts.set_discord_avatar_url(&account_id, &url).unwrap_or(false) {
                                state.events.emit("accountAvatarChanged", json!({ "accountId": account_id, "avatarUrl": url }));
                            }
                        }
                    }

                    // Somebody joined or left the server. The member window is
                    // a lazy view Discord only sends when asked, so asking
                    // again is the whole of keeping it right - and only for a
                    // guild whose list is actually on screen.
                    // A bot answering a command with a form rather than a
                    // message. Passed straight up: the window draws it, and
                    // whatever comes back goes out as an interaction of its
                    // own - see submit_modal.
                    "INTERACTION_MODAL_CREATE" => {
                        let modal = if d["modal"].is_object() { &d["modal"] } else { d };
                        let channel = modal["channel_id"].as_str().or_else(|| d["channel_id"].as_str());
                        // Where it belongs. A modal names its channel; where
                        // it does not, it belongs to whatever this account
                        // last asked for - which is the command that opened
                        // it, moments ago.
                        let buffer_id = channel
                            .and_then(|c| state.runtime.discord_buffer_for_channel(&account_id, c))
                            .or_else(|| state.runtime.discord_last_interaction(&account_id));
                        if let Some(buffer_id) = buffer_id {
                            state.events.emit(
                                "discordModal",
                                json!({
                                    "accountId": account_id,
                                    "bufferId": buffer_id,
                                    "id": modal["id"],
                                    "customId": modal["custom_id"],
                                    "applicationId": modal["application_id"].as_str().or_else(|| d["application_id"].as_str()),
                                    "title": modal["title"].as_str().unwrap_or("Fill this in"),
                                    "fields": modal_fields(modal),
                                }),
                            );
                        }
                    }

                    // Somebody pinned or unpinned something. Discord says
                    // only that the list changed, never what it changed to -
                    // so the list is asked for again, which also tells every
                    // window watching the conversation.
                    //
                    // Only for a channel this client is actually showing: a
                    // pin in a guild's four hundredth channel is not news
                    // worth a request, and the list is fetched on opening a
                    // conversation anyway.
                    "CHANNEL_PINS_UPDATE" => {
                        if let Some(channel_id) = d["channel_id"].as_str() {
                            if let Some(buffer_id) = state.runtime.discord_buffer_for_channel(&account_id, channel_id) {
                                let state = state.clone();
                                let account_id = account_id.clone();
                                // In its own task: the gateway loop must keep
                                // reading, and this is an HTTP round trip.
                                tokio::spawn(async move {
                                    if let Err(e) = list_pinned(&state, &account_id, &buffer_id).await {
                                        tracing::debug!("discord[{account_id}]: re-reading pins for {buffer_id}: {e:#}");
                                    }
                                });
                            }
                        }
                    }

                    // A server or a channel muted - or unmuted - in another
                    // client. One entry, carrying that guild's whole setting.
                    "USER_GUILD_SETTINGS_UPDATE" => {
                        mutes::note_settings(state, &account_id, d);
                    }

                    // The account's settings, changed in another client: read for the order and folders of its servers.
                    // Kept for a resume, which does not send READY again.
                    "USER_SETTINGS_PROTO_UPDATE" => {
                        if let Some(list) = super::folders::proto_updated(state, &account_id, d) {
                            persist.folders(list);
                        }
                    }
                    "USER_SETTINGS_UPDATE" => {
                        if let Some(list) = super::folders::json_updated(state, &account_id, d) {
                            persist.folders(list);
                        }
                    }

                    // Not a reason to ask for the list again: the list is subscribed to, and Discord sends what changes in
                    // it. Asking at every join and leave of a busy server was a request for what was already coming.
                    "GUILD_MEMBER_ADD" | "GUILD_MEMBER_REMOVE" => {}


                    // A purge. Without this every message in it stayed on
                    // screen, since the per-message deletes are not sent.
                    "MESSAGE_DELETE_BULK" => {
                        let channel_id = d["channel_id"].as_str().unwrap_or_default();
                        let Some((buffer_name, _)) = channel_map.get(channel_id).cloned() else { continue };
                        let buffer_id = model::buffer_id(&account_id, &buffer_name);
                        for id in d["ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
                            state.runtime.delete_message(state, &buffer_id, id);
                        }
                    }

                    // Reactions cleared wholesale - all of them, or every one
                    // of a single emoji. Neither sends the per-user removals
                    // that would otherwise take them off screen.
                    "MESSAGE_REACTION_REMOVE_ALL" | "MESSAGE_REACTION_REMOVE_EMOJI" => {
                        let channel_id = d["channel_id"].as_str().unwrap_or_default();
                        let Some((buffer_name, _)) = channel_map.get(channel_id).cloned() else { continue };
                        let Some(msg_id) = d["message_id"].as_str() else { continue };
                        let buffer_id = model::buffer_id(&account_id, &buffer_name);
                        match d["emoji"]["name"].as_str().filter(|_| t == "MESSAGE_REACTION_REMOVE_EMOJI") {
                            Some(name) => {
                                let key = match d["emoji"]["id"].as_str() {
                                    Some(id) => format!("<:{name}:{id}>"),
                                    None => name.to_string(),
                                };
                                state.runtime.remove_reaction_entirely(state, &buffer_id, msg_id, &key);
                            }
                            None => state.runtime.clear_reactions(state, &buffer_id, msg_id),
                        }
                    }

                    "GUILD_MEMBER_LIST_UPDATE" => {
                        let Some(guild_id) = d["guild_id"].as_str() else { continue };
                        let Some(buffer_id) = state.runtime.discord_member_list_target(&account_id, guild_id) else { continue };
                        update_member_list(state, &buffer_id, d);
                    }

                    "VOICE_STATE_UPDATE" => {
                        let Some(user_id) = d["user_id"].as_str() else { continue };
                        let channel_id = d["channel_id"].as_str();
                        // The flags ride on the voice state - there is no
                        // separate dispatch for going live or turning a
                        // camera on, so dropping them here would mean nobody
                        // could ever be told a screen was being shared.
                        let flags = crate::runtime::VoiceFlags::from_voice_state(d);
                        // Somebody's camera or screen going on or off. Said
                        // out loud because Discord has no dispatch of its
                        // own for either - they ride on the voice state, and
                        // this is the only place a client can see them.
                        if flags.streaming || flags.video {
                            tracing::info!(
                                "discord[{account_id}]: {user_id} is {}{}{} in {}",
                                if flags.streaming { "sharing a screen" } else { "" },
                                if flags.streaming && flags.video { " and " } else { "" },
                                if flags.video { "on camera" } else { "" },
                                channel_id.unwrap_or("nowhere")
                            );
                        }
                        state.runtime.set_discord_voice_presence(
                            &account_id,
                            user_id,
                            channel_id,
                            voice_member_name(d),
                            voice_member_avatar(d).as_deref(),
                            flags,
                        );
                        announce_voice_membership(state, &account_id, d["guild_id"].as_str(), channel_id);

                        if user_id == config.user_id {
                            // Into a stage's audience or out of it. Held off
                            // the microphone while in it.
                            state.voice.set_suppressed(&account_id, channel_id.is_some() && flags.suppressed);
                            // Into a guild's voice channel: its own soundboard
                            // is asked for, so the board can offer it.
                            if let (Some(guild), Some(_)) = (d["guild_id"].as_str(), channel_id) {
                                super::soundboard::request(state, &account_id, &[guild.to_string()]);
                            }
                            // Our own move. The session id here is half of what
                            // a voice connection needs; VOICE_SERVER_UPDATE
                            // carries the other half.
                            state.runtime.set_discord_voice_self(&account_id, channel_id);
                            state.events.emit(
                                "discordVoiceState",
                                json!({
                                    "accountId": account_id,
                                    "channelId": channel_id,
                                    "sessionId": d["session_id"].as_str()
                                }),
                            );
                            voice::note_voice_state(
                                state,
                                &account_id,
                                d["guild_id"].as_str(),
                                channel_id,
                                d["session_id"].as_str(),
                            )
                            .await;
                        } else if let (Some(ours), Some(theirs)) = (state.runtime.discord_voice_self(&account_id), channel_id) {
                            // Somebody else arrived where we are. Leaving is
                            // the daemon's job rather than the caller's: by the
                            // time a client could react it would already have
                            // been in a channel with a stranger.
                            if ours == theirs && state.voice.options(&account_id).solo {
                                tracing::info!("discord[{account_id}]: leaving voice - another user joined");
                                leave_voice(state, &account_id);
                                state.events.emit(
                                    "discordVoiceLeft",
                                    json!({ "accountId": account_id, "reason": "someone else joined", "userId": user_id }),
                                );
                            }
                        }
                    }

                    // Somebody is calling this account, or has stopped.
                    //
                    // A call in a DM is announced with the set of people whose
                    // clients should be ringing. Our own id being in it is the
                    // whole signal: CALL_CREATE for a call we placed lists the
                    // other person, not us. The set shrinks as people answer
                    // or decline, so the same check on CALL_UPDATE is what
                    // says the ringing has stopped - a caller who hangs up
                    // before being answered produces exactly that and no
                    // CALL_DELETE at all.
                    "CALL_CREATE" | "CALL_UPDATE" => {
                        tracing::info!("discord[{account_id}]: {t}");
                        tracing::debug!("discord[{account_id}]: {t} {}", brief(d));
                        let Some(channel_id) = d["channel_id"].as_str() else { continue };
                        let ringing = d["ringing"]
                            .as_array()
                            .map(|r| r.iter().any(|u| u.as_str() == Some(config.user_id.as_str())))
                            .unwrap_or(false);
                        // Opening the conversation first where there is
                        // none: a first call from a new person arrives on a
                        // channel this client has never seen, and a call
                        // with nowhere to ring cannot be answered.
                        announce_call_opening_dm(state, &account_id, channel_id, ringing).await;
                    }

                    "CALL_DELETE" => {
                        let Some(channel_id) = d["channel_id"].as_str() else { continue };
                        announce_call(state, &account_id, channel_id, false);
                    }

                    "VOICE_SERVER_UPDATE" => {
                        // The endpoint and token the audio connection is
                        // opened against. Announced to the client as well as
                        // used, because a frontend showing a call wants to
                        // know the session moved even though it is this
                        // daemon that carries the audio.
                        state.events.emit(
                            "discordVoiceServer",
                            json!({
                                "accountId": account_id,
                                "guildId": d["guild_id"].as_str(),
                                "endpoint": d["endpoint"].as_str(),
                                "hasToken": d["token"].as_str().is_some()
                            }),
                        );
                        voice::note_voice_server(
                            state,
                            &account_id,
                            d["guild_id"].as_str(),
                            d["endpoint"].as_str(),
                            d["token"].as_str(),
                        )
                        .await;
                    }

                    // A stream coming into being, changing, or ending -
                    // ours or anybody else's. Two of these carry the two
                    // halves of the handshake a stream connection needs, in
                    // either order, exactly as the voice ones above do.
                    "STREAM_CREATE" | "STREAM_SERVER_UPDATE" | "STREAM_UPDATE" => {
                        golive::note_stream(state, &account_id, t, d).await;
                    }

                    "STREAM_DELETE" => {
                        golive::note_stream_gone(state, &account_id, d);
                    }

                    "PRESENCE_UPDATE" => {
                        // Fires for guild members too, not just friends -
                        // update_discord_presence itself is the friends-only
                        // gate (a no-op, no event emitted, for any user_id
                        // not already in this account's friends list).
                        let Some(user_id) = d["user"]["id"].as_str() else { continue };
                        let status = d["status"].as_str().unwrap_or("offline");
                        if state.runtime.update_discord_presence(&account_id, user_id, status) {
                            state.events.emit("discordPresenceUpdate", json!({ "accountId": account_id, "userId": user_id, "status": status }));
                        }
                        // Also refresh any roster this person appears in, so
                        // an open channel's list follows them going online or
                        // away without waiting for a fresh subscription.
                        update_presence_in_rosters(state, user_id, status, super::presence::activity_of(&d["activities"]));
                    }
                    // Everything this client does not act on.
                    //
                    // Named rather than dropped in silence. A dispatch nobody
                    // handles is how a feature that has not been written
                    // announces itself - and when a thing that should work
                    // does not, the first question is always whether Discord
                    // said anything at all. At debug for the ordinary flood;
                    // the families that carry calls and streams are worth
                    // saying at info, because those are the ones somebody is
                    // usually watching for.
                    other => {
                        if other.starts_with("STREAM_") || other.starts_with("CALL_") || other.starts_with("VOICE_") {
                            tracing::info!("discord[{account_id}]: {other} (not handled here)");
                            tracing::debug!("discord[{account_id}]: {other} {}", brief(d));
                        } else {
                            tracing::debug!("discord[{account_id}]: {other} (not handled here)");
                        }
                    }
                }
            }
            // Discord asking for a heartbeat now: answered at once, as its own clients answer.
            1 => {
                let _ = out_tx.send(heartbeat_message(last_seq.load(Ordering::SeqCst)));
            }
            7 => return Err(ReconnectRequested.into()),
            // The resume was refused, or the session is gone. Everything
            // carried across goes with it: the next connection gets a fresh
            // READY and GUILD_CREATE, and keeping stale maps would mean
            // holding buffers for channels this account may no longer be in.
            9 => {
                *resume = None;
                persist.clear();
                pending.clear();
                channel_map.clear();
                guild_context.clear();
                bail!("session invalidated by gateway")
            }
            // Heartbeat ack - clears the flag heartbeat_task checks before
            // sending the *next* one, so a real ack landing between ticks
            // is exactly what keeps this connection from ever being
            // declared zombied in the first place.
            11 => {
                ack_pending.store(false, Ordering::SeqCst);
                // Alive as of now: what a restart soon enough will resume.
                if let Some(r) = resume.as_ref() {
                    persist.acked(r.seq);
                }
            }
            _ => {}
        }
    }
}

/// A dispatch's payload, short enough to log and with its secrets out.
///
/// Whole would be unreadable and occasionally dangerous - a voice or stream
/// server update carries a token that opens a connection, which is as much of
/// a secret as a password and must never reach a log. Truncated as well,
/// because a GUILD_CREATE is a megabyte and nobody reading a log wants it.
pub(super) fn brief(d: &Value) -> String {
    let mut copy = d.clone();
    if let Some(object) = copy.as_object_mut() {
        for secret in ["token", "access_token", "secret_key"] {
            if object.contains_key(secret) {
                object.insert(secret.to_string(), Value::from("<redacted>"));
            }
        }
    }
    let text = copy.to_string();
    match text.char_indices().nth(600) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

#[cfg(test)]
mod brief_tests {
    use super::brief;
    use serde_json::json;

    /// A voice or stream server update carries the token that opens the
    /// connection. A log is the one place it must never be.
    #[test]
    fn a_logged_payload_has_no_credentials_in_it() {
        let line = brief(&json!({ "endpoint": "eu.discord.media", "token": "a-real-secret", "secret_key": [1, 2, 3] }));
        assert!(!line.contains("a-real-secret"), "{line}");
        assert!(!line.contains("[1,2,3]"), "{line}");
        assert!(line.contains("eu.discord.media"), "{line}");
    }

    /// A GUILD_CREATE is a megabyte and nobody reading a log wants it - but
    /// the cut has to land on a character boundary, or a payload with an
    /// emoji in it panics the thread that was only trying to log.
    #[test]
    fn a_long_payload_is_cut_without_splitting_a_character() {
        let long = brief(&json!({ "name": "x".repeat(2000) }));
        assert!(long.len() < 700, "{}", long.len());
        assert!(long.ends_with('…'));

        // Counted in characters rather than bytes, so this needs more than
        // six hundred of them - 400 emoji is 1600 bytes and well under the
        // limit, which is the point of counting characters for a log.
        let emoji = brief(&json!({ "name": "\u{1F600}".repeat(900) }));
        assert!(emoji.ends_with('…'), "{}", &emoji[emoji.len().saturating_sub(20)..]);
        assert!(emoji.is_char_boundary(emoji.len() - '…'.len_utf8()));

        // Short enough to say whole is said whole.
        let short = brief(&json!({ "a": 1 }));
        assert_eq!(short, "{\"a\":1}");
    }
}


#[cfg(test)]
mod close_code_tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};

    async fn closed_with(code: u16) -> anyhow::Error {
        let frame = CloseFrame { code: CloseCode::from(code), reason: "Rate limited.".into() };
        let mut stream = futures::stream::iter(vec![Ok::<_, tokio_tungstenite::tungstenite::Error>(WsMessage::Close(Some(frame)))]);
        next_json(&mut stream).await.unwrap_err()
    }

    #[tokio::test]
    async fn being_told_to_slow_down_is_not_taken_for_a_dropped_connection() {
        let e = closed_with(4008).await;
        assert!(e.downcast_ref::<GatewayRateLimited>().is_some(), "{e:#}");
        assert!(e.downcast_ref::<GatewayAuthFailed>().is_none());
    }

    #[tokio::test]
    async fn a_revoked_login_and_an_ordinary_close_stay_what_they_were() {
        assert!(closed_with(4004).await.downcast_ref::<GatewayAuthFailed>().is_some());
        let plain = closed_with(1000).await;
        assert!(plain.downcast_ref::<GatewayRateLimited>().is_none() && plain.downcast_ref::<GatewayAuthFailed>().is_none());
    }
}

#[cfg(test)]
mod guild_poller_tests {
    use super::*;

    #[test]
    fn poller_cycles_guilds_and_prioritizes_resume_sweep() {
        let mut known = HashMap::new();
        known.insert("g2".to_string(), json!({}));
        known.insert("g1".to_string(), json!({}));
        known.insert("g3".to_string(), json!({}));

        let mut poller = GuildPoller::default();
        assert_eq!(poller.next_delay(3), CHANNEL_POLL_MAX_GAP);
        assert_eq!(poller.next_delay(100), CHANNEL_POLL_MIN_GAP);
        assert_eq!(poller.next_delay(10), Duration::from_secs(30));

        poller.schedule_resume_sweep(known.keys().cloned());
        assert_eq!(poller.next_delay(3), RESUME_POLL_GAP);
        assert_eq!(poller.next_guild(&known).as_deref(), Some("g1"));
        assert_eq!(poller.next_delay(3), RESUME_POLL_GAP);
        // Removing a guild before its turn skips it cleanly.
        known.remove("g2");
        assert_eq!(poller.next_guild(&known).as_deref(), Some("g3"));
        // Resume sweep is done, back to normal cadence.
        assert_eq!(poller.next_delay(2), CHANNEL_POLL_MAX_GAP);
        // Next round-robin cycle starts from the remaining known guilds.
        assert_eq!(poller.next_guild(&known).as_deref(), Some("g1"));
        assert_eq!(poller.next_guild(&known).as_deref(), Some("g3"));
    }
}
