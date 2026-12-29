//! Go Live: sharing a screen into a Discord voice channel or call.
//!
//! A stream is not a flag on the voice connection already open. It is a
//! second connection of its own - Discord answers the request with a
//! different RTC server, a different token and a different session - and the
//! video goes there. That is why none of this touches the channel connection
//! songbird holds, and why it has to be hand-rolled: songbird has no video
//! path at all.
//!
//! The gateway half is here: asking for a stream, watching somebody else's,
//! pausing one, and ending it. What comes back arrives as ordinary dispatches
//! (see gateway.rs), in the same two-halves-of-a-handshake shape a voice
//! connection already uses - a `STREAM_CREATE` naming the stream, and a
//! `STREAM_SERVER_UPDATE` carrying the endpoint and token, in either order.

use crate::net::body::Bounded as _;
use crate::state::AppState;
use anyhow::{Context, Result};
use serde_json::{json, Value};

/// Which conversation a stream belongs to, in Discord's own notation.
///
/// `guild:<guild>:<channel>:<user>` in a server, `call:<channel>:<user>` in a
/// direct message - and the difference is not cosmetic: the key is what every
/// later frame names the stream by, and a viewer asking to watch sends it
/// back verbatim. A key built with the wrong shape names a stream nobody has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamKey {
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub user_id: String,
}

impl StreamKey {
    pub fn to_wire(&self) -> String {
        match &self.guild_id {
            Some(guild) => format!("guild:{guild}:{}:{}", self.channel_id, self.user_id),
            None => format!("call:{}:{}", self.channel_id, self.user_id),
        }
    }

    /// Reads one back, for the dispatches that name a stream rather than
    /// describing it.
    pub fn parse(key: &str) -> Option<StreamKey> {
        let parts: Vec<&str> = key.split(':').collect();
        match parts.as_slice() {
            ["guild", guild, channel, user] if !guild.is_empty() && !channel.is_empty() && !user.is_empty() => {
                Some(StreamKey {
                    guild_id: Some((*guild).to_string()),
                    channel_id: (*channel).to_string(),
                    user_id: (*user).to_string(),
                })
            }
            ["call", channel, user] if !channel.is_empty() && !user.is_empty() => Some(StreamKey {
                guild_id: None,
                channel_id: (*channel).to_string(),
                user_id: (*user).to_string(),
            }),
            _ => None,
        }
    }

    /// Whose stream this is, which is the only part a roster needs.
    pub fn owner(key: &str) -> Option<String> {
        StreamKey::parse(key).map(|k| k.user_id)
    }
}

/// The gateway opcodes Go Live uses.
///
/// Named rather than written as numbers at the call sites: these differ by
/// one from each other and mean "start broadcasting", "stop", "start
/// watching" - not mistakes to make silently.
///
/// **Unverified against a live gateway.** Discord documents none of this and
/// the user gateway answers an opcode it does not know by ignoring the frame,
/// with no error - so a wrong number here is a Go Live button that does
/// nothing at all and says nothing about why. These come from the shape of
/// the protocol as other clients use it, and the first live run is what
/// confirms them. If a stream never arrives, this constant is the first place
/// to look.
pub const OP_STREAM_CREATE: u64 = 18;
pub const OP_STREAM_DELETE: u64 = 19;
pub const OP_STREAM_WATCH: u64 = 20;
pub const OP_STREAM_PING: u64 = 21;
pub const OP_STREAM_SET_PAUSED: u64 = 22;

/// Asks Discord to open a stream for this account in a conversation.
///
/// The account has to already be in the voice channel: a stream is carried
/// alongside a voice connection rather than instead of one, and asking for
/// one from outside gets a frame Discord ignores without saying why.
pub fn start(state: &AppState, account_id: &str, guild_id: Option<&str>, channel_id: &str) -> Result<()> {
    let sender = state.runtime.discord_gateway_sender(account_id).context("account is not connected")?;
    sender.send(
        json!({
            "op": OP_STREAM_CREATE,
            "d": {
                // "guild" and "call" here rather than the key's own prefix,
                // which is the same distinction spelled a second way.
                "type": if guild_id.is_some() { "guild" } else { "call" },
                "guild_id": guild_id,
                "channel_id": channel_id,
                // Left to Discord. A client that names a region picks one for
                // the viewers as well as for itself, and has no idea where
                // they are.
                "preferred_region": null,
            }
        })
        .to_string(),
    )?;
    Ok(())
}

/// Stops broadcasting.
pub fn stop(state: &AppState, account_id: &str, stream_key: &str) -> Result<()> {
    let sender = state.runtime.discord_gateway_sender(account_id).context("account is not connected")?;
    sender.send(json!({ "op": OP_STREAM_DELETE, "d": { "stream_key": stream_key } }).to_string())?;
    Ok(())
}

/// Says whether the picture is still moving.
///
/// Discord uses this to stop sending a stream nobody is looking at, and to
/// show viewers a paused badge rather than a frozen frame they will read as a
/// broken connection.
pub fn set_paused(state: &AppState, account_id: &str, stream_key: &str, paused: bool) -> Result<()> {
    let sender = state.runtime.discord_gateway_sender(account_id).context("account is not connected")?;
    sender
        .send(json!({ "op": OP_STREAM_SET_PAUSED, "d": { "stream_key": stream_key, "paused": paused } }).to_string())?;
    Ok(())
}

/// Asks to watch somebody else's stream.
pub fn watch(state: &AppState, account_id: &str, stream_key: &str) -> Result<()> {
    let sender = state.runtime.discord_gateway_sender(account_id).context("account is not connected")?;
    sender.send(json!({ "op": OP_STREAM_WATCH, "d": { "stream_key": stream_key } }).to_string())?;
    Ok(())
}

/// Keeps a stream this account is watching alive.
pub fn ping(state: &AppState, account_id: &str, stream_key: &str) -> Result<()> {
    let sender = state.runtime.discord_gateway_sender(account_id).context("account is not connected")?;
    sender.send(json!({ "op": OP_STREAM_PING, "d": { "stream_key": stream_key } }).to_string())?;
    Ok(())
}

/// Fetches a Go Live stream's current preview thumbnail as a data URL.
///
/// Discord serves a JSON object `{ "url": "https://cdn.discordapp.com/..." }`
/// from `GET /streams/{stream_key}/preview?version={ms}` for any active stream
/// in a voice channel this account can see, even without joining the channel.
/// Fetching the image bytes here rather than handing the CDN URL straight to
/// the renderer keeps Tor/proxy routing intact and avoids expiring-link issues.
pub async fn fetch_stream_preview(state: &AppState, account_id: &str, stream_key: &str) -> Result<Option<String>> {
    use super::http::{bare_client_for, http_client_for, SendPaced, API_BASE};
    use base64::Engine;

    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let encoded_key: String = stream_key
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    let version = chrono::Utc::now().timestamp_millis();
    let api_url = format!("{API_BASE}/streams/{encoded_key}/preview?version={version}");

    let resp = http_client_for(&cfg.token)
        .get(&api_url)
        .header("Authorization", &cfg.token)
        .send_paced()
        .await
        .context("asking Discord for a stream preview")?;

    if !resp.status().is_success() {
        return Ok(None);
    }

    let body: Value = resp.read_json().await.context("reading stream preview answer")?;
    let Some(cdn_url) = body["url"].as_str().filter(|u| !u.is_empty()) else {
        return Ok(None);
    };

    let img_resp = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        bare_client_for(&cfg.token).get(cdn_url).send(),
    )
    .await
    .context("stream preview image timed out")?
    .context("fetching stream preview image")?;

    if !img_resp.status().is_success() {
        return Ok(None);
    }

    let content_type = img_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim)
        .filter(|ct| ct.starts_with("image/"))
        .unwrap_or("image/jpeg")
        .to_string();

    let bytes = img_resp.read_bytes(crate::net::body::PICTURE).await.context("reading stream preview image")?;
    if bytes.is_empty() {
        return Ok(None);
    }

    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Some(format!("data:{content_type};base64,{encoded}")))
}

/// The two halves of a stream's handshake, as they arrive.
///
/// The same shape the voice handshake uses and for the same reason: the
/// dispatch naming the stream and the one carrying its server arrive in
/// either order, and neither is usable alone.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct PendingStream {
    pub stream_key: Option<String>,
    pub rtc_server_id: Option<String>,
    /// The channel the stream itself is on, which STREAM_CREATE names apart
    /// from the conversation's. The end-to-end encrypted group is built from
    /// it.
    pub rtc_channel_id: Option<String>,
    pub endpoint: Option<String>,
    pub token: Option<String>,
    /// Whether Discord says the stream is paused - a stream created while
    /// nobody is watching starts paused, and sending into a paused stream is
    /// sending into nothing.
    pub paused: bool,
}

impl PendingStream {
    pub fn complete(&self) -> bool {
        self.stream_key.is_some() && self.endpoint.is_some() && self.token.is_some()
    }

    /// Takes in whatever a `STREAM_CREATE` or `STREAM_SERVER_UPDATE` said.
    ///
    /// Both may name the stream and only one carries the server, so this
    /// merges rather than replaces: a second dispatch that mentioned nothing
    /// new must not undo the first.
    pub fn absorb(&mut self, d: &Value) {
        if let Some(key) = d["stream_key"].as_str() {
            self.stream_key = Some(key.to_string());
        }
        if let Some(id) = d["rtc_server_id"].as_str() {
            self.rtc_server_id = Some(id.to_string());
        }
        if let Some(id) = d["rtc_channel_id"].as_str() {
            self.rtc_channel_id = Some(id.to_string());
        }
        if let Some(endpoint) = d["endpoint"].as_str().filter(|e| !e.is_empty()) {
            self.endpoint = Some(endpoint.to_string());
        }
        if let Some(token) = d["token"].as_str() {
            self.token = Some(token.to_string());
        }
        if let Some(paused) = d["paused"].as_bool() {
            self.paused = paused;
        }
    }
}

/// Where each account's half-built stream handshakes are kept, by stream key.
///
/// Process-wide rather than on the runtime for the same reason the voice
/// handshake's own store is: it exists only between two dispatches arriving
/// and the connection opening, and putting a transient of that kind in the
/// runtime means remembering to sweep it when an account goes.
fn pending() -> &'static std::sync::Mutex<std::collections::HashMap<String, PendingStream>> {
    static PENDING: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, PendingStream>>> =
        std::sync::OnceLock::new();
    PENDING.get_or_init(Default::default)
}

fn slot(account_id: &str, stream_key: &str) -> String {
    format!("{account_id}|{stream_key}")
}

/// Takes in one of the stream dispatches.
///
/// Ours and everybody else's arrive here: a `STREAM_CREATE` for somebody else
/// in the channel is how a client learns there is something to watch, and is
/// passed to frontends rather than acted on. Only this account's own stream
/// has a handshake to complete.
pub async fn note_stream(state: &AppState, account_id: &str, dispatch: &str, d: &Value) {
    // Logged whole, at a level somebody will actually be running with. None
    // of this is documented, so the first time a real stream goes past is the
    // only chance to see what Discord actually sends - and a dispatch read
    // once from a log beats a field guessed at twice.
    tracing::info!("discord[{account_id}]: {dispatch}");
    tracing::debug!("discord[{account_id}]: {dispatch} {}", redacted(d));

    let Some(stream_key) = d["stream_key"].as_str() else { return };
    let owner = StreamKey::owner(stream_key);
    let own = state.accounts.get_discord(account_id).map(|a| a.user_id);
    let mine = matches!((&owner, &own), (Some(o), Some(u)) if o == u);

    // Said to the window whoever it belongs to. A stream somebody else starts
    // is a thing to offer to watch; one of ours is a thing to show as live.
    state.events.emit(
        "discordStream",
        json!({
            "accountId": account_id,
            "streamKey": stream_key,
            "userId": owner,
            "own": mine,
            "paused": d["paused"].as_bool(),
            "viewers": d["viewer_ids"].as_array().map(|v| v.len()),
            "gone": false,
        }),
    );

    if !mine {
        // Somebody else's. Interesting only if this client asked to watch it,
        // in which case these are the two halves of the handshake to receive
        // it with.
        join_stream(state, account_id, stream_key, d).await;
        return;
    }
    // A connection is opened once per stream, not once per dispatch. Both
    // halves of the handshake stay in `pending`, so every later
    // STREAM_UPDATE - one arrives each time somebody starts or stops
    // watching - found a complete entry and opened a second connection with
    // the same voice session. Discord answers that by invalidating one of
    // them, which is where the 4006 in the log came from.
    //
    // "Has a live connection", not "is sending": a connection is up for
    // some seconds before its encryption group is ready to send, and a
    // STREAM_UPDATE in that gap - the other end of the call being told the
    // stream exists is enough - opened a duplicate that invalidated the first.
    if has_connection(account_id) || connecting(account_id, stream_key) {
        let mut all = pending().lock().unwrap();
        all.entry(slot(account_id, stream_key)).or_default().absorb(d);
        return;
    }
    let ready = {
        let mut all = pending().lock().unwrap();
        let entry = all.entry(slot(account_id, stream_key)).or_default();
        entry.absorb(d);
        entry.complete().then(|| entry.clone())
    };
    let Some(ready) = ready else {
        tracing::debug!("discord[{account_id}]: {dispatch} for {stream_key}, still waiting for the other half");
        return;
    };
    if !opening().lock().unwrap().insert(slot(account_id, stream_key)) {
        return;
    }
    tracing::info!("discord[{account_id}]: stream {stream_key} is ready to connect");

    // The account's own session, not a new one: a stream is one account in
    // one place sending a second thing, and it identifies with the session
    // the voice connection already made.
    let Some(session_id) = state.voice.session_id(account_id) else {
        tracing::warn!("discord[{account_id}]: a stream arrived with no voice session to attach it to");
        return;
    };
    let Some(user) = own else { return };
    // The server the stream is on, which is its own rather than the guild's.
    let server_id = ready
        .rtc_server_id
        .clone()
        .or_else(|| StreamKey::parse(stream_key).map(|k| k.guild_id.unwrap_or(k.channel_id)))
        .unwrap_or_default();

    match super::streamconn::connect(
        state,
        account_id,
        ready.endpoint.as_deref().unwrap_or_default(),
        ready.token.as_deref().unwrap_or_default(),
        &server_id,
        ready.rtc_channel_id.as_deref().unwrap_or_default(),
        &session_id,
        &user,
        super::streamconn::Role::Host,
        stream_key,
    )
    .await
    {
        Ok(super::streamconn::Connected::Sending(sender)) => {
            if sound_wanted(account_id) {
                sender.clone().start_audio(account_id.to_string());
            }
            senders().lock().unwrap().insert(account_id.to_string(), sender);
            state.events.emit(
                "discordStream",
                json!({ "accountId": account_id, "streamKey": stream_key, "own": true, "ready": true }),
            );
            // A stream created while nobody is watching starts paused, and
            // sending into a paused stream is sending into nothing - so this
            // says outright that there is a picture to have.
            let _ = set_paused(state, account_id, stream_key, false);
        }
        // Asked for as a host, so the other shape cannot arrive. Named
        // rather than caught by a wildcard, so adding a third role is a
        // compile error here instead of a silent no-op.
        Ok(super::streamconn::Connected::Watching(_)) => {
            tracing::error!("discord[{account_id}]: asked to host {stream_key} and got a viewer back");
        }
        Err(e) => {
            tracing::warn!("discord[{account_id}]: the stream connection failed: {e:#}");
            last_error().lock().unwrap().insert(account_id.to_string(), format!("{e:#}"));
            state.events.emit(
                "discordStream",
                json!({ "accountId": account_id, "streamKey": stream_key, "own": true, "error": e.to_string() }),
            );
        }
    }
    opening().lock().unwrap().remove(&slot(account_id, stream_key));
}

/// Streams whose connection is being opened right now.
///
/// A connection takes seconds to build - a UDP round trip and an encrypted
/// group forming - and dispatches keep arriving while it does. Without this,
/// the second one starts a second connection before the first has finished
/// becoming one.
fn opening() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static OPENING: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    OPENING.get_or_init(Default::default)
}

fn connecting(account_id: &str, stream_key: &str) -> bool {
    opening().lock().unwrap().contains(&slot(account_id, stream_key))
}

/// The live stream connections, by account.
///
/// One at a time: Discord's own client shares one screen, and a second stream
/// from one account would need a second connection and a second key for no
/// gain anybody has asked for.
fn senders() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<super::streamconn::StreamSender>>>
{
    static SENDERS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<super::streamconn::StreamSender>>>,
    > = std::sync::OnceLock::new();
    SENDERS.get_or_init(Default::default)
}

/// Whether this account has a stream connection up, whether or not its group
/// is ready yet.
fn has_connection(account_id: &str) -> bool {
    senders().lock().unwrap().get(account_id).is_some_and(|s| s.is_live())
}

/// Whether the next stream from each account carries the computer's sound.
fn sound() -> &'static std::sync::Mutex<std::collections::HashMap<String, bool>> {
    static SOUND: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, bool>>> = std::sync::OnceLock::new();
    SOUND.get_or_init(Default::default)
}

/// Says whether the stream about to start should carry sound. On unless said
/// otherwise, which is what Discord's own client does.
pub fn set_sound(account_id: &str, wanted: bool) {
    sound().lock().unwrap().insert(account_id.to_string(), wanted);
}

fn sound_wanted(account_id: &str) -> bool {
    sound().lock().unwrap().get(account_id).copied().unwrap_or(true)
}

/// What the next stream from each account is sent at, as chosen when it was
/// started.
fn qualities() -> &'static std::sync::Mutex<std::collections::HashMap<String, super::voiceconn::VideoQuality>> {
    static QUALITY: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, super::voiceconn::VideoQuality>>> =
        std::sync::OnceLock::new();
    QUALITY.get_or_init(Default::default)
}

pub fn set_quality(account_id: &str, quality: super::voiceconn::VideoQuality) {
    qualities().lock().unwrap().insert(account_id.to_string(), quality);
}

pub fn quality(account_id: &str) -> super::voiceconn::VideoQuality {
    qualities().lock().unwrap().get(account_id).copied().unwrap_or_default()
}

/// Puts one encoded frame on the wire.
///
/// The encoding happens in the window - Chromium has the encoders and this
/// process has none - so what arrives here is already a VP8 frame and all
/// that is left is to packetise, seal and send it. The same division the
/// Matrix calls draw from the other side.
pub async fn send_frame(account_id: &str, frame: &[u8], timestamp_micros: i64) -> Result<()> {
    let sender = senders().lock().unwrap().get(account_id).cloned();
    let sender = sender.context("no stream is running for this account")?;
    sender.send_frame(frame, timestamp_micros).await
}

/// Why the last attempt to open a stream connection failed, if it did.
///
/// Kept so the window can say it. "Discord never opened the stream" is true
/// and useless; the server's own refusal - a token it would not take, a
/// server it could not find - is the sentence somebody can act on.
fn last_error() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static ERRORS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    ERRORS.get_or_init(Default::default)
}

/// What went wrong last time, and clears it.
pub fn take_last_error(account_id: &str) -> Option<String> {
    last_error().lock().unwrap().remove(account_id)
}

/// Whether this account has a stream connection ready for frames.
///
/// Ready means the connection is up, not that its encrypted group has
/// formed. The group forms when somebody joins to watch - a stream nobody is
/// watching has nobody to agree keys with - so waiting for it before
/// encoding meant a stream started into an empty room gave up after twenty
/// seconds. Frames sent before the group exists are dropped by the sender,
/// and the next keyframe is two seconds behind the first viewer.
pub async fn sending(account_id: &str) -> bool {
    has_connection(account_id)
}

/// Closes the connection, without telling the gateway - `stop` does that.
pub fn close(account_id: &str) {
    if let Some(sender) = senders().lock().unwrap().remove(account_id) {
        sender.stop();
    }
    let prefix = format!("{account_id}|");
    opening().lock().unwrap().retain(|k| !k.starts_with(&prefix));
}

/// A dispatch with its credentials taken out.
///
/// `STREAM_SERVER_UPDATE` carries the token that opens the stream's
/// connection. It is exactly as much of a secret as a password, and a log is
/// the one place it must never be - so the field is replaced rather than
/// trimmed, which also leaves the log saying that there *was* one.
fn redacted(d: &Value) -> String {
    let mut copy = d.clone();
    if let Some(object) = copy.as_object_mut() {
        for secret in ["token", "access_token"] {
            if object.contains_key(secret) {
                object.insert(secret.to_string(), Value::from("<redacted>"));
            }
        }
    }
    copy.to_string()
}

/// A stream that has ended, ours or anybody's.
pub fn note_stream_gone(state: &AppState, account_id: &str, d: &Value) {
    tracing::info!("discord[{account_id}]: STREAM_DELETE");
    tracing::debug!("discord[{account_id}]: STREAM_DELETE {}", redacted(d));
    let Some(stream_key) = d["stream_key"].as_str() else { return };
    pending().lock().unwrap().remove(&slot(account_id, stream_key));
    state.events.emit(
        "discordStream",
        json!({
            "accountId": account_id,
            "streamKey": stream_key,
            "userId": StreamKey::owner(stream_key),
            "gone": true,
        }),
    );
}

/// Streams this client has asked to watch, by `account|key`.
///
/// Asked for and received are different things and arrive seconds apart: the
/// request goes out on the gateway, and the endpoint and token to connect
/// with come back as ordinary STREAM_CREATE and STREAM_SERVER_UPDATE
/// dispatches - the same ones that arrive for streams nobody here asked
/// about. This is what tells the two apart.
fn wanted() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static WANTED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    WANTED.get_or_init(Default::default)
}

/// The connections currently receiving a picture, by `account|key`.
fn watchers() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<super::streamconn::Watching>>>
{
    static WATCHERS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<super::streamconn::Watching>>>,
    > = std::sync::OnceLock::new();
    WATCHERS.get_or_init(Default::default)
}

/// Starts watching somebody else's stream.
///
/// Two steps that look like one from outside: the gateway is told this client
/// wants the stream, and the key is remembered so that the handshake coming
/// back for it is acted on rather than merely noted. Nothing is connected
/// here - the endpoint does not exist yet.
pub fn start_watching(state: &AppState, account_id: &str, stream_key: &str) -> Result<()> {
    if watchers().lock().unwrap().contains_key(&slot(account_id, stream_key)) {
        return Ok(());
    }
    wanted().lock().unwrap().insert(slot(account_id, stream_key));
    watch(state, account_id, stream_key)?;
    // What is already known about it, which after a STREAM_CREATE is the RTC
    // channel and after a second watch of the same stream may be everything.
    if let Some(held) = held(account_id, stream_key) {
        tracing::info!(
            "discord[{account_id}]: {stream_key} is already {}",
            if held.complete() { "fully described" } else { "partly described" }
        );
    }
    // Discord stops sending a stream nobody has said they are still there
    // for, so the ping goes out with the request rather than only on a timer.
    let _ = ping(state, account_id, stream_key);
    tracing::info!("discord[{account_id}]: asked to watch {stream_key}");
    Ok(())
}

/// Stops watching, and stops being counted as a viewer.
///
/// There is no "unwatch" on the gateway - a viewer leaves by no longer
/// pinging - so this closes the connection and forgets the request, and the
/// server drops this client from the stream's audience on its own.
pub fn stop_watching(account_id: &str, stream_key: &str) {
    let key = slot(account_id, stream_key);
    wanted().lock().unwrap().remove(&key);
    if let Some(watching) = watchers().lock().unwrap().remove(&key) {
        watching.stop();
        tracing::info!("discord[{account_id}]: stopped watching {stream_key}");
    }
    pending().lock().unwrap().remove(&key);
}

/// Opens the receiving end, once both halves of somebody else's handshake
/// have arrived.
async fn join_stream(state: &AppState, account_id: &str, stream_key: &str, d: &Value) {
    let key = slot(account_id, stream_key);
    // Kept before anything is decided, and whether or not this client has
    // asked to watch.
    //
    // The halves of somebody else's handshake do not arrive together or in
    // one order. STREAM_CREATE announces the stream to everybody in the call
    // the moment it starts - carrying the RTC channel, which is what the
    // end-to-end encrypted group is named after - and STREAM_SERVER_UPDATE
    // brings the endpoint and token, which only arrive after this client has
    // asked to watch. So the first of them lands seconds or minutes before
    // anybody presses anything.
    //
    // Discarding it until asked meant the RTC channel was gone by the time it
    // was wanted, and a group built on an empty channel name is one nobody
    // else is in: the connection would open, the picture would arrive, and
    // not one frame of it would decrypt.
    let ready = {
        let mut all = pending().lock().unwrap();
        let entry = all.entry(key.clone()).or_default();
        entry.absorb(d);
        entry.complete().then(|| entry.clone())
    };
    if !wanted().lock().unwrap().contains(&key) {
        return;
    }
    // Already receiving. Later dispatches for the same stream - one arrives
    // every time anybody starts or stops watching - must not open a second
    // connection on the same session, which the server answers by
    // invalidating one of them.
    if watchers().lock().unwrap().contains_key(&key) {
        return;
    }
    let Some(ready) = ready else { return };
    if !opening().lock().unwrap().insert(key.clone()) {
        return;
    }

    let outcome = open_viewer(state, account_id, stream_key, &ready).await;
    opening().lock().unwrap().remove(&key);
    match outcome {
        Ok(()) => {}
        Err(e) => {
            tracing::warn!("discord[{account_id}]: could not watch {stream_key}: {e:#}");
            state.events.emit(
                "discordStream",
                json!({ "accountId": account_id, "streamKey": stream_key, "own": false, "error": e.to_string() }),
            );
        }
    }
}

async fn open_viewer(state: &AppState, account_id: &str, stream_key: &str, ready: &PendingStream) -> Result<()> {
    // The same voice session the channel connection made. A stream is one
    // account in one place receiving a second thing, not a second login.
    let session_id = state.voice.session_id(account_id).context("there is no voice session to attach a viewer to")?;
    let user = state.accounts.get_discord(account_id).map(|a| a.user_id).context("no account")?;
    let owner = StreamKey::owner(stream_key)
        .and_then(|o| o.parse::<u64>().ok())
        .context("that stream key names nobody")?;
    let server_id = ready
        .rtc_server_id
        .clone()
        .or_else(|| StreamKey::parse(stream_key).map(|k| k.guild_id.unwrap_or(k.channel_id)))
        .unwrap_or_default();

    // Said out loud because it is the one thing that can be missing while
    // everything else looks right. The RTC channel names the encrypted group;
    // without it the connection opens, packets arrive, and nothing decrypts -
    // a failure that otherwise shows up only as a count of frames that would
    // not decrypt, minutes later.
    match ready.rtc_channel_id.as_deref() {
        Some(channel) => tracing::info!(
            "discord[{account_id}]: watching {stream_key} on {} via rtc channel {channel}",
            ready.endpoint.as_deref().unwrap_or("nowhere")
        ),
        None => tracing::warn!(
            "discord[{account_id}]: {stream_key} never named an rtc channel - its group cannot be joined, so nothing will decrypt"
        ),
    }

    let connected = super::streamconn::connect(
        state,
        account_id,
        ready.endpoint.as_deref().unwrap_or_default(),
        ready.token.as_deref().unwrap_or_default(),
        &server_id,
        ready.rtc_channel_id.as_deref().unwrap_or_default(),
        &session_id,
        &user,
        super::streamconn::Role::Viewer { owner },
        stream_key,
    )
    .await?;
    match connected {
        super::streamconn::Connected::Watching(watching) => {
            watchers().lock().unwrap().insert(slot(account_id, stream_key), watching);
            state.events.emit(
                "discordStream",
                json!({ "accountId": account_id, "streamKey": stream_key, "own": false, "watching": true }),
            );
            Ok(())
        }
        // Asked for as a viewer, so this cannot arrive - named rather than
        // ignored so a third role is a compile error rather than silence.
        super::streamconn::Connected::Sending(_) => Err(anyhow::anyhow!("asked to watch {stream_key} and got a sender back")),
    }
}

/// What is known about one of this account's streams, if anything.
pub fn held(account_id: &str, stream_key: &str) -> Option<PendingStream> {
    pending().lock().unwrap().get(&slot(account_id, stream_key)).cloned()
}

/// Forgets everything held for an account.
pub fn forget(account_id: &str) {
    let prefix = format!("{account_id}|");
    pending().lock().unwrap().retain(|k, _| !k.starts_with(&prefix));
    close(account_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key is what every later frame names the stream by, and a viewer
    /// sends it back verbatim - so the two shapes have to be exact.
    #[test]
    fn a_key_says_which_kind_of_conversation_it_is() {
        let in_guild = StreamKey {
            guild_id: Some("111".into()),
            channel_id: "222".into(),
            user_id: "333".into(),
        };
        assert_eq!(in_guild.to_wire(), "guild:111:222:333");

        let in_dm = StreamKey { guild_id: None, channel_id: "222".into(), user_id: "333".into() };
        assert_eq!(in_dm.to_wire(), "call:222:333");

        // And back again, unchanged.
        assert_eq!(StreamKey::parse("guild:111:222:333"), Some(in_guild));
        assert_eq!(StreamKey::parse("call:222:333"), Some(in_dm));
    }

    /// A roster only ever wants the owner, and asking for it must not depend
    /// on knowing which shape the key is.
    #[test]
    fn the_owner_comes_out_of_either_shape() {
        assert_eq!(StreamKey::owner("guild:111:222:333").as_deref(), Some("333"));
        assert_eq!(StreamKey::owner("call:222:333").as_deref(), Some("333"));
        assert_eq!(StreamKey::owner("nonsense"), None);
    }

    /// Anything else names a stream nobody has, and is better refused than
    /// half-read - a key with an empty field parses as a key to a channel
    /// called "".
    #[test]
    fn a_malformed_key_is_not_a_key() {
        assert_eq!(StreamKey::parse(""), None);
        assert_eq!(StreamKey::parse("guild:111:222"), None, "too few parts for a guild");
        assert_eq!(StreamKey::parse("call:222:333:444"), None, "too many for a call");
        assert_eq!(StreamKey::parse("guild::222:333"), None, "an empty guild id");
        assert_eq!(StreamKey::parse("call:222:"), None, "an empty user id");
        assert_eq!(StreamKey::parse("stream:222:333"), None, "a prefix that is neither");
    }

    /// The two dispatches arrive in either order and neither is usable
    /// alone, so absorbing one must not undo the other.
    #[test]
    fn the_two_halves_of_a_handshake_merge_in_either_order() {
        let created = json!({ "stream_key": "call:222:333", "rtc_server_id": "rtc-9", "paused": true });
        let server = json!({ "stream_key": "call:222:333", "endpoint": "eu.discord.media", "token": "t0k" });

        let mut first = PendingStream::default();
        first.absorb(&created);
        assert!(!first.complete(), "a stream with no server to reach is not ready");
        first.absorb(&server);
        assert!(first.complete());

        let mut second = PendingStream::default();
        second.absorb(&server);
        second.absorb(&created);
        assert_eq!(first, second, "the order the two arrive in cannot matter");

        // A stream created while nobody is watching starts paused, and
        // sending into a paused stream is sending into nothing.
        assert!(first.paused);

        // A later dispatch mentioning nothing new leaves what is held alone.
        let mut held = first.clone();
        held.absorb(&json!({}));
        assert_eq!(held, first);

        // An empty endpoint is Discord saying the server has gone away, not
        // an endpoint called "".
        let mut dropped = first.clone();
        dropped.absorb(&json!({ "endpoint": "" }));
        assert_eq!(dropped.endpoint, first.endpoint);
    }
    /// The stream server's token opens the stream's connection and is as
    /// much of a secret as a password. A log is the one place it must never
    /// reach - and the field is replaced rather than removed, so the log
    /// still says there was one.
    #[test]
    fn a_logged_dispatch_has_no_token_in_it() {
        let d = json!({
            "stream_key": "call:222:333",
            "endpoint": "eu.discord.media",
            "token": "a-real-secret",
            "paused": false
        });
        let line = redacted(&d);
        assert!(!line.contains("a-real-secret"), "{line}");
        assert!(line.contains("<redacted>"), "{line}");
        // And everything that is not a secret survives, or the log says
        // nothing worth reading.
        assert!(line.contains("call:222:333"), "{line}");
        assert!(line.contains("eu.discord.media"), "{line}");
        assert!(line.contains("paused"), "{line}");

        // A dispatch with nothing to hide is unchanged apart from key order.
        let plain = json!({ "stream_key": "call:1:2" });
        assert!(!redacted(&plain).contains("redacted"));
    }

}

/// The best stream an account may send.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamLimit {
    pub max_height: u32,
    pub max_framerate: u32,
    /// Whether the capture's own size may be sent unscaled.
    pub source: bool,
}

/// What Discord's own client offers each tier. `premium_type` 0 is none and
/// 3 is Nitro Basic, neither of which buys a better stream than 720p30; 1 is
/// Nitro Classic, 1080p60; 2 is Nitro, the source at 60.
pub fn stream_limit(premium_type: u8) -> StreamLimit {
    match premium_type {
        2 => StreamLimit { max_height: 2160, max_framerate: 60, source: true },
        1 => StreamLimit { max_height: 1080, max_framerate: 60, source: false },
        _ => StreamLimit { max_height: 720, max_framerate: 30, source: false },
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn an_account_without_nitro_streams_at_720p30() {
        assert_eq!(stream_limit(0), StreamLimit { max_height: 720, max_framerate: 30, source: false });
        // Nitro Basic does not include a better stream.
        assert_eq!(stream_limit(3), stream_limit(0));
        assert_eq!(stream_limit(1).max_height, 1080);
        assert!(stream_limit(2).source);
    }
}
