use crate::accounts::irc_account_to_json;
use crate::model::{self, Account, Attachment, Buffer, Embed, Message, ReplyPreview};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// How long a connection has to have stayed up for its retry wait to start
/// again from the beginning - see `Runtime::next_retry_delay`.
const HELD_CONNECTION: std::time::Duration = std::time::Duration::from_secs(60);

/// What somebody is doing in a voice channel, beyond being in it.
///
/// All four ride on the voice state itself - Discord sends no separate
/// dispatch for starting a screen share or turning a camera on, so a voice
/// state that is thrown away except for its channel id is a screen share
/// nobody can be told about.
///
/// `streaming` is Go Live, a screen or window shared into the channel.
/// `video` is a camera. They are independent: somebody can do both, and the
/// two look nothing alike to the person watching.
/// One voice channel of a guild, as listed for joining.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceChannelEntry {
    pub id: String,
    pub name: String,
    /// 0 is no limit.
    pub user_limit: u64,
    /// The heading it is under, by the name the guild's text channels carry as theirs (`Buffer::category`), and its
    /// place in the list, in the same numbers as theirs (`Buffer::position`).
    pub category: Option<String>,
    pub position: i64,
    /// A stage (type 13): speakers and an audience, rather than a room
    /// everybody talks in.
    pub stage: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceFlags {
    pub streaming: bool,
    pub video: bool,
    pub muted: bool,
    pub deafened: bool,
    /// On a stage: in the audience, which Discord calls suppressed. Off a
    /// stage nobody is.
    pub suppressed: bool,
    /// On a stage: has asked to speak and not yet been answered.
    pub hand_raised: bool,
}

impl VoiceFlags {
    /// Reads the four flags off a voice state as Discord sends it.
    pub fn from_voice_state(d: &Value) -> Self {
        Self {
            streaming: d["self_stream"].as_bool().unwrap_or(false),
            video: d["self_video"].as_bool().unwrap_or(false),
            // Either kind of mute counts. A server mute and muting yourself
            // are different in who can undo them and identical in whether
            // anything is audible, and this says whether anything is audible.
            muted: d["self_mute"].as_bool().unwrap_or(false) || d["mute"].as_bool().unwrap_or(false),
            deafened: d["self_deaf"].as_bool().unwrap_or(false) || d["deaf"].as_bool().unwrap_or(false),
            suppressed: d["suppress"].as_bool().unwrap_or(false),
            hand_raised: d["request_to_speak_timestamp"].as_str().is_some(),
        }
    }
}

/// What one Discord account has said about notifications in one guild - or,
/// under the key "@me", in its direct messages.
///
/// The guild's own settings and its channel overrides are one thing because
/// Discord sends them as one: the whole entry arrives together and replaces
/// what was there, so holding half of it separately would be holding a half
/// that can go stale on its own.
#[derive(Clone, Debug, Default)]
pub struct DiscordMute {
    /// The guild itself. A muted guild silences everything under it.
    pub muted: bool,
    /// What the guild as a whole is set to tell this account about, in
    /// Discord's own numbers: 0 everything, 1 mentions only, 2 nothing.
    pub level: Option<i64>,
    /// channel id -> the setting given to that channel on its own.
    pub channels: HashMap<String, DiscordChannelNotify>,
}

/// One channel's override. Discord's client treats a muted guild as silencing
/// everything in it - an unmuted channel inside one is still quiet - so the
/// guild's mute and the channel's are read as an "or" rather than the channel
/// overruling the guild.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscordChannelNotify {
    pub muted: bool,
    /// 0 everything, 1 mentions only, 2 nothing, and 3 - or nothing - for "use
    /// the server's".
    pub level: Option<i64>,
}

fn discord_level(number: Option<i64>) -> crate::notify::NotifyLevel {
    use crate::notify::NotifyLevel;
    match number {
        Some(0) => NotifyLevel::All,
        Some(1) => NotifyLevel::Mentions,
        // Told of nothing is a mute in all but the word.
        Some(2) => NotifyLevel::Mute,
        _ => NotifyLevel::Default,
    }
}

impl DiscordMute {
    /// What a channel here is set to, and what that comes to.
    ///
    /// The first is what a menu ticks: this channel's own setting, or
    /// "default" while it has none. The second decides what announces, and it
    /// differs only where the server speaks for a channel that has not: a
    /// muted server, or one set to tell this account of nothing, silences it.
    /// A server set to everything is *not* carried down. Discord stores that
    /// number for every server somebody never changed, and treating it as
    /// "notify about everything" would turn a quiet client loud in every
    /// channel of every server the moment this was read.
    pub fn levels(&self, channel_id: &str) -> (crate::notify::NotifyLevel, crate::notify::NotifyLevel) {
        use crate::notify::NotifyLevel;
        let own = self.channels.get(channel_id).copied().unwrap_or_default();
        // A timed mute that has run out was already read as no mute - see
        // `mutes::parse_entry` - so by here it is one or it is not.
        let shown = if own.muted { NotifyLevel::Mute } else { discord_level(own.level) };
        let applies = if self.muted || self.level == Some(2) && shown == NotifyLevel::Default { NotifyLevel::Mute } else { shown };
        (shown, applies)
    }
}

/// A file somebody has offered, from the moment it is offered to the moment
/// it is on disk or has failed.
#[derive(Clone, Debug)]
pub struct DccTransfer {
    pub id: String,
    pub account_id: String,
    /// Which way it is going. Sending and receiving share everything except
    /// this and who the other person is, so they share a list too - what
    /// somebody wants to see is "my transfers", not two of them.
    pub outgoing: bool,
    /// Who offered it, or who it is being sent to.
    pub from: String,
    /// What we would call it on disk - already made safe.
    pub file_name: String,
    /// What they called it. Shown alongside where the two differ, so a name
    /// that had to be changed is visible rather than silently substituted.
    pub raw_name: String,
    pub size: u64,
    pub received: u64,
    /// Bytes a second over the last interval, while it is running.
    pub rate: u64,
    pub state: DccState,
    /// Set once it is on disk.
    pub path: Option<String>,
    /// Why it failed, or why it was refused.
    pub error: Option<String>,
    /// What this row is. A DCC file and a conversation export are different
    /// enough to describe differently and alike enough to belong in one list:
    /// both are a long job with a size, a rate and a way to stop it, and what
    /// somebody wants is "what is moving", not two panels of it.
    pub kind: TransferKind,
    /// Raised to stop a transfer that is already running.
    pub cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Raised to hold a transfer where the work can be put down and picked
    /// up again. A DCC socket cannot; an export between pages can.
    pub paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The offer itself, kept so accepting does not have to read anything
    /// off the network a second time. Dropped once it is settled.
    pub offer: Option<crate::backend::irc::dcc::DccSend>,
    /// When it started, so the order survives being written down and read
    /// back - a list kept only in memory can rely on its own order, and one
    /// that outlives the process cannot.
    pub started_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TransferKind {
    /// A file over DCC - see backend/irc/dcc.rs.
    #[default]
    Dcc,
    /// A conversation written to disk - see export.rs.
    Export,
}

impl TransferKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TransferKind::Dcc => "dcc",
            TransferKind::Export => "export",
        }
    }

    /// Anything unrecognised is a DCC file, which is what every row written
    /// before this field existed is.
    pub fn from_str(s: &str) -> Self {
        match s {
            "export" => TransferKind::Export,
            _ => TransferKind::Dcc,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DccState {
    /// Waiting on an answer - or, when sending, waiting for them to accept.
    Offered,
    Receiving,
    Sending,
    /// Put down, and able to be picked up again. Only reachable for work
    /// that can be resumed - see `TransferKind::Export`.
    Paused,
    Done,
    Declined,
    Failed,
}

impl DccState {
    /// The inverse of `as_str`, for a transfer read back from disk.
    ///
    /// Anything unrecognised is treated as failed rather than as still
    /// running: a state this version does not know about came from another
    /// one, and a row that cannot be acted on should not look live.
    pub fn from_str(s: &str) -> Self {
        match s {
            "done" => DccState::Done,
            "declined" => DccState::Declined,
            _ => DccState::Failed,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DccState::Offered => "offered",
            DccState::Receiving => "receiving",
            DccState::Sending => "sending",
            DccState::Paused => "paused",
            DccState::Done => "done",
            DccState::Declined => "declined",
            DccState::Failed => "failed",
        }
    }

    /// Still going, so it counts against the concurrency limit.
    pub fn active(self) -> bool {
        matches!(self, DccState::Offered | DccState::Receiving | DccState::Sending)
    }
}

/// How many transfers are remembered at once.
///
/// The finished ones are kept only so the list has some history in it; a
/// person who wants the file wants the file, not a ledger.
pub const DCC_KEEP: usize = 100;

/// How many unanswered offers one person may have outstanding.
///
/// Without this, anybody who can message you can put an unbounded queue of
/// prompts on your screen, which is a nuisance at best and a way to hide a
/// real prompt among fifty fake ones at worst.
const DCC_PENDING_PER_NICK: usize = 3;

/// The most channels one network's directory keeps: past what anybody scrolls, and a bound on memory.
const IRC_DIRECTORY_LIMIT: usize = 150_000;

/// A channel the server has told us about, for the directory `/list` builds.
#[derive(Clone, Debug, serde::Serialize)]
pub struct IrcChannelListing {
    pub name: String,
    pub users: u32,
    pub topic: String,
}

/// One Kick channel this daemon is watching.
#[derive(Clone, Debug)]
pub struct KickChannel {
    pub slug: String,
    /// Kick's own numeric id for the channel, which is what its history
    /// endpoint is keyed by - the handle answers that path with a 500.
    pub channel_id: u64,
    /// Where the next page of history continues from, or None if the start
    /// has been reached or nothing has been asked for yet.
    pub history_cursor: Option<String>,
    /// The room the websocket subscribed to and messages are posted to.
    pub chatroom_id: u64,
    /// Whether this account is subscribed to this streamer, which decides
    /// only which emotes the picker offers - see backend::kick::emotes.
    pub subscribed: bool,
    /// How the chat is restricted right now. Parsed from the channel on join
    /// and kept current by the chatroom-updated event, so a refused message
    /// can be explained before it is written rather than after.
    pub followers_only: bool,
    pub subscribers_only: bool,
    /// Seconds somebody must wait between messages, where slow mode is on.
    pub slow_seconds: Option<u32>,
    pub emotes: Vec<crate::backend::kick::api::Emote>,
}

/// Somebody in a voice channel, as a call view needs them.
///
/// A struct rather than the tuple this used to be: it grew a picture, and a
/// four-field tuple whose third element is an optional URL is the kind of
/// thing that gets passed in the wrong order once and then silently shows
/// everyone the same face.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceRosterEntry {
    pub user_id: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub flags: VoiceFlags,
}

/// Where somebody is, and what they are doing there.
#[derive(Clone, Debug)]
struct VoicePresence {
    channel_id: String,
    flags: VoiceFlags,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    Disconnected,
    Connecting,
    Connected,
    /// Distinct from Disconnected: the saved credential itself was
    /// rejected (confirmed for Discord's gateway close code 4004 - a
    /// revoked/invalidated token, not a network hiccup), so retrying with
    /// the same stored credential can never succeed. The retry loop stops
    /// entirely rather than backing off and trying again (see
    /// backend/discord/gateway.rs's run_gateway_with_retry) - the only way out is
    /// a fresh login, which upserts the existing account in place (same
    /// account id, same buffers/scrollback) rather than creating a new one.
    AuthFailed,
}

impl ConnState {
    fn as_str(&self) -> &'static str {
        match self {
            ConnState::Disconnected => "disconnected",
            ConnState::Connecting => "connecting",
            ConnState::Connected => "connected",
            ConnState::AuthFailed => "auth_failed",
        }
    }
}

/// Per-connected-account handle the RPC layer uses to act on a live IRC
/// connection (join/part/send) - see backend/irc/connect.rs for what populates
/// this. `nick` is the *current* nick: it follows every `NICK` of our own,
/// whether typed, or forced by the server (Ergo renames a connection to its
/// account name on login).
pub struct IrcHandle {
    pub sender: irc::client::Sender,
    pub nick: String,
    /// What to say on the way out.
    ///
    /// Carried on the handle rather than looked up when the connection is
    /// torn down, because the two places that end one - `disconnect` and
    /// `reset_connection` - have an account id and no view of its config, and
    /// both used to send an empty QUIT. The account's own message was stored,
    /// settable from two places, and never reached the wire.
    pub quit_message: String,
}

/// A Matrix poll as the runtime keeps it: the question, its answers as
/// (id, label), and whether it has been ended.
pub type MatrixPoll = (String, Vec<(String, String)>, bool);

/// One reaction seen on a Matrix message: what it is on, and who sent it.
struct ReactionEvent {
    buffer_id: String,
    msg_id: String,
    emoji: String,
    is_me: bool,
    sender: String,
}

/// Notifications held for an account: only these conversations (by remote id), and mentions if `mentions`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quiet {
    pub allowed: Vec<String>,
    pub mentions: bool,
}

/// Live, in-memory state that sits alongside the persisted AccountStore:
/// connection state per account, active IRC senders, and the buffer
/// registry. Mirrors what libpurple itself tracked at runtime
/// (purple_accounts_get_all()/purple_get_conversations()) that nobilis's C
/// version queried directly - here it's ours to maintain explicitly.
pub struct Runtime {
    conn_states: Mutex<HashMap<String, ConnState>>,
    /// When each account last became connected - so a retry loop can tell a
    /// connection that held from one that fell straight over. See
    /// `connection_lasted`.
    connected_at: Mutex<HashMap<String, std::time::Instant>>,
    irc_handles: Mutex<HashMap<String, IrcHandle>>,
    buffers: Mutex<HashMap<String, Buffer>>,
    /// Rail entries by group id - Discord guilds, Matrix spaces, and the
    /// account-level entry every other protocol gets. Held here rather than
    /// per-backend so listBufferGroups is one lookup regardless of protocol.
    buffer_groups: Mutex<HashMap<String, crate::model::BufferGroup>>,
    /// Buffers and rail entries put back from the last run's layout and not
    /// yet seen again from their service - see restore_layout. Cleared as the
    /// backends recreate them; what is left once an account has connected
    /// and gone quiet went away while the daemon was not running.
    restored_buffers: Mutex<HashMap<String, ()>>,
    restored_groups: Mutex<HashMap<String, ()>>,
    /// When each account last had something confirmed, so pruning waits for
    /// a backend to finish listing rather than racing it.
    layout_confirmed: Mutex<HashMap<String, std::time::Instant>>,
    /// Registered the instant a connection task is spawned - before there's
    /// any IrcHandle/Sender to gracefully QUIT with. Lets setAccountConnected
    /// (and removeAccount) actually stop a connection attempt that's still
    /// stuck in DNS/TCP/TLS/registration, not just an already-connected one.
    task_handles: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Timestamp of the last connection *attempt* per account (IRC only
    /// for now) - a real IRC network's own anti-flood/throttling can
    /// silently drop new connection attempts for a while after too many
    /// in quick succession from the same source, which manifests as a
    /// TCP connect that just hangs (confirmed live: disconnecting and
    /// immediately reconnecting a couple of times in a row was enough to
    /// trigger it against both Libera and Rizon). This isn't something a
    /// bigger timeout fixes - the fix is not re-triggering it, by pacing
    /// out attempts on our own end. See backend/irc/connect.rs's spawn().
    last_connect_attempt: Mutex<HashMap<String, std::time::Instant>>,
    /// Guards against a real race: disconnect() on an already-connected
    /// account only sends QUIT and returns immediately - it does not wait
    /// for (or synchronously clean up after) the old task actually
    /// exiting, since that only happens once the server closes the
    /// connection in response. If the user reconnects before that old
    /// task finishes unwinding, spawn() starts a genuinely new task while
    /// the old one is still alive; when the old one *does* finally exit,
    /// its own cleanup (set state to Disconnected, remove the handles)
    /// would otherwise blindly stomp on whatever the new connection has
    /// since set up, by account_id alone with no way to tell old from
    /// new. Each spawn() takes a fresh generation number, and cleanup
    /// only actually applies if its generation is still the current one.
    connect_generation: Mutex<HashMap<String, u64>>,
    /// Accounts that are meant to be connected right now.
    ///
    /// IRC reconnects on its own, and a retry loop needs to tell "the
    /// connection dropped" from "somebody switched this account off" -
    /// which look identical from inside the loop, because disconnect() on a
    /// connected account only sends QUIT and returns. The session then ends
    /// the same way a dead link does, and without this the account would
    /// come straight back up seconds after being turned off.
    wants_connected: Mutex<std::collections::HashSet<String>>,
    /// Rooms this account has been invited to and not yet answered, by
    /// account id. Held rather than turned straight into buffers: an invite
    /// is not a room you are in, has none of its history, and answering it
    /// is a decision somebody has to make.
    matrix_invites: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// Guilds this account could not speak in when it connected, by group id.
    ///
    /// Kept apart from the flag on the rail entry, which is about what to
    /// show. This is about what still needs doing: the entry's flag is
    /// cleared the moment the rules are agreed to, so the channel list -
    /// which is rebuilt when Discord confirms the change - would have nothing
    /// left to tell it the rebuild was owed.
    discord_gated: Mutex<std::collections::HashSet<String>>,
    /// Guilds whose channel list is being re-read, and whether another
    /// change arrived while it was. Role edits and permission changes come
    /// in bursts - a server being rearranged emits one event per channel -
    /// and each is two requests, so they collapse into one pass and a single
    /// follow-up that sees the settled result.
    discord_resync: Mutex<HashMap<String, bool>>,
    /// This account's own roles per guild, as last seen.
    ///
    /// Kept only to tell a member update that matters from one that does
    /// not: roles decide which channels are permitted, and a nickname change
    /// arrives on the same event and decides nothing.
    discord_own_roles: Mutex<HashMap<String, Vec<String>>>,
    /// guild id -> its roles, as the gateway last described them.
    ///
    /// The gateway task keeps its own copy for permission checks; this one
    /// exists so anything outside that task - a profile lookup, say - can
    /// turn a member's role ids into names and into whether they moderate.
    discord_guild_roles: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// Guild id -> the id of whoever owns it.
    discord_guild_owners: Mutex<HashMap<String, String>>,
    /// (guild id, user id) -> that person's membership of the guild.
    ///
    /// Learned from the member window, which is the only place a user token
    /// ever sees it: the profile endpoint refuses anybody this account has no
    /// relationship with, and the members endpoint is closed to user tokens
    /// entirely. So "when did they join" is knowable for whoever has been on
    /// screen, and honestly absent for everybody else.
    discord_members: Mutex<HashMap<(String, String), serde_json::Value>>,
    /// Per (account, room) pagination token for reading older history.
    matrix_back_tokens: Mutex<HashMap<(String, String), String>>,
    /// A guild channel's member window in Discord's own order, by buffer.
    ///
    /// Kept beside the presence snapshot rather than instead of it because
    /// the two are ordered differently on purpose: the snapshot is sorted
    /// for reading, and Discord's incremental ops address this one by index,
    /// so sorting it would make every INSERT and DELETE land on the wrong
    /// person.
    discord_member_windows: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// Last-known member list per buffer (the same JSON shape presenceChange
    /// events carry) - presenceChange itself is only ever *pushed* on a
    /// join/part/namreply, so a client subscribing afterward (reopening a
    /// buffer, or a fresh UI session entirely) would otherwise see an empty
    /// userlist until the next incremental change. Keeping the current
    /// snapshot here lets subscribe() replay it immediately - see
    /// rpc/methods.rs's subscribe handler.
    presence: Mutex<HashMap<String, serde_json::Value>>,
    /// How many people a roster stands for, where that is more than it lists.
    ///
    /// Kick's roster is the most recent speakers and is cut off to something
    /// a window can draw, while the count of everybody who has spoken keeps
    /// going. Beside the snapshot above so that a window opened later is told
    /// it as well.
    presence_total: Mutex<HashMap<String, usize>>,
    /// Generic (protocol-agnostic) "what's my own display name on this
    /// account" - record_message's highlight check needs this for every
    /// backend, not just IRC (which already tracked it per-connection via
    /// IrcHandle.nick/irc_current_nick well before Discord existed).
    own_identity: Mutex<HashMap<String, String>>,
    /// Discord-specific: buffer id -> channel snowflake. Discord buffer
    /// *names* are human-friendly ("guild/#general", a DM recipient's
    /// username) for display, but sending requires the actual channel id -
    /// this is the only place that mapping is kept (IRC has no equivalent
    /// need since its buffer name already *is* the protocol target).
    discord_channels: Mutex<HashMap<String, String>>,
    /// Account id -> the gateway session it is on, for interactions.
    discord_gateway_sessions: Mutex<HashMap<String, String>>,
    /// Conversations currently ringing this machine, buffer id -> (account,
    /// channel).
    ///
    /// Kept here rather than left to each frontend because a ring outlives
    /// any one of them: the daemon stays connected while the window is shut,
    /// so a client opening mid-ring has to be able to ask what is ringing
    /// rather than having missed the event that said so.
    ringing_calls: Mutex<HashMap<String, (String, String)>>,
    /// Discord-specific: buffer id -> guild snowflake, for a guild channel
    /// only (absent entirely for a DM buffer, which has no guild). Only
    /// consumer is message_link's "open this message in a real Discord
    /// client" deep link (see rpc/methods.rs's getDiscordMessageLink) -
    /// the fallback for an attachment link whose signature expired, since
    /// this backend has no way to silently re-sign one itself (see
    /// backend/discord/messages.rs's message_link doc comment).
    discord_guild_id: Mutex<HashMap<String, String>>,
    /// Guards backend::discord::extend_history against running twice at
    /// once for the same buffer - getBacklog can be called concurrently by
    /// more than one connected client (this project runs one ChatView
    /// instance per screen plus the popout window, all independently
    /// connected - see the QR-login multi-instance bug for how that bit
    /// once already), and without this a double-fetch would insert the
    /// same page of Discord history twice (no per-message dedup here).
    discord_history_inflight: Mutex<HashSet<String>>,
    /// Discord-specific: buffer id -> that channel's guild's usable custom
    /// emoji ({id, name, animated}) - see backend/discord/guilds.rs's
    /// register_guild_channels, populated straight from GUILD_CREATE with
    /// no extra request needed. Empty/absent for IRC and any Discord DM.
    discord_buffer_emojis: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// Everything an account can send, by where it came from - see
    /// `emoji_catalogue`. Keyed account id -> source id -> the source.
    ///
    /// Separate from `discord_buffer_emojis`, which answers "what does this
    /// channel own". This answers "what can this account send", and they are
    /// different questions on every service: Discord Nitro reaches every
    /// guild's emoji from anywhere, and a Kick subscription reaches that
    /// channel's emotes across the whole site.
    emoji_catalogue: Mutex<HashMap<String, std::collections::BTreeMap<String, crate::model::EmojiSource>>>,
    /// Whether this account's subscription lets it use emoji away from where
    /// they live - Discord Nitro. Absent means no.
    emoji_unrestricted: Mutex<std::collections::HashSet<String>>,
    /// A live stage's topic, by (account, stage channel).
    discord_stage_topics: Mutex<HashMap<(String, String), String>>,
    /// Each Discord account's `premium_type`, as READY gave it.
    discord_premium: Mutex<HashMap<String, u8>>,
    /// The order and folders each Discord account keeps its servers in: see backend/discord/folders.rs.
    discord_arrangements: Mutex<HashMap<String, crate::backend::discord::folders::Arrangement>>,
    /// When a Discord account joined each of its servers, by (account, guild).
    discord_joined: Mutex<HashMap<(String, String), String>>,
    /// The folders a service keeps an account's rail entries in, as the window draws them. Saved with the layout, so
    /// that a start shows them before the account has connected.
    rail_folders: Mutex<HashMap<String, Vec<Value>>>,
    /// Which Kick livestreams each account is claiming to watch, by buffer -
    /// see backend/kick/watch.rs.
    kick_watching: Mutex<HashMap<String, crate::backend::kick::watch::Watching>>,
    /// Matrix emoticons by shortcode, for the send path - see
    /// backend/matrix/stickers.rs's `inline_emoticons`.
    matrix_emoticons: Mutex<HashMap<String, std::collections::BTreeMap<String, String>>>,
    /// Discord-specific: account id -> friends list ({userId, username,
    /// globalName, avatarUrl, status}), seeded from READY's `relationships`
    /// (type 1 = friend) + `presences`, kept current by live PRESENCE_UPDATE
    /// dispatches - see backend/discord/gateway.rs's READY and
    /// backend/discord/presence.rs's PRESENCE_UPDATE handling.
    /// Read synchronously by listDiscordFriends (no network round trip
    /// needed at query time, unlike Matrix's listMatrixDevices).
    discord_friends: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// One per connected Kick account, since one websocket carries every
    /// channel that account watches - see backend::kick's module doc.
    kick_senders: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<crate::backend::kick::Command>>>,
    twitch_senders: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<crate::backend::twitch::Command>>>,
    /// Whether this account may moderate each Twitch channel it has open, as Twitch last said.
    twitch_rights: Mutex<HashMap<String, bool>>,
    /// Each connected Steam account's connection, by account id: how a message
    /// or a status change reaches Steam from outside the connection's own task.
    steam_links: Mutex<HashMap<String, crate::backend::steam::link::Link>>,
    /// A connected Telegram account's client, by account id (see backend/telegram).
    telegram_handles: Mutex<HashMap<String, crate::backend::telegram::Handle>>,
    /// A connected Stoat account's client, by account id (see backend/stoat).
    stoat_handles: Mutex<HashMap<String, crate::backend::stoat::Handle>>,
    /// A connected Fluxer account's client, by account id (see backend/fluxer).
    fluxer_handles: Mutex<HashMap<String, crate::backend::fluxer::Handle>>,
    /// A connected Mattermost account's client, by account id (see backend/mattermost).
    mattermost_handles: Mutex<HashMap<String, crate::backend::mattermost::Handle>>,
    /// A connected Rocket.Chat account's client, by account id (see backend/rocketchat).
    rocketchat_handles: Mutex<HashMap<String, crate::backend::rocketchat::Handle>>,
    googlechat_handles: Mutex<HashMap<String, crate::backend::googlechat::Handle>>,
    /// A connected Slack account's client, by account id (see backend/slack).
    slack_handles: Mutex<HashMap<String, crate::backend::slack::Handle>>,
    /// A connected Signal account's way to its thread, by account id (see backend/signal).
    signal_handles: Mutex<HashMap<String, crate::backend::signal::Handle>>,
    /// A connected XMPP account's stream, by account id (see backend/xmpp).
    xmpp_handles: Mutex<HashMap<String, crate::backend::xmpp::Handle>>,
    /// Who has asked to be a Steam account's friend, and who it has asked:
    /// what the window is shown on the account's page, kept so a window opened
    /// after the request arrived can still be told.
    steam_requests: Mutex<HashMap<String, serde_json::Value>>,
    /// What is known about each watched Kick channel, by buffer id.
    kick_channels: Mutex<HashMap<String, KickChannel>>,
    /// buffer id -> what that Kick channel is broadcasting, as last asked.
    ///
    /// Kept so a window opening the channel can be told at once, rather than
    /// waiting for the stream to start or stop before the header says
    /// anything.
    kick_streams: Mutex<HashMap<String, serde_json::Value>>,
    /// When each channel was last asked about directly, so opening twenty
    /// buffers at once does not become twenty channel fetches at once.
    kick_stream_fetched: Mutex<HashMap<String, std::time::Instant>>,
    /// The polls and predictions on screen, by conversation and kind.
    ///
    /// Not Kick's alone any more: a Matrix poll is the same idea - a
    /// question, a set of answers, a tally - and lands on the same card.
    live_cards: Mutex<HashMap<String, serde_json::Value>>,
    /// The question and answers of each Matrix poll, and whether it has been
    /// ended, by conversation and poll.
    matrix_polls: Mutex<HashMap<(String, String), MatrixPoll>>,
    /// Who voted for what in each Matrix poll, by conversation and poll.
    ///
    /// Matrix sends the votes as individual events rather than a running
    /// total, and only the last one from each person counts - so the tally is
    /// this client's to keep, and keeping it by sender is what makes a
    /// changed vote replace rather than double.
    matrix_poll_votes: Mutex<HashMap<(String, String), HashMap<String, String>>>,
    /// A `/list` in progress, by account. Gathered rather than announced a
    /// line at a time - a network answers with tens of thousands of channels.
    irc_channel_lists: Mutex<HashMap<String, Vec<IrcChannelListing>>>,
    /// The last finished directory of each account, busiest first. Kept here and
    /// asked for in pieces: a network's list is tens of thousands of entries, and
    /// sending the whole of it to a window to be searched there froze the window.
    irc_channel_directory: Mutex<HashMap<String, Vec<IrcChannelListing>>>,
    /// Which capabilities each IRC connection was actually granted.
    ///
    /// Asked for is not the same as given: capabilities are requested without
    /// waiting for the answer, and a server that does not know one simply
    /// refuses that line. Asking for history from a server that never granted
    /// it is a command it will answer with an error in the server tab.
    irc_caps: Mutex<HashMap<String, std::collections::HashSet<String>>>,
    /// What people on IRC have published about themselves, by account and
    /// then by lowercased nick - see backend/irc/metadata.rs. Lowercased
    /// because IRC nicks are matched case-insensitively and the same person
    /// is `Alice` in a roster and `alice` in a metadata notification.
    irc_metadata: Mutex<HashMap<String, HashMap<String, crate::backend::irc::metadata::Metadata>>>,
    /// The conversation each Discord account last acted in, for an answer
    /// that arrives without saying where it belongs - see the modal dispatch.
    discord_last_interaction: Mutex<HashMap<String, String>>,
    /// Who made each room, by account and room.
    ///
    /// From room version 12 this is where a room's owner is recorded rather
    /// than in the power levels, so without it the client cannot tell an
    /// owner from a stranger - see `moderation::effective_power`.
    matrix_room_creators: Mutex<HashMap<String, Vec<String>>>,
    /// Which version each room is, by account and room - see
    /// `calls::membership_state_key` for the one decision it feeds.
    matrix_room_versions: Mutex<HashMap<String, String>>,
    /// Who is in a room's call, per account and room.
    ///
    /// Read from `m.call.member` state rather than tracked here: the state is
    /// the truth, this is only the copy the client is told about without
    /// re-reading the room every time somebody asks.
    matrix_call_members: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// Sticker packs, per account: pack key -> the images it offers.
    ///
    /// One flat table rather than per-room, because a picker offers everything
    /// this account has: a pack shared by one room is still a pack, and
    /// hiding it in every other room would be a picker that changes its mind
    /// depending on where you opened it.
    matrix_stickers: Mutex<HashMap<String, HashMap<String, Vec<crate::backend::matrix::stickers::Sticker>>>>,
    /// Accounts whose server has answered a MONITOR - see irc_monitors.
    irc_monitor: Mutex<std::collections::HashSet<String>>,
    /// Matrix-specific: buffer id -> room id. Matrix buffer *names* are
    /// human-friendly (see backend/matrix/rooms.rs's naming fallback
    /// chain), but sending/reacting/etc. needs the real `!opaque:server`
    /// room id - same reasoning as discord_channels above, one connection
    /// per account covering every joined room rather than per-room senders
    /// like Sneedchat (Matrix's `/sync` doesn't need a per-room socket).
    matrix_rooms: Mutex<HashMap<String, String>>,
    /// Matrix-specific: (account id, room id) -> (buffer name, buffer
    /// kind), cached the first time a room is seen (see backend/matrix/
    /// mod.rs's process_sync_response) so every later event for that room
    /// can pass record_message the right buffer name without re-deriving
    /// it from that sync response's (often empty, incremental-only) state
    /// delta - see rooms.rs's own doc comment for why re-deriving on every
    /// event would risk silently fragmenting a room's messages across
    /// multiple wrongly-named buffers.
    matrix_room_names: Mutex<HashMap<(String, String), (String, String)>>,
    /// Matrix-specific: (account id, child room id) -> the rail group of the
    /// space listing it. Kept because a space and its children arrive in no
    /// particular order - a child's buffer may exist before the space that
    /// owns it has been seen, or the other way round - so both directions
    /// consult this rather than depending on which came first.
    matrix_space_parents: Mutex<HashMap<(String, String), String>>,
    /// account id -> "online" | "idle". Absent means online, which is what
    /// every backend does on connect anyway.
    account_status: Mutex<HashMap<String, String>>,
    /// Accounts whose service has notifications held (a Signal notification profile that is on): only these
    /// conversations (by remote id) are announced, and mentions when it says so.
    quiet: Mutex<HashMap<String, Quiet>>,
    /// What each account says beside its status, where the service has a place for it.
    account_status_text: Mutex<HashMap<String, String>>,
    /// Whether the person has stepped away from the machine, as the window last
    /// said: what turns an account that is online into one that is idle.
    user_idle: std::sync::atomic::AtomicBool,
    discord_member_list_targets: Mutex<HashMap<(String, String), String>>,
    /// (account, guild) -> that guild's voice channels, in the order they are listed.
    discord_voice_channels: Mutex<HashMap<(String, String), Vec<VoiceChannelEntry>>>,
    /// (account, user) -> the voice channel they are in. Absent means not in
    /// one; this is the only record of who is where, since Discord reports
    /// voice membership solely over the gateway.
    discord_voice_states: Mutex<HashMap<(String, String), VoicePresence>>,
    /// (account, user) -> what to call them. Filled from the member Discord
    /// attaches to a voice state, because someone in a voice channel is often
    /// in no loaded member list - a channel list showing raw snowflakes would
    /// be useless.
    discord_voice_names: Mutex<HashMap<(String, String), String>>,
    /// A forum's tags by (account, channel).
    discord_forum_tags: Mutex<HashMap<(String, String), Vec<Value>>>,
    /// (account, user) -> their picture. Alongside the names and filled from
    /// the same places, because a call view is mostly faces: a row of coloured
    /// initials is legible but it is not who is in the room, and the member
    /// lists that would otherwise carry a picture do not cover a voice channel.
    discord_voice_avatars: Mutex<HashMap<(String, String), String>>,
    /// account -> the voice channel we are in, if any.
    discord_voice_self: Mutex<HashMap<String, String>>,
    /// Offered files waiting on an answer, and transfers already running,
    /// newest first. One list rather than two: a person watching this is
    /// watching one thing happen - a file arriving - and an offer is its
    /// first state, not a different kind of object.
    dcc_transfers: Mutex<Vec<DccTransfer>>,
    /// account -> the route its live IRC connection is using.
    ///
    /// Kept rather than rebuilt from the account config when a transfer is
    /// accepted, because the two can disagree: turning Tor off in settings
    /// does not move a connection that is already up, and rebuilding would
    /// then dial a transfer directly while its connection was still proxied.
    /// No entry means no live connection, and so nothing to transfer over.
    irc_transports: Mutex<HashMap<String, crate::net::tor::Transport>>,
    /// Discord-specific: account id -> its live gateway writer, so a status
    /// change can push a presence update on the existing connection instead of
    /// waiting for a reconnect.
    discord_gateway_senders: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<String>>>,
    /// Matrix-specific: account id -> the running OlmMachine wrapper (see
    /// backend/matrix/crypto.rs). Stored here, not just kept local to the
    /// sync-loop task, so sendMessage/toggleReaction RPC handlers - which
    /// run on a different task - can reach it to encrypt outgoing content
    /// and share room keys (phase 4).
    matrix_machines: Mutex<HashMap<String, std::sync::Arc<crate::backend::matrix::crypto::CryptoSession>>>,
    /// Matrix-specific: buffer ids whose room has ever received an
    /// `m.room.encryption` state event - sticky per room, per the C-S API
    /// spec (a room can't be un-encrypted once encryption is turned on).
    matrix_encrypted_rooms: Mutex<HashSet<String>>,
    /// Matrix-specific: (buffer id, message id, emoji) -> our own sent
    /// `m.reaction` event id - un-reacting on Matrix means redacting the
    /// specific reaction event we sent, unlike Discord's toggle-by-name
    /// endpoint (see toggle_reaction in backend/matrix/mod.rs).
    matrix_own_reactions: Mutex<HashMap<(String, String, String), String>>,
    /// Matrix-specific: reaction event id -> (buffer id, message id,
    /// emoji, is_me) - the reverse of matrix_own_reactions, but for
    /// *every* reaction seen (any sender), needed because an incoming
    /// `m.room.redaction` only names the event id being redacted; without
    /// this there'd be no way to know which reaction to decrement (or
    /// which message to delete, if the redacted id isn't in this map at
    /// all - see handle_timeline_event's redaction branch).
    matrix_reaction_targets: Mutex<HashMap<String, ReactionEvent>>,
    /// Matrix-specific: (account id, flow id) -> in-progress verification.
    /// One at a time per account - a second start_verification cancels any
    /// existing entry for that account (see start_verification's own doc
    /// comment).
    ///
    /// The account is part of the key because the flow id is chosen by the
    /// other end: two accounts here can hold the same one (each other's
    /// verification, in a room they share), and keyed by the id alone the
    /// second replaced the first.
    matrix_verifications: Mutex<HashMap<(String, String), crate::backend::matrix::verification::ActiveVerification>>,
    /// Matrix-specific: account ids that currently have server-side key
    /// backup enabled - a synchronous cache of what's really tracked
    /// inside each account's `BackupMachine` (async-only to query), same
    /// pattern as matrix_encrypted_rooms above. Set on setup/restore, and
    /// re-derived once at connect time in run_sync from whatever's
    /// already persisted in the crypto store (a fresh process has to
    /// re-activate the backup key in the machine either way - see
    /// backup.rs's module doc - so re-deriving this alongside that is
    /// free).
    matrix_backup_enabled: Mutex<HashSet<String>>,
    /// Matrix-specific: (account id, user id) -> that user's avatar,
    /// already resolved+cached to a local `file://` path (see backend/
    /// matrix/roomstate.rs) - never a raw `mxc://` URI, same reasoning as
    /// matrix_room_names caching a *derived* name rather than raw state
    /// events. Global per user rather than per-room (a per-room profile
    /// override is a real but rare Matrix feature, not worth the extra
    /// key component for v1 - same "good enough, not exhaustive" call
    /// already made elsewhere in this backend, e.g. media_mxc_uri's own
    /// doc comment on encrypted media).
    matrix_member_avatars: Mutex<HashMap<(String, String), String>>,
    /// Matrix-specific: (account id, room id) -> that room's avatar,
    /// resolved+cached the same way. Applied to the room's buffer (see
    /// Buffer::avatar_url) and re-broadcast via bufferListChange -
    /// there's no separate "room avatar changed" event, matching how a
    /// buffer's own lastActivityTs bump already just re-sends the whole
    /// buffer object rather than a bespoke event per changed field.
    matrix_room_avatars: Mutex<HashMap<(String, String), String>>,
    /// A room's topic by (account, room), kept for the buffer that does not exist yet.
    matrix_room_topics: Mutex<HashMap<(String, String), String>>,
    /// Matrix-specific: (account id, room id) -> that room's current
    /// `m.room.power_levels` content, verbatim (not parsed into a struct -
    /// see backend/matrix/moderation.rs's own doc comment on why raw
    /// serde_json::Value manipulation matches this backend's existing
    /// convention). Used both to gate which moderation actions the
    /// frontend offers and by moderation.rs's own permission-check
    /// helpers - though the homeserver is the real authority either way;
    /// this is advisory/UI-gating only, an unauthorized action would be
    /// rejected server-side regardless of what's cached here.
    matrix_power_levels: Mutex<HashMap<(String, String), Value>>,
    /// Who this account has asked never to hear from, by account.
    ///
    /// The account's own list rather than this window's: `m.ignored_user_list`
    /// travels to every client signed in, which is the whole point of it -
    /// blocking somebody on one machine and hearing from them on the next is
    /// not blocking them.
    matrix_ignored: Mutex<HashMap<String, HashSet<String>>>,
    /// Whose verification traffic this account has seen, by account.
    ///
    /// Verifying another person happens in the room you share, and the
    /// machine is asked about requests one user at a time - so the senders
    /// of the events that arrive are the only list of who to ask about.
    matrix_verification_peers: Mutex<HashMap<String, HashSet<String>>>,
    /// The event ids a room has pinned, by account and room.
    ///
    /// The ids only: what those events *say* lives in scrollback or on the
    /// server, and a pin outliving the message it points at is a normal state
    /// rather than a broken one.
    matrix_pinned: Mutex<HashMap<(String, String), Vec<String>>>,
    /// (account, room) -> what the room has hung on its wall, by widget id.
    ///
    /// Kept by id rather than as a list because a widget is a state event:
    /// what arrives is one of them changing, and it is removed by its content
    /// being emptied rather than by anything saying it went away.
    matrix_widgets: Mutex<HashMap<(String, String), std::collections::BTreeMap<String, serde_json::Value>>>,
    /// (account, room) -> the person a room is a direct message with, per the
    /// account's own `m.direct` list.
    ///
    /// The list is the only answer that travels between clients, and it is
    /// what decides whether a room is a DM - not anything visible in the room
    /// itself. Held inverted (by room) because every question asked of it is
    /// "is this room a DM"; the account data is keyed by person, since one
    /// person can have several rooms with you.
    matrix_directs: Mutex<HashMap<(String, String), String>>,
    /// (account, room) for every place that has turned link previews off; an
    /// empty room id is the account's own switch.
    ///
    /// A set of the refusals rather than a map of every room's answer,
    /// because the ordinary state is "nobody has said anything" and a map
    /// would have to hold that answer for every room in order to mean it.
    matrix_previews_off: Mutex<HashSet<(String, String)>>,
    /// Matrix-specific: (account id, room id) -> {user id -> display name}
    /// for every member currently *joined* to that room (see roomstate.rs's
    /// m.room.member handling - a leave/ban removes the entry entirely,
    /// unlike matrix_member_avatars above which deliberately keeps stale
    /// data around). This is the roster roomstate.rs's emit_matrix_presence
    /// builds from, combined with matrix_power_levels (for sort order) and
    /// matrix_presence (for the online/offline split).
    matrix_room_members: Mutex<HashMap<(String, String), HashMap<String, String>>>,
    /// Matrix-specific: (account id, room id) -> {user id -> the newest
    /// event id they have a public read receipt against}. Only one entry per
    /// person: a receipt supersedes their previous one, and keeping the older
    /// ones would draw the same person against several messages at once.
    ///
    /// Receipts people send privately (`m.read.private`) never reach anybody
    /// else's sync, so this only ever holds what its senders chose to publish.
    matrix_read_receipts: Mutex<HashMap<(String, String), HashMap<String, String>>>,
    /// (account, room) pairs a tombstone pointed at, waiting to be joined.
    matrix_upgrades: Mutex<Vec<(String, String)>>,
    /// account -> its push rules, as the server keeps them.
    matrix_push_rules: Mutex<HashMap<String, serde_json::Value>>,
    /// Buffers currently being filled with history rather than with things
    /// being said now.
    ///
    /// A replayed batch is real traffic - it is stored, it is shown - but it
    /// is not news, and announcing it is how a reconnect turns an hours-old
    /// mention into a fresh alert. Duplicate suppression already covers a
    /// message seen before; this covers the first time, which is exactly the
    /// case that fires.
    replaying: Mutex<std::collections::HashSet<String>>,
    /// What the account itself says about a conversation's notifications, for
    /// the services that keep it there - a Matrix room muted through push
    /// rules, a Discord channel set to mentions only. Every other client of
    /// that account is honouring the same answer.
    ///
    /// Two levels per conversation, because they are two questions: the one
    /// set on this conversation (what a menu ticks), and the one that
    /// actually applies to it (what announces). They differ whenever the
    /// conversation is left on its default and the account's own default - a
    /// Discord server set to mentions only - says something.
    ///
    /// A conversation with no entry here is not held on the account at all,
    /// and its level is the daemon's own: see `NotifyStore`.
    notify_held: Mutex<HashMap<String, (crate::notify::NotifyLevel, crate::notify::NotifyLevel)>>,
    /// (account, channel, split message) -> who has gone, so far.
    ///
    /// A netsplit takes everybody on the far side of it away at once, which
    /// on a large network is hundreds of people in a second. Drawn one line
    /// each it buries the conversation; gathered up it is one line saying
    /// what happened.
    irc_splits: Mutex<HashMap<(String, String, String), Vec<String>>>,
    /// (account, lowercased nick) -> the WHOIS reply being assembled.
    ///
    /// A WHOIS answer is a handful of separate numerics ending in 318, so it
    /// has to be gathered before it can be shown as the one thing it is.
    irc_whois: Mutex<HashMap<(String, String), Value>>,
    /// (account) -> nicks the server says are away.
    ///
    /// Per account rather than per channel: away is a property of the person,
    /// and the same nick in three channels is away in all of them.
    /// Who is away, by lowercased nick, and what they said when they went.
    irc_away: Mutex<HashMap<String, HashMap<String, Option<String>>>>,
    /// On-demand channel connection state machine for Kick and Twitch.
    demand: Mutex<crate::channel_demand::DemandTracker>,
    /// Offline -> live transition tracker for Kick and Twitch live notifications.
    live_notifier: Mutex<crate::channel_demand::LiveNotifier>,
    /// (account, guild id or "@me" for direct messages) -> what that account
    /// has silenced on Discord itself.
    ///
    /// Kept whole per entry rather than flattened into one set of buffer ids,
    /// because Discord sends it that way and updates it that way: an entry
    /// arrives carrying a guild's own flag and every channel override in it,
    /// and replaces what was there. Applying it to buffers is a separate step
    /// (see `backend::discord::mutes`) since the settings routinely arrive in
    /// READY before the channels they are about.
    discord_mutes: Mutex<HashMap<(String, String), DiscordMute>>,
    /// buffer -> the message that channel has pinned above its chat.
    ///
    /// Kept because it is standing state rather than an event: a window
    /// opening an hour after the pin was set still has to be told about it,
    /// the same reason a live poll card is held rather than only broadcast.
    kick_pins: Mutex<HashMap<String, crate::backend::kick::pins::Pin>>,
    /// account -> what its homeserver says it can do.
    matrix_server_facts: Mutex<HashMap<String, crate::backend::matrix::server::ServerFacts>>,
    /// account -> the RPL_ISUPPORT tokens that server advertised, and their values.
    irc_isupport: Mutex<HashMap<String, HashMap<String, String>>>,
    /// Channel buffers whose roster has been asked for on this connection.
    irc_rostered: Mutex<std::collections::HashSet<String>>,
    /// The keys of channels gone into this run, by account and channel: the server asks for them again after a reconnect.
    irc_keys: Mutex<HashMap<(String, String), String>>,
    /// account -> the room catalogue last read off the site.
    ///
    /// Cached because reading it costs a Tor round trip and a proof-of-work
    /// gate - fifteen seconds is normal - and the answer changes about as
    /// often as the site adds a room.
    sneedchat_rooms: Mutex<HashMap<String, Vec<crate::accounts::SneedChatRoom>>>,
    /// Matrix-specific: (account id, user id) -> whether /sync's top-level
    /// presence.events last reported them as "online". Absent (never seen
    /// a presence event for them) is treated as offline - Matrix has no
    /// bulk "get current presence for all these users" endpoint, and
    /// per-user polling would be expensive/often rate-limited, so this is
    /// purely reactive to whatever presence.events actually delivers,
    /// same honest-limitation call as most third-party Matrix clients
    /// make. Global per user, not per-room - presence isn't a per-room
    /// concept in the C-S API.
    matrix_presence: Mutex<HashMap<(String, String), bool>>,
}

/// Whether a message tags the whole place, in the words the service uses.
///
/// Discord has two - everyone, and everyone currently online - Matrix has
/// `@room`, Sneedchat has `@everyone`. Kick and IRC have none: on IRC the
/// idea does not exist, and a client that highlighted on the phrase would be
/// inventing a mention the network never sent.
fn mentions_the_room(service: &str, body: &str) -> bool {
    let words: &[&str] = match service {
        "discord" => &["@everyone", "@here"],
        "matrix" => &["@room"],
        "sneedchat" => &["@everyone"],
        _ => &[],
    };
    let lower = body.to_lowercase();
    words.iter().any(|word| lower.contains(word))
}

/// Whether a message contains one of the words somebody asked to be told
/// about.
///
/// Whole words, case-insensitively: "cat" does not match "catalogue", and a
/// keyword that matched inside longer words would light up half a busy
/// channel and be turned off within the hour. The boundary test is the same
/// one `rename_own_mentions` uses below, because a name is exactly the sort
/// of thing people put in this list and it has to behave the same way in both
/// places.
///
/// A keyword of several words matches as the phrase, with a boundary at each
/// end - "release day" is a thing worth being told about and is two words.
fn matches_keyword(body: &str, keywords: &[String]) -> bool {
    if keywords.is_empty() || body.is_empty() {
        return false;
    }
    // The same "not a boundary" test as the rename below: nick punctuation
    // counts as part of a word, or `some_word` would match `some`.
    let joined = |c: char| c.is_alphanumeric() || "_-[]{}\\^|`".contains(c);
    let lower_body = body.to_lowercase();
    keywords.iter().any(|keyword| {
        let keyword = keyword.trim().to_lowercase();
        if keyword.is_empty() {
            return false;
        }
        let mut at = 0;
        while let Some(hit) = lower_body[at..].find(&keyword) {
            let start = at + hit;
            let end = start + keyword.len();
            let before = lower_body[..start].chars().next_back();
            let after = lower_body[end..].chars().next();
            if !before.is_some_and(joined) && !after.is_some_and(joined) {
                return true;
            }
            // Inside a longer word. Carry on past this one rather than
            // giving up: the same word may appear again on its own.
            at = end;
        }
        false
    })
}

/// A mention of you, written the way you asked to be called.
///
/// The rename is a local one - no service is told about it - so a message
/// arrives saying whatever the sender typed, which is the nick the service
/// knows you by. This puts your own name in where it appears, and only there:
/// whether the message counted as addressing you was already decided against
/// the real nick, before this runs, so being called something else here
/// cannot change whether somebody reaches you.
///
/// Whole words only, with the `@` some services put in front and some do not,
/// and one `@` in the answer either way. A nick sitting inside a longer word
/// is not a mention and is left exactly as it was typed.
fn rename_own_mentions(body: &str, nick: &str, alias: &str) -> String {
    if nick.is_empty() || alias.is_empty() || nick.eq_ignore_ascii_case(alias) {
        return body.to_string();
    }
    // IRC allows plenty of punctuation in a nick, so "not a boundary" has to
    // mean more than "alphanumeric" or half of `some_nick` would match as a
    // mention of `some`.
    let joined = |c: char| c.is_alphanumeric() || "_-[]{}\\^|`".contains(c);
    let lower_body = body.to_lowercase();
    let lower_nick = nick.to_lowercase();
    let mut out = String::with_capacity(body.len());
    let mut at = 0;
    while let Some(hit) = lower_body[at..].find(&lower_nick) {
        let start = at + hit;
        let end = start + nick.len();
        let before = body[..start].chars().next_back();
        let after = body[end..].chars().next();
        if before.is_some_and(joined) || after.is_some_and(joined) {
            // Inside a longer word: copy it through and carry on past it.
            out.push_str(&body[at..end]);
            at = end;
            continue;
        }
        // An `@` already in front is part of the mention, not text around it.
        let keep_to = if before == Some('@') { start - 1 } else { start };
        out.push_str(&body[at..keep_to]);
        out.push('@');
        out.push_str(alias);
        at = end;
    }
    out.push_str(&body[at..]);
    out
}

/// The same rename, in the formatted copy of a message.
///
/// Matrix and Discord send an HTML body alongside the plain one, and a client
/// that renamed only the plain text would show the rename everywhere except
/// the message itself. Tags are copied through untouched: the mention pill
/// carries the real user id in its href, which is an address rather than a
/// name and must survive being renamed.
fn rename_own_mentions_html(html: &str, nick: &str, alias: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rename_own_mentions(&rest[..open], nick, alias));
        match rest[open..].find('>') {
            // An unclosed "<" is text, not a tag, and this is a renderer's
            // input rather than a parser's.
            None => {
                out.push_str(&rename_own_mentions(&rest[open..], nick, alias));
                return out;
            }
            Some(close) => {
                out.push_str(&rest[open..open + close + 1]);
                rest = &rest[open + close + 1..];
            }
        }
    }
    out.push_str(&rename_own_mentions(rest, nick, alias));
    out
}

/// How many of somebody-else's details to keep in a lookaside table.
///
/// Every map below that is keyed by something the network hands out - a
/// member, a reaction event - grows with how much has happened rather than
/// with how much is being used, and a daemon left running for a week is a
/// daemon holding a week of them. They are caches with a miss path, so the
/// answer is a ceiling rather than bookkeeping: past it, most of the table
/// goes and is learned again on demand.
const CACHE_LIMIT: usize = 5_000;

/// Drops most of a cache once it is over its ceiling.
///
/// Which entries go is not chosen. A HashMap has no order to call oldest, and
/// keeping one would cost a second structure on every insert to save a lookup
/// that already knows how to fail - so the trade is deliberate: this may drop
/// something in use, and what happens then is one more request.
fn cap_cache<K: std::hash::Hash + Eq, V>(map: &mut HashMap<K, V>, limit: usize) {
    if map.len() < limit {
        return;
    }
    let keep = limit * 3 / 4;
    let mut kept = 0usize;
    map.retain(|_, _| {
        kept += 1;
        kept <= keep
    });
}

/// The heading a conversation is always filed under, for a service whose list has fixed ones: Twitch's is
/// "Channels" and "Direct Messages" (whispers), the second drawn only while there is a whisper to put under it.
/// They are the service's own headings, so they cannot be renamed, removed or filled by hand.
fn fixed_category(account_id: &str, kind: &str) -> Option<String> {
    if account_id.starts_with("telegram:") {
        // Groups are the usual channel; a broadcast channel moves to its own heading when its buffer is made.
        return Some(if kind == "dm" { "Direct Messages".to_string() } else { "Groups".to_string() });
    }
    if account_id.starts_with("signal:") {
        return Some(if kind == "dm" { "Direct Messages".to_string() } else { "Groups".to_string() });
    }
    account_id.starts_with("twitch:").then(|| if kind == "dm" { "Direct Messages".to_string() } else { "Channels".to_string() })
}

impl Runtime {
    pub fn new() -> Self {
        Self {
            conn_states: Mutex::new(HashMap::new()),
            connected_at: Mutex::new(HashMap::new()),
            irc_handles: Mutex::new(HashMap::new()),
            task_handles: Mutex::new(HashMap::new()),
            last_connect_attempt: Mutex::new(HashMap::new()),
            connect_generation: Mutex::new(HashMap::new()),
            wants_connected: Mutex::new(std::collections::HashSet::new()),
            matrix_invites: Mutex::new(HashMap::new()),
            discord_gated: Mutex::new(std::collections::HashSet::new()),
            discord_resync: Mutex::new(HashMap::new()),
            discord_own_roles: Mutex::new(HashMap::new()),
            discord_guild_roles: Mutex::new(HashMap::new()),
            discord_guild_owners: Mutex::new(HashMap::new()),
            discord_members: Mutex::new(HashMap::new()),
            matrix_back_tokens: Mutex::new(HashMap::new()),
            discord_member_windows: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            presence: Mutex::new(HashMap::new()),
            presence_total: Mutex::new(HashMap::new()),
            own_identity: Mutex::new(HashMap::new()),
            discord_channels: Mutex::new(HashMap::new()),
            discord_gateway_sessions: Mutex::new(HashMap::new()),
            ringing_calls: Mutex::new(HashMap::new()),
            buffer_groups: Mutex::new(HashMap::new()),
            restored_buffers: Mutex::new(HashMap::new()),
            restored_groups: Mutex::new(HashMap::new()),
            layout_confirmed: Mutex::new(HashMap::new()),
            discord_guild_id: Mutex::new(HashMap::new()),
            discord_history_inflight: Mutex::new(HashSet::new()),
            discord_buffer_emojis: Mutex::new(HashMap::new()),
            emoji_catalogue: Mutex::new(HashMap::new()),
            emoji_unrestricted: Mutex::new(std::collections::HashSet::new()),
            discord_premium: Mutex::new(HashMap::new()),
            discord_arrangements: Mutex::new(HashMap::new()),
            discord_joined: Mutex::new(HashMap::new()),
            rail_folders: Mutex::new(HashMap::new()),
            discord_stage_topics: Mutex::new(HashMap::new()),
            kick_watching: Mutex::new(HashMap::new()),
            matrix_emoticons: Mutex::new(HashMap::new()),
            discord_friends: Mutex::new(HashMap::new()),
            kick_senders: Mutex::new(HashMap::new()),
            twitch_senders: Mutex::new(HashMap::new()),
            twitch_rights: Mutex::new(HashMap::new()),
            steam_links: Mutex::new(HashMap::new()),
            telegram_handles: Mutex::new(HashMap::new()),
            stoat_handles: Mutex::new(HashMap::new()),
            fluxer_handles: Mutex::new(HashMap::new()),
            mattermost_handles: Mutex::new(HashMap::new()),
            rocketchat_handles: Mutex::new(HashMap::new()),
            googlechat_handles: Mutex::new(HashMap::new()),
            slack_handles: Mutex::new(HashMap::new()),
            signal_handles: Mutex::new(HashMap::new()),
            xmpp_handles: Mutex::new(HashMap::new()),
            steam_requests: Mutex::new(HashMap::new()),
            kick_channels: Mutex::new(HashMap::new()),
            kick_streams: Mutex::new(HashMap::new()),
            kick_stream_fetched: Mutex::new(HashMap::new()),
            live_cards: Mutex::new(HashMap::new()),
            matrix_polls: Mutex::new(HashMap::new()),
            matrix_poll_votes: Mutex::new(HashMap::new()),
            irc_channel_lists: Mutex::new(HashMap::new()),
            irc_channel_directory: Mutex::new(HashMap::new()),
            irc_caps: Mutex::new(HashMap::new()),
            irc_metadata: Mutex::new(HashMap::new()),
            irc_monitor: Mutex::new(std::collections::HashSet::new()),
            matrix_stickers: Mutex::new(HashMap::new()),
            matrix_call_members: Mutex::new(HashMap::new()),
            matrix_room_versions: Mutex::new(HashMap::new()),
            matrix_room_creators: Mutex::new(HashMap::new()),
            discord_last_interaction: Mutex::new(HashMap::new()),
            matrix_rooms: Mutex::new(HashMap::new()),
            matrix_room_names: Mutex::new(HashMap::new()),
            matrix_space_parents: Mutex::new(HashMap::new()),
            account_status: Mutex::new(HashMap::new()),
            quiet: Mutex::new(HashMap::new()),
            account_status_text: Mutex::new(HashMap::new()),
            user_idle: std::sync::atomic::AtomicBool::new(false),
            discord_member_list_targets: Mutex::new(HashMap::new()),
            discord_voice_channels: Mutex::new(HashMap::new()),
            discord_voice_states: Mutex::new(HashMap::new()),
            discord_voice_names: Mutex::new(HashMap::new()),
            discord_forum_tags: Mutex::new(HashMap::new()),
            discord_voice_avatars: Mutex::new(HashMap::new()),
            discord_voice_self: Mutex::new(HashMap::new()),
            dcc_transfers: Mutex::new(Vec::new()),
            irc_transports: Mutex::new(HashMap::new()),
            discord_gateway_senders: Mutex::new(HashMap::new()),
            matrix_machines: Mutex::new(HashMap::new()),
            matrix_encrypted_rooms: Mutex::new(HashSet::new()),
            matrix_own_reactions: Mutex::new(HashMap::new()),
            matrix_reaction_targets: Mutex::new(HashMap::new()),
            matrix_verifications: Mutex::new(HashMap::new()),
            matrix_backup_enabled: Mutex::new(HashSet::new()),
            matrix_member_avatars: Mutex::new(HashMap::new()),
            matrix_room_avatars: Mutex::new(HashMap::new()),
            matrix_room_topics: Mutex::new(HashMap::new()),
            matrix_power_levels: Mutex::new(HashMap::new()),
            matrix_pinned: Mutex::new(HashMap::new()),
            matrix_widgets: Mutex::new(HashMap::new()),
            matrix_directs: Mutex::new(HashMap::new()),
            matrix_previews_off: Mutex::new(HashSet::new()),
            matrix_verification_peers: Mutex::new(HashMap::new()),
            matrix_ignored: Mutex::new(HashMap::new()),
            matrix_room_members: Mutex::new(HashMap::new()),
            matrix_read_receipts: Mutex::new(HashMap::new()),
            matrix_upgrades: Mutex::new(Vec::new()),
            matrix_push_rules: Mutex::new(HashMap::new()),
            replaying: Mutex::new(std::collections::HashSet::new()),
            notify_held: Mutex::new(HashMap::new()),
            sneedchat_rooms: Mutex::new(HashMap::new()),
            kick_pins: Mutex::new(HashMap::new()),
            matrix_server_facts: Mutex::new(HashMap::new()),
            irc_isupport: Mutex::new(HashMap::new()),
            irc_rostered: Mutex::new(std::collections::HashSet::new()),
            irc_keys: Mutex::new(HashMap::new()),
            discord_mutes: Mutex::new(HashMap::new()),
            irc_splits: Mutex::new(HashMap::new()),
            irc_whois: Mutex::new(HashMap::new()),
            irc_away: Mutex::new(HashMap::new()),
            matrix_presence: Mutex::new(HashMap::new()),
            demand: Mutex::new(crate::channel_demand::DemandTracker::new()),
            live_notifier: Mutex::new(crate::channel_demand::LiveNotifier::new()),
        }
    }

    /// Returns true if this call acquired the guard (no fetch for this
    /// buffer was already in flight) - the caller must pair a `true`
    /// result with a later finish_discord_history_fetch() call.
    pub fn try_start_discord_history_fetch(&self, buffer_id: &str) -> bool {
        self.discord_history_inflight.lock().unwrap().insert(buffer_id.to_string())
    }

    pub fn finish_discord_history_fetch(&self, buffer_id: &str) {
        self.discord_history_inflight.lock().unwrap().remove(buffer_id);
    }

    pub fn list_accounts(&self, state: &AppState) -> Vec<Account> {
        let mut out = self.build_accounts(state);
        // The constructors have no view of live state, so the status the
        // runtime is actually holding is filled in here.
        for account in &mut out {
            account.disconnected = state.accounts.is_disconnected(&account.id);
            account.auto_idle = self.auto_idle_applies(state, &account.id);
            account.status = self.effective_status(state, &account.id);
            account.status_text = self.account_status_text(&account.id);
            // Who the service knows this account as, which is not the same
            // question as what it is called here: a local rename moves
            // `display_name` and must leave this alone, or the client would
            // stop recognising its own user - who is a moderator, whose
            // message is whose - the moment somebody renamed themselves.
            //
            // IRC first and only while connected, since a configured nick is
            // not the nick in use if the session landed on the alt; every
            // other service reports the identity its backend registered.
            if let Some(nick) = self.irc_current_nick(&account.id).or_else(|| self.own_identity(&account.id)) {
                account.current_nick = nick;
            }
            // This account's own words, not the global ones: the field this
            // fills edits one account's list, and showing everybody's words
            // in it would mean saving them onto this account as well.
            account.highlight_keywords = state.highlights.account(&account.id);
            if account.service == "irc" {
                account.reactions = crate::backend::irc::reactions::supported(state, &account.id);
            }
        }
        out
    }

    fn build_accounts(&self, state: &AppState) -> Vec<Account> {
        let conn_states = self.conn_states.lock().unwrap();
        let mut out: Vec<Account> = state
            .accounts
            .all_irc()
            .iter()
            .map(|cfg| {
                let id = cfg.account_id();
                let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
                irc_account_to_json(cfg, conn)
            })
            .collect();
        out.extend(state.accounts.all_discord().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::discord_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_sneedchat().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::sneedchat_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_matrix().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::matrix_account_to_json(cfg, conn, self.has_matrix_backup(&id))
        }));
        out.extend(state.accounts.all_kick().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::kick_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_steam().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::steam_account_to_json(cfg, conn, self.own_identity(&id).as_deref())
        }));
        out.extend(state.accounts.all_twitch().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::twitch_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_telegram().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::telegram_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_stoat().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::stoat_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_fluxer().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::fluxer_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_mattermost().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::mattermost_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_signal().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::signal_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_xmpp().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::xmpp_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_rocketchat().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::rocketchat_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_googlechat().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::googlechat_account_to_json(cfg, conn)
        }));
        out.extend(state.accounts.all_slack().iter().map(|cfg| {
            let id = cfg.account_id();
            let conn = conn_states.get(&id).map(|s| s.as_str()).unwrap_or("disconnected");
            crate::accounts::slack_account_to_json(cfg, conn)
        }));
        out
    }

    pub fn list_buffers(&self) -> Vec<Buffer> {
        self.buffers.lock().unwrap().values().cloned().collect()
    }

    /// What kind of conversation a buffer is, for a caller writing history
    /// into it directly.
    ///
    /// Falls back to "channel" rather than to nothing: history is only ever
    /// backfilled into a conversation that is open, so an absent answer means
    /// something has gone wrong upstream, and the fallback is the kind that
    /// makes a mention in it findable rather than invisible.
    pub fn buffer_kind_of(&self, buffer_id: &str) -> String {
        self.get_buffer(buffer_id).map(|b| b.kind).unwrap_or_else(|| "channel".to_string())
    }

    pub fn get_buffer(&self, buffer_id: &str) -> Option<Buffer> {
        self.buffers.lock().unwrap().get(buffer_id).cloned()
    }

    /// Rail entries, ordered the way a frontend should draw them: by the
    /// backend's own position, then name, so the order is stable across
    /// restarts rather than whatever order the gateway happened to send.
    pub fn list_buffer_groups(&self) -> Vec<crate::model::BufferGroup> {
        let mut out: Vec<_> = self.buffer_groups.lock().unwrap().values().cloned().collect();
        out.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.name.cmp(&b.name)));
        out
    }

    /// Registers or updates a rail entry, broadcasting only when something
    /// actually changed - a reconnect re-registers every guild it sees, and
    /// re-broadcasting identical entries would churn every connected frontend.
    /// Puts back what the window showed last time, before any account has
    /// connected.
    ///
    /// Without it a start was a blank rail filling in one account at a time,
    /// in whatever order they finished connecting - a Discord account's
    /// servers appeared only once its gateway had sent every one of them. Now
    /// every conversation is where it was from the first frame, drawn as not
    /// yet connected (its account's state says so) until its service confirms
    /// it. Only accounts that still exist; nothing is announced, because no
    /// client is attached yet.
    pub fn restore_layout(&self, state: &AppState) {
        let (buffers, groups) = match state.store.load_layout() {
            Ok(layout) => layout,
            Err(e) => {
                tracing::warn!("layout: could not read the saved layout: {e:#}");
                return;
            }
        };
        let known = |account: &str| state.accounts.has_account(account);
        let mut restored = 0;
        {
            let mut live = self.buffers.lock().unwrap();
            let mut pending = self.restored_buffers.lock().unwrap();
            for mut buffer in buffers.into_iter().filter(|b| known(&b.account_id)) {
                // Nothing about its connection carries over; the account's own
                // state and the backend say that afresh.
                buffer.link = None;
                buffer.syncing = false;
                buffer.channel_state_error = None;
                buffer.prior_chat_end = None;
                if crate::model::is_on_demand_channel(&buffer.account_id, &buffer.kind) {
                    buffer.channel_state = Some(crate::model::ChannelState::Idle);
                    buffer.autojoin = state.accounts.is_channel_autojoin(&buffer.account_id, &buffer.name);
                    buffer.notify_live = state.accounts.is_channel_notify_live(&buffer.account_id, &buffer.name);
                } else {
                    buffer.channel_state = None;
                    buffer.autojoin = false;
                    buffer.notify_live = false;
                }
                // A level the daemon keeps is read from where it is kept, not
                // from the layout - which was saved before the last change to
                // it, if it was changed since. One the account keeps stays as
                // it was until the account is read again.
                if !crate::notify::held_on_account(&buffer.account_id) {
                    buffer.notify = state.notify_levels.get(&buffer.id);
                }
                buffer.last_activity_ts = state.store.last_activity(&buffer.id).unwrap_or(buffer.last_activity_ts);
                pending.insert(buffer.id.clone(), ());
                live.entry(buffer.id.clone()).or_insert(buffer);
                restored += 1;
            }
        }
        {
            let mut live = self.buffer_groups.lock().unwrap();
            let mut pending = self.restored_groups.lock().unwrap();
            for group in groups.into_iter().filter(|g| known(&g.account_id)) {
                pending.insert(group.id.clone(), ());
                live.entry(group.id.clone()).or_insert(group);
            }
        }
        for (account, folders) in state.store.load_folders().unwrap_or_default() {
            if known(&account) {
                self.rail_folders.lock().unwrap().entry(account).or_insert(folders);
            }
        }
        if restored > 0 {
            tracing::info!("layout: restored {restored} conversation(s) from the last run");
        }
    }

    /// Whether a conversation put back from the last run is still waiting for its service to confirm it.
    #[cfg(test)]
    pub fn awaiting_confirmation(&self, buffer_id: &str) -> bool {
        self.restored_buffers.lock().unwrap().contains_key(buffer_id)
    }

    /// Marks a restored entry as seen again from its service.
    fn confirm_restored(&self, account_id: &str, id: &str, group: bool) {
        let map = if group { &self.restored_groups } else { &self.restored_buffers };
        if map.lock().unwrap().remove(id).is_some() {
            self.layout_confirmed.lock().unwrap().insert(account_id.to_string(), std::time::Instant::now());
        }
    }

    /// A hash of what the window draws of the layout - ignoring activity
    /// times and connection state, which change constantly and are not saved
    /// for their own sake.
    pub fn layout_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut buffers: Vec<String> = self
            .buffers
            .lock()
            .unwrap()
            .values()
            .map(|b| {
                let mut b = b.clone();
                b.last_activity_ts = 0;
                b.link = None;
                b.syncing = false;
                b.channel_state = None;
                b.channel_state_error = None;
                b.prior_chat_end = None;
                serde_json::to_string(&b).unwrap_or_default()
            })
            .collect();
        buffers.sort();
        buffers.hash(&mut h);
        let mut groups: Vec<String> =
            self.buffer_groups.lock().unwrap().values().map(|g| serde_json::to_string(g).unwrap_or_default()).collect();
        groups.sort();
        groups.hash(&mut h);
        let mut folders: Vec<String> =
            self.rail_folders.lock().unwrap().iter().map(|(account, f)| format!("{account} {}", serde_json::to_string(f).unwrap_or_default())).collect();
        folders.sort();
        folders.hash(&mut h);
        h.finish()
    }

    /// Writes the layout as it stands, for the next start to put back.
    pub fn save_layout(&self, state: &AppState) {
        let buffers: Vec<Buffer> = self.buffers.lock().unwrap().values().cloned().collect();
        let groups: Vec<crate::model::BufferGroup> = self.buffer_groups.lock().unwrap().values().cloned().collect();
        if let Err(e) = state.store.save_layout(&buffers, &groups) {
            tracing::debug!("layout: saving it failed: {e:#}");
        }
        let folders = self.rail_folders.lock().unwrap().clone();
        if let Err(e) = state.store.save_folders(&folders) {
            tracing::debug!("layout: saving the folders failed: {e:#}");
        }
    }

    /// Once an account is connected and its backend has stopped confirming
    /// entries, removes the restored ones it never confirmed: a server left,
    /// a room closed or a channel deleted while the daemon was not running.
    ///
    /// Waits for quiet rather than a fixed time, because how long a backend
    /// takes to list everything varies by service and by size - a Discord
    /// account's servers arrive one by one after its gateway connects. Gives
    /// up waiting after five minutes; and stops if the account drops again,
    /// since an unconfirmed entry then means nothing.
    pub fn prune_restored_after_connect(self: &std::sync::Arc<Self>, state: &AppState, account_id: &str) {
        let has_pending = self.restored_buffers.lock().unwrap().keys().any(|k| belongs_to(account_id, k)) || {
            let groups = self.buffer_groups.lock().unwrap();
            self.restored_groups.lock().unwrap().keys().any(|id| groups.get(id).is_some_and(|g| g.account_id == account_id))
        };
        if !has_pending {
            return;
        }
        let (state, account_id) = (state.clone(), account_id.to_string());
        tokio::spawn(async move {
            const QUIET: std::time::Duration = std::time::Duration::from_secs(30);
            let started = std::time::Instant::now();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if !matches!(state.runtime.conn_state(&account_id), Some(ConnState::Connected)) {
                    return;
                }
                let last = state.runtime.layout_confirmed.lock().unwrap().get(&account_id).copied().unwrap_or(started);
                if last.elapsed() >= QUIET || started.elapsed() >= std::time::Duration::from_secs(300) {
                    break;
                }
            }
            let stale: Vec<String> = {
                let mut pending = state.runtime.restored_buffers.lock().unwrap();
                let ids: Vec<String> = pending.keys().filter(|k| belongs_to(&account_id, k)).cloned().collect();
                for id in &ids {
                    pending.remove(id);
                }
                ids
            };
            let stale_groups: Vec<String> = {
                let groups = state.runtime.buffer_groups.lock().unwrap();
                let mut pending = state.runtime.restored_groups.lock().unwrap();
                let ids: Vec<String> = pending
                    .keys()
                    .filter(|id| groups.get(*id).is_some_and(|g| g.account_id == account_id))
                    .cloned()
                    .collect();
                for id in &ids {
                    pending.remove(id);
                }
                ids
            };
            for id in &stale {
                state.runtime.remove_buffer(&state, id);
            }
            for id in &stale_groups {
                state.runtime.remove_buffer_group(&state, id);
            }
            if !stale.is_empty() || !stale_groups.is_empty() {
                tracing::info!(
                    "layout: {account_id}: {} conversation(s) and {} group(s) from the last run are gone",
                    stale.len(),
                    stale_groups.len()
                );
            }
        });
    }

    pub fn upsert_buffer_group(&self, state: &AppState, group: crate::model::BufferGroup) {
        self.confirm_restored(&group.account_id, &group.id, true);
        {
            let mut groups = self.buffer_groups.lock().unwrap();
            if groups.get(&group.id) == Some(&group) {
                return;
            }
            groups.insert(group.id.clone(), group.clone());
        }
        state.events.emit("bufferGroupChange", serde_json::to_value(&group).unwrap());
    }

    /// Changes a rail entry that is there, announcing it when that made a difference. One that is not is left gone.
    pub fn update_buffer_group(&self, state: &AppState, group_id: &str, change: impl FnOnce(&mut crate::model::BufferGroup)) {
        let updated = {
            let mut groups = self.buffer_groups.lock().unwrap();
            let Some(group) = groups.get_mut(group_id) else { return };
            let before = group.clone();
            change(group);
            (*group != before).then(|| group.clone())
        };
        if let Some(group) = updated {
            state.events.emit("bufferGroupChange", serde_json::to_value(&group).unwrap());
        }
    }

    pub fn discord_arrangement(&self, account_id: &str) -> Option<crate::backend::discord::folders::Arrangement> {
        self.discord_arrangements.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_discord_arrangement(&self, account_id: &str, arrangement: crate::backend::discord::folders::Arrangement) {
        self.discord_arrangements.lock().unwrap().insert(account_id.to_string(), arrangement);
    }

    pub fn discord_joined_at(&self, account_id: &str, guild_id: &str) -> Option<String> {
        self.discord_joined.lock().unwrap().get(&(account_id.to_string(), guild_id.to_string())).cloned()
    }

    pub fn note_discord_joined(&self, account_id: &str, guild_id: &str, at: &str) {
        self.discord_joined.lock().unwrap().insert((account_id.to_string(), guild_id.to_string()), at.to_string());
    }

    /// The folders a service keeps this account's rail entries in: `{ id, name, colour?, members }`, members being
    /// rail entries' ids.
    pub fn rail_folders(&self, account_id: &str) -> Vec<Value> {
        self.rail_folders.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// Whether they are now others than they were.
    pub fn set_rail_folders(&self, account_id: &str, folders: Vec<Value>) -> bool {
        let mut all = self.rail_folders.lock().unwrap();
        let held = all.entry(account_id.to_string()).or_default();
        let changed = *held != folders;
        *held = folders;
        changed
    }

    /// Lifts the "you cannot speak here yet" flag on a guild.
    ///
    /// Called after agreeing to a server's rules. Discord announces the
    /// change with GUILD_MEMBER_UPDATE, which this client does not listen
    /// for, so the group is corrected directly - otherwise the notice would
    /// sit there claiming a gate that is no longer closed.
    pub fn clear_discord_guild_pending(&self, state: &AppState, account_id: &str, guild_id: &str) {
        let group_id = crate::backend::discord::guild_group_id(account_id, guild_id);
        let updated = {
            let mut groups = self.buffer_groups.lock().unwrap();
            match groups.get_mut(&group_id) {
                Some(group) if group.pending => {
                    group.pending = false;
                    Some(group.clone())
                }
                _ => None,
            }
        };
        if let Some(group) = updated {
            state.events.emit("bufferGroupChange", serde_json::to_value(&group).unwrap());
        }
    }

    /// Files a buffer under a rail entry. Idempotent, and re-broadcasts the
    /// buffer so a frontend that already listed it moves it into place.
    pub fn set_buffer_group(&self, state: &AppState, buffer_id: &str, group_id: &str) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.group_id.as_deref() != Some(group_id) => {
                    b.group_id = Some(group_id.to_string());
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Drops every rail entry for an account - for when it is removed, so its
    /// guilds don't sit in the rail forever with no buffers under them.
    pub fn clear_buffer_groups_for_account(&self, account_id: &str) {
        self.buffer_groups.lock().unwrap().retain(|_, g| g.account_id != account_id);
    }

    /// Re-reads a buffer's last-activity timestamp from persisted
    /// scrollback and re-broadcasts it - used after a Discord history
    /// backfill/pagination fetch inserts messages directly into the store
    /// (bypassing record_message's own live-bump), so a buffer whose only
    /// activity is freshly-fetched history still sorts correctly without
    /// waiting for the next daemon restart to re-seed it.
    pub fn refresh_buffer_activity(&self, state: &AppState, buffer_id: &str) {
        let ts = state.store.last_activity(buffer_id).unwrap_or(0);
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.last_activity_ts != ts => {
                    b.last_activity_ts = ts;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Says a conversation was active at `ts`, if that is later than what is known: for a service that tells when its
    /// last message was without sending it.
    pub fn raise_buffer_activity(&self, state: &AppState, buffer_id: &str, ts: i64) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.last_activity_ts < ts => {
                    b.last_activity_ts = ts;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    pub fn is_server_buffer(&self, buffer_id: &str) -> bool {
        self.buffers
            .lock()
            .unwrap()
            .get(buffer_id)
            .map(|b| b.kind == "server")
            .unwrap_or(false)
    }

    /// Called when an account is deleted - without this, its channels/DMs/
    /// server buffer would just linger in the registry (nothing else ever
    /// clears them; disconnecting alone doesn't) until the next full
    /// daemon restart, showing up as stale entries in listBuffers.
    pub fn remove_buffers_for_account(&self, state: &AppState, account_id: &str) {
        let ids: Vec<String> = {
            let buffers = self.buffers.lock().unwrap();
            buffers.values().filter(|b| b.account_id == account_id).map(|b| b.id.clone()).collect()
        };
        for id in ids {
            self.remove_buffer(state, &id);
        }
    }

    /// Follows a channel that changed its name, carrying its history with it.
    ///
    /// The buffer's identity is its name, so this is a move rather than a
    /// rename: the old buffer goes and a new one arrives holding what was
    /// said. Done in that order deliberately - creating first would show the
    /// channel twice for as long as it took to remove the old one.
    pub fn rename_irc_buffer(&self, state: &AppState, account_id: &str, old_name: &str, new_name: &str) {
        self.rename_buffer(state, account_id, old_name, new_name, "channel");
    }

    /// The same for any service whose conversations can be renamed.
    ///
    /// Not IRC's alone: a Matrix room is renamed by anybody with the power to
    /// do it, from any client, at any time. The kind travels with it because
    /// it is part of what the new buffer has to be created as - a direct
    /// message that acquires a name is still a direct message.
    pub fn rename_buffer(&self, state: &AppState, account_id: &str, old_name: &str, new_name: &str, kind: &str) {
        if old_name == new_name {
            return;
        }
        let old_id = crate::model::buffer_id(account_id, old_name);
        let new_id = crate::model::buffer_id(account_id, new_name);
        // What was in the old buffer, carried across before the group,
        // avatar and the rest are read off it - remove_buffer below drops
        // every one of those.
        let carried = self.get_buffer(&old_id);
        match state.store.move_buffer(&old_id, &new_id) {
            Ok(moved) => tracing::info!("{account_id}: a conversation was renamed, {moved} messages moved"),
            Err(e) => tracing::warn!("{account_id}: moving a renamed conversation's messages: {e:#}"),
        }
        self.remove_buffer(state, &old_id);
        self.ensure_buffer(state, account_id, new_name, kind);
        // A renamed room keeps where it was filed and what it looked like.
        // Without this a room in a space jumped to the account's own rail
        // entry the moment somebody renamed it, which reads as the room
        // having been moved out of the space by whoever renamed it.
        if let Some(old) = carried {
            if let Some(group) = old.group_id {
                self.set_buffer_group(state, &new_id, &group);
            }
            if let Some(avatar) = old.avatar_url {
                self.set_buffer_avatar(state, &new_id, &avatar);
            }
            // And keeps the id its service knows it by. Without this the renamed conversation was no longer found by
            // that id: an XMPP contact, room, Stoat channel or Telegram topic renamed was looked up afresh and made
            // again, and a Signal group renamed from moho could no longer be changed or written to.
            if let Some(remote) = old.remote_id {
                self.set_buffer_remote_id(state, &new_id, &remote);
            }
        }
        self.refresh_buffer_activity(state, &new_id);
        // A window showing the old one follows it to its new name, instead of being left on a buffer that is gone.
        state.events.emit("bufferRenamed", serde_json::json!({ "from": old_id, "to": new_id }));
    }

    /// Where another client of this account says a conversation was read to.
    ///
    /// Passed straight on rather than stored. Which messages count as read is
    /// a question the frontend owns - it is the thing that knows what is on
    /// screen - and a daemon that kept a second answer would be keeping one
    /// that disagrees.
    pub fn note_irc_read_marker(&self, state: &AppState, account_id: &str, target: &str, at: i64) {
        state.events.emit(
            "readMarker",
            serde_json::json!({
                "bufferId": crate::model::buffer_id(account_id, target),
                "ts": at,
            }),
        );
    }

    pub fn remove_buffer(&self, state: &AppState, buffer_id: &str) {
        self.buffers.lock().unwrap().remove(buffer_id);
        self.demand.lock().unwrap().forget(buffer_id);
        self.live_notifier.lock().unwrap().forget(buffer_id);
        // And what pointed at it. A Matrix room whose buffer went away but
        // whose mapping stayed still counted as joined, so the room directory
        // offered "Joined" against a room this account had left - and left no
        // way to rejoin it from there.
        self.matrix_rooms.lock().unwrap().remove(buffer_id);
        state.events.emit("bufferListChange", json!({ "id": buffer_id, "removed": true }));
    }

    /// Takes a rail entry and everything under it out of the client's view.
    ///
    /// For after leaving a guild or space for real: the server will stop
    /// mentioning it, but nothing already registered goes away on its own, so
    /// without this the entry sits in the column until the next restart.
    pub fn remove_buffer_group(&self, state: &AppState, group_id: &str) {
        let doomed: Vec<String> = self
            .buffers
            .lock()
            .unwrap()
            .values()
            .filter(|b| b.group_id.as_deref() == Some(group_id))
            .map(|b| b.id.clone())
            .collect();
        for id in doomed {
            self.remove_buffer(state, &id);
        }
        self.buffer_groups.lock().unwrap().remove(group_id);
        state.events.emit("bufferGroupChange", json!({ "id": group_id, "removed": true }));
    }

    /// Creates the buffer if it doesn't already exist and emits
    /// bufferListChange; no-ops (does not re-emit) if already present.
    pub fn ensure_buffer(&self, state: &AppState, account_id: &str, name: &str, kind: &str) -> Buffer {
        let id = model::buffer_id(account_id, name);
        self.confirm_restored(account_id, &id, false);
        let mut buffers = self.buffers.lock().unwrap();
        if let Some(existing) = buffers.get_mut(&id) {
            // A Twitch account's list is always headed the same two ways (see `fixed_category`), including
            // for what was open before it was.
            // Only in the account's own list: a conversation filed under a rail entry of its own (a Telegram group)
            // is the whole of that entry and has no heading to sit under.
            if existing.category.is_none() && existing.group_id.as_deref().is_none_or(|g| g == model::account_group_id(account_id)) {
                existing.category = fixed_category(account_id, kind);
            }
            return existing.clone();
        }
        let last_activity_ts = state.store.last_activity(&id).unwrap_or(0);
        // Defaults to the account's own rail entry; a backend with real
        // grouping moves it with set_buffer_group once it knows where it goes.
        let on_demand = crate::model::is_on_demand_channel(account_id, kind);
        let buffer = Buffer {
            id: id.clone(),
            account_id: account_id.to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            last_activity_ts,
            avatar_url: None,
            // Filled in by whichever backend knows: a Discord guild files its
            // channels under the server's own headings, and everything else
            // has none.
            category: fixed_category(account_id, kind),
            position: 0,
            syncing: false,
            link: None,
            notice: None,
            encrypted: None,
            channel_modes: None,
            group_id: Some(model::account_group_id(account_id)),
            remote_id: None,
            // Whichever backend knows says so; a buffer is not muted until
            // the service tells us it is.
            // The daemon's own level where the service keeps none; where the
            // account does, it says so once it has been read.
            notify: if crate::notify::held_on_account(account_id) { crate::notify::NotifyLevel::Default } else { state.notify_levels.get(&id) },
            notify_applied: None,
            // Likewise: the account's own filing arrives with the room's
            // tags, which is after the buffer exists.
            favourite: false,
            low_priority: false,
            service_room: false,
            name_icon: None,
            topic: None,
            read_only: None,
            slowmode_secs: 0,
            forum: false,
            age_restricted: false,
            unread_seed: 0,
            mentions_seed: 0,
            channel_state: on_demand.then_some(model::ChannelState::Idle),
            channel_state_error: None,
            prior_chat_end: None,
            autojoin: on_demand && state.accounts.is_channel_autojoin(account_id, name),
            notify_live: on_demand && state.accounts.is_channel_notify_live(account_id, name),
        };
        buffers.insert(id, buffer.clone());
        state.events.emit("bufferListChange", serde_json::to_value(&buffer).unwrap());
        buffer
    }

    /// Changes what a buffer already on screen is.
    ///
    /// Rare on purpose: a buffer's kind is decided when it is created and is
    /// not something that drifts. The one case that needs it is a room the
    /// account newly calls a direct message - `m.direct` can be written from
    /// another client at any time, and a conversation that was an ordinary
    /// room a moment ago belongs with the conversations from now on.
    /// How the account itself has filed this conversation: starred, pushed
    /// down, or neither.
    ///
    /// Both at once because they arrive together - `m.tag` is one event
    /// listing every tag a room has - and because they are mutually
    /// exclusive in practice: setting one in Element clears the other, and
    /// applying them one at a time would draw a room as both for an instant.
    pub fn set_buffer_tags(&self, state: &AppState, buffer_id: &str, favourite: bool, low_priority: bool) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.favourite == favourite && buffer.low_priority == low_priority {
                return;
            }
            buffer.favourite = favourite;
            buffer.low_priority = low_priority;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    /// Whether a room lets a link in it be unfurled.
    ///
    /// Two switches, both of which say "disable" rather than "enable" - so an
    /// account or a room that has never said anything allows them, which is
    /// what every other client does with the same events. A room that has
    /// turned them off wins over an account that has not, because that
    /// decision was made for everybody in the room.
    pub fn matrix_previews_allowed(&self, account_id: &str, room_id: &str) -> bool {
        let held = self.matrix_previews_off.lock().unwrap();
        !held.contains(&(account_id.to_string(), String::new()))
            && !held.contains(&(account_id.to_string(), room_id.to_string()))
    }

    /// Records one of those two switches. An empty room id is the account's.
    pub fn set_matrix_previews_off(&self, account_id: &str, room_id: &str, off: bool) {
        let key = (account_id.to_string(), room_id.to_string());
        let mut held = self.matrix_previews_off.lock().unwrap();
        if off {
            held.insert(key);
        } else {
            held.remove(&key);
        }
    }

    /// Marks a conversation as the service talking rather than a person.
    ///
    /// One way only. A homeserver does not un-designate its notices room, and
    /// a client that cleared the mark because one sync happened not to carry
    /// the tag would offer a Leave that the server refuses.
    /// Draws a glyph in front of a conversation's name in the list (see `Buffer::name_icon`), said once it changes.
    pub fn set_buffer_name_icon(&self, state: &AppState, buffer_id: &str, icon: Option<&str>) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.name_icon.as_deref() != icon => {
                    b.name_icon = icon.map(String::from);
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    pub fn set_buffer_service_room(&self, state: &AppState, buffer_id: &str) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.service_room {
                return;
            }
            buffer.service_room = true;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    /// What this conversation is currently filed as.
    pub fn buffer_tags(&self, buffer_id: &str) -> (bool, bool) {
        self.buffers.lock().unwrap().get(buffer_id).map(|b| (b.favourite, b.low_priority)).unwrap_or((false, false))
    }

    pub fn set_buffer_kind(&self, state: &AppState, buffer_id: &str, kind: &str) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.kind == kind {
                return;
            }
            buffer.kind = kind.to_string();
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    pub fn conn_state(&self, account_id: &str) -> Option<ConnState> {
        self.conn_states.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_conn_state(&self, state: &AppState, account_id: &str, conn: ConnState, error: Option<&str>) {
        if conn == ConnState::Connected {
            state.runtime.prune_restored_after_connect(state, account_id);
        }
        if conn == ConnState::Connected {
            self.connected_at.lock().unwrap().insert(account_id.to_string(), std::time::Instant::now());
        }
        self.conn_states.lock().unwrap().insert(account_id.to_string(), conn.clone());
        let mut data = json!({
            "accountId": account_id,
            "state": conn.as_str(),
            "disconnected": state.accounts.is_disconnected(account_id),
        });
        if let Some(e) = error {
            data["error"] = json!(e);
        }
        state.events.emit("connectionState", data);
    }

    /// A live progress update *within* the "connecting" state - DNS/TCP/TLS
    /// connect, SASL, waiting for the server's welcome, NickServ identify,
    /// etc. are each individually timeout-bounded (15-20s) but a real
    /// connection attempt can still visibly sit at "connecting" for the
    /// better part of a minute with no indication of what it's actually
    /// doing or how far it got - this exists so the account panel can show
    /// that live instead of a static "connecting" the whole time. Doesn't
    /// touch the stored ConnState (still "connecting" throughout), just
    /// re-broadcasts it with a human-readable `detail` string attached.
    pub fn report_progress(&self, state: &AppState, account_id: &str, detail: &str) {
        // Guards against exactly the bug this already caused once: calling
        // this after the real ConnState already advanced past Connecting
        // (e.g. NickServ identify, which runs after the connected
        // transition) would otherwise re-stamp the event with
        // state:"connecting" and incorrectly flip an already-connected
        // account's displayed state back, with nothing to ever correct it
        // afterward.
        if self.conn_states.lock().unwrap().get(account_id) != Some(&ConnState::Connecting) {
            return;
        }
        state.events.emit("connectionState", json!({ "accountId": account_id, "state": "connecting", "detail": detail }));
    }

    /// How long the connection that just ended had been up, if it got as far
    /// as connecting at all. Taken, not read: each ended attempt answers once.
    pub fn connection_lasted(&self, account_id: &str) -> Option<std::time::Duration> {
        self.connected_at.lock().unwrap().remove(account_id).map(|at| at.elapsed())
    }

    /// The wait before the next attempt, given the last one, for a retry loop
    /// that doubles its wait on every failure.
    ///
    /// A connection that held for a while starts the count again. Without
    /// this the wait only ever grew: every loop doubled it on each drop and
    /// nothing put it back, so a daemon that had been up a day reconnected
    /// from every ordinary blip - Discord asks for one every hour or so - a
    /// full minute late. One that falls over straight after connecting keeps
    /// doubling, so a server that accepts and then drops is not hammered.
    pub fn next_retry_delay(
        &self,
        account_id: &str,
        delay: &mut std::time::Duration,
        initial: std::time::Duration,
        max: std::time::Duration,
    ) -> std::time::Duration {
        if self.connection_lasted(account_id).is_some_and(|up| up >= HELD_CONNECTION) {
            *delay = initial;
        }
        let wait = *delay;
        *delay = (*delay * 2).min(max);
        wait
    }

    /// Says why an account is reconnecting and when the next attempt is.
    ///
    /// The time, not a sentence with a number in it: "reconnecting in 60s"
    /// was sent once and then sat there - saying 60s for the whole minute,
    /// and still saying it once the attempt was under way. A frontend counts
    /// down to `retryAt` (milliseconds since the epoch) itself.
    pub fn report_retry(&self, state: &AppState, account_id: &str, reason: &str, wait: std::time::Duration) {
        if self.conn_states.lock().unwrap().get(account_id) != Some(&ConnState::Connecting) {
            return;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let retry_at = (now + wait).as_millis() as u64;
        state.events.emit(
            "connectionState",
            json!({ "accountId": account_id, "state": "connecting", "detail": reason, "retryAt": retry_at }),
        );
    }

    pub fn insert_irc_handle(&self, account_id: &str, handle: IrcHandle) {
        self.irc_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn remove_irc_handle(&self, account_id: &str) {
        self.irc_handles.lock().unwrap().remove(account_id);
    }

    pub fn insert_task_handle(&self, account_id: &str, handle: tokio::task::AbortHandle) {
        self.task_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    /// Records a connection attempt for this account and returns how much
    /// longer the caller should wait before actually starting it, if the
    /// previous attempt was too recent - see last_connect_attempt's doc
    /// comment for why this exists. Always records the (possibly delayed)
    /// attempt's timestamp as "now" up front, not after the wait, so a
    /// burst of rapid clicks spaces attempts out by min_interval each
    /// rather than all measuring against the same original timestamp and
    /// firing together once it elapses.
    pub fn throttle_connect_attempt(&self, account_id: &str, min_interval: std::time::Duration) -> std::time::Duration {
        let mut attempts = self.last_connect_attempt.lock().unwrap();
        let now = std::time::Instant::now();
        let delay = match attempts.get(account_id) {
            Some(last) => min_interval.saturating_sub(now.duration_since(*last)),
            None => std::time::Duration::ZERO,
        };
        attempts.insert(account_id.to_string(), now + delay);
        delay
    }

    /// Claims a fresh generation number for a new connection attempt -
    /// call once at the very start of spawn(), before doing anything
    /// else. The returned number must be threaded through to
    /// finish_connection() at that same attempt's end.
    pub fn next_generation(&self, account_id: &str) -> u64 {
        let mut gens = self.connect_generation.lock().unwrap();
        let next = gens.get(account_id).copied().unwrap_or(0).wrapping_add(1);
        gens.insert(account_id.to_string(), next);
        next
    }

    /// The end-of-task cleanup for a connection attempt - sets the final
    /// ConnState and removes this account's irc/task handles, but *only*
    /// if `generation` is still the current one for this account (see
    /// connect_generation's doc comment). A no-op otherwise: some later
    /// spawn() has already superseded this attempt, and that attempt owns
    /// the account's state now, not this stale one.
    /// Whether this attempt is still the one that owns the account.
    ///
    /// Same guard finish_connection applies, exposed so a retry loop can
    /// stand down when a newer spawn has taken over rather than reconnecting
    /// alongside it.
    pub fn is_current_generation(&self, account_id: &str, generation: u64) -> bool {
        self.connect_generation.lock().unwrap().get(account_id) == Some(&generation)
    }

    pub fn finish_connection(&self, state: &AppState, account_id: &str, generation: u64, new_state: ConnState, error: Option<&str>) {
        if self.connect_generation.lock().unwrap().get(account_id) != Some(&generation) {
            return;
        }
        self.set_conn_state(state, account_id, new_state, error);
        self.remove_irc_handle(account_id);
        self.remove_task_handle(account_id);
    }

    pub fn remove_task_handle(&self, account_id: &str) {
        self.task_handles.lock().unwrap().remove(account_id);
    }

    /// Records that this account should be connected, and should come back
    /// on its own if the link drops.
    pub fn set_wants_connected(&self, account_id: &str, wants: bool) {
        let mut w = self.wants_connected.lock().unwrap();
        if wants {
            w.insert(account_id.to_string());
        } else {
            w.remove(account_id);
        }
    }

    pub fn wants_connected(&self, account_id: &str) -> bool {
        self.wants_connected.lock().unwrap().contains(account_id)
    }

    /// Replaces this account's pending invitations, and says whether that
    /// changed anything.
    ///
    /// Kept until the invite is actually answered, rather than rebuilt from
    /// each sync. Only an *initial* sync carries the whole invite set: an
    /// incremental one mentions a room when something about it changed, so
    /// replacing the list every cycle meant an invite survived exactly one
    /// sync and was wiped by the next one that had nothing to say about it.
    ///
    /// `resolved` is the rooms this response reported as joined or left,
    /// which is what taking an invite down actually looks like - answered
    /// here, or answered in Element an hour ago.
    pub fn merge_matrix_invites(
        &self,
        account_id: &str,
        seen: Vec<serde_json::Value>,
        resolved: &std::collections::HashSet<String>,
    ) -> bool {
        let room_of = |invite: &serde_json::Value| invite["roomId"].as_str().unwrap_or_default().to_string();
        let mut all = self.matrix_invites.lock().unwrap();
        let existing = all.get(account_id).cloned().unwrap_or_default();
        let mut next: Vec<serde_json::Value> = existing
            .into_iter()
            .filter(|invite| !resolved.contains(&room_of(invite)) && !seen.iter().any(|s| room_of(s) == room_of(invite)))
            .collect();
        for invite in seen {
            if !resolved.contains(&room_of(&invite)) {
                next.push(invite);
            }
        }
        match all.get(account_id) {
            Some(current) if *current == next => false,
            _ => {
                all.insert(account_id.to_string(), next);
                true
            }
        }
    }

    pub fn matrix_invites(&self, account_id: &str) -> Vec<serde_json::Value> {
        self.matrix_invites.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// What every backend's `spawn` starts with: the account is wanted connected, and whatever was running for it stops.
    ///
    /// Clearing the mark here rather than where an account is signed in: signing in again after pressing Disconnect
    /// started the connection and left the mark, so the account read "connected" and every window hid its rail entry
    /// and conversations. Anything that must not reconnect a disconnected account asks first.
    pub fn begin_connection(&self, state: &AppState, account_id: &str) {
        if let Err(e) = state.accounts.set_disconnected(account_id, false) {
            tracing::warn!("{account_id}: could not save that it is connected again: {e:#}");
        }
        self.reset_connection(account_id);
    }

    /// Forcibly tears down any previous connection attempt/session for this
    /// account before a new one starts - called at the very top of
    /// backend::irc::spawn(), before next_generation(). Without this, an old
    /// task that's still mid-graceful-QUIT (see disconnect()) or still stuck
    /// connecting stayed alive and fully registered (its Sender still
    /// sitting in irc_handles, its AbortHandle still in task_handles) at the
    /// same time a new spawn() started a second, independent connection
    /// attempt under the same nick - two live connections to the same IRC
    /// server as the same nick is exactly the kind of thing a real network's
    /// anti-clone/anti-flood logic can silently wedge (confirmed live: this,
    /// not a plain slow network, was the actual cause behind accounts
    /// getting permanently stuck at "connecting" after a fast disconnect-
    /// then-reconnect - the generation guard on finish_connection() only
    /// ever protected the *cleanup* from a stale task stomping a newer one's
    /// state, it never stopped the two tasks from racing each other in the
    /// first place). Aborting here also fixes disconnect() picking the wrong
    /// branch: it decides whether to send a graceful QUIT purely by whether
    /// *any* irc_handle exists, including a stale one left by a superseded
    /// generation, which could make it try to gracefully quit a connection
    /// that isn't actually the live one, instead of aborting the task that
    /// really needs cancelling.
    pub fn reset_connection(&self, account_id: &str) {
        if let Some(handle) = self.irc_handles.lock().unwrap().remove(account_id) {
            let _ = handle.sender.send_quit(&handle.quit_message);
        }
        if let Some(handle) = self.task_handles.lock().unwrap().remove(account_id) {
            handle.abort();
        }
    }

    pub fn discord_member_window(&self, buffer_id: &str) -> Vec<serde_json::Value> {
        self.discord_member_windows.lock().unwrap().get(buffer_id).cloned().unwrap_or_default()
    }

    pub fn set_discord_member_window(&self, buffer_id: &str, members: Vec<serde_json::Value>) {
        self.discord_member_windows.lock().unwrap().insert(buffer_id.to_string(), members);
    }

    pub fn set_presence(&self, buffer_id: &str, members: serde_json::Value) {
        self.presence.lock().unwrap().insert(buffer_id.to_string(), members);
    }

    pub fn set_presence_total(&self, buffer_id: &str, total: usize) {
        self.presence_total.lock().unwrap().insert(buffer_id.to_string(), total);
    }

    pub fn get_presence_total(&self, buffer_id: &str) -> Option<usize> {
        self.presence_total.lock().unwrap().get(buffer_id).copied()
    }

    pub fn get_presence(&self, buffer_id: &str) -> Option<serde_json::Value> {
        self.presence.lock().unwrap().get(buffer_id).cloned()
    }

    pub fn clear_presence(&self, state: &AppState, buffer_id: &str) {
        let had = self.presence.lock().unwrap().remove(buffer_id).is_some();
        self.presence_total.lock().unwrap().remove(buffer_id);
        if had {
            state.events.emit("presenceChange", json!({ "bufferId": buffer_id, "members": [] }));
        }
    }

    pub fn set_discord_buffer_emojis(&self, buffer_id: &str, emojis: Vec<serde_json::Value>) {
        self.discord_buffer_emojis.lock().unwrap().insert(buffer_id.to_string(), emojis);
    }

    /// Records one place emoji come from, replacing what was known about it.
    pub fn set_emoji_source(&self, account_id: &str, source: crate::model::EmojiSource) {
        self.emoji_catalogue
            .lock()
            .unwrap()
            .entry(account_id.to_string())
            .or_default()
            .insert(source.id.clone(), source);
    }

    /// Forgets a source and the ones named under it (`id:...`), for a set that is rebuilt whole.
    pub fn clear_emoji_sources(&self, account_id: &str, id: &str) {
        if let Some(sources) = self.emoji_catalogue.lock().unwrap().get_mut(account_id) {
            let under = format!("{id}:");
            sources.retain(|have, _| have != id && !have.starts_with(&under));
        }
    }

    /// Everything this account can reach, newest knowledge of each source.
    pub fn emoji_catalogue(&self, account_id: &str) -> Vec<crate::model::EmojiSource> {
        self.emoji_catalogue
            .lock()
            .unwrap()
            .get(account_id)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether this account may use its emoji anywhere - Discord Nitro.
    pub fn set_emoji_unrestricted(&self, account_id: &str, yes: bool) {
        let mut all = self.emoji_unrestricted.lock().unwrap();
        if yes {
            all.insert(account_id.to_string());
        } else {
            all.remove(account_id);
        }
    }

    pub fn set_discord_premium(&self, account_id: &str, premium_type: u8) {
        self.discord_premium.lock().unwrap().insert(account_id.to_string(), premium_type);
    }

    /// The account's Nitro tier, or none where READY has not said.
    pub fn discord_premium(&self, account_id: &str) -> u8 {
        self.discord_premium.lock().unwrap().get(account_id).copied().unwrap_or(0)
    }

    pub fn emoji_unrestricted(&self, account_id: &str) -> bool {
        self.emoji_unrestricted.lock().unwrap().contains(account_id)
    }

    pub fn get_discord_buffer_emojis(&self, buffer_id: &str) -> Vec<serde_json::Value> {
        self.discord_buffer_emojis.lock().unwrap().get(buffer_id).cloned().unwrap_or_default()
    }

    pub fn set_own_identity(&self, account_id: &str, name: &str) {
        self.own_identity.lock().unwrap().insert(account_id.to_string(), name.to_string());
    }

    pub fn own_identity(&self, account_id: &str) -> Option<String> {
        self.own_identity.lock().unwrap().get(account_id).cloned()
    }

    /// Remembers which Discord channel a buffer is showing.
    ///
    /// Also published on the buffer itself as `remoteId`. Both, rather than
    /// one: the map is what the gateway dispatches are matched through and is
    /// keyed the other way round, while the field is what a frontend needs to
    /// turn a `<#id>` in a message body into the channel's name.
    pub fn set_discord_channel(&self, state: &AppState, buffer_id: &str, channel_id: &str) {
        self.discord_channels.lock().unwrap().insert(buffer_id.to_string(), channel_id.to_string());
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.remote_id.as_deref() != Some(channel_id) => {
                    b.remote_id = Some(channel_id.to_string());
                    Some(b.clone())
                }
                _ => None,
            }
        };
        // Only on a real change: this is called again for every channel on
        // every reconnect, and a frontend redrawing its whole list each time
        // would flicker.
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// The buffer showing a Discord channel, if one exists - the reverse of
    /// discord_channels, needed because gateway dispatches are keyed by
    /// channel id while everything else here is keyed by buffer.
    /// (account, guild) -> the buffer whose member list was last asked for.
    ///
    /// GUILD_MEMBER_LIST_UPDATE identifies its list by guild and a
    /// permissions-derived id rather than by channel, so the reply cannot be
    /// matched back to a channel on its own - this remembers who asked.
    pub fn set_discord_member_list_target(&self, account_id: &str, guild_id: &str, buffer_id: &str) {
        self.discord_member_list_targets
            .lock()
            .unwrap()
            .insert((account_id.to_string(), guild_id.to_string()), buffer_id.to_string());
    }

    pub fn discord_member_list_target(&self, account_id: &str, guild_id: &str) -> Option<String> {
        self.discord_member_list_targets.lock().unwrap().get(&(account_id.to_string(), guild_id.to_string())).cloned()
    }

    /// Whether the list is now another one than it was.
    pub fn set_discord_voice_channels(&self, account_id: &str, guild_id: &str, channels: Vec<VoiceChannelEntry>) -> bool {
        let mut all = self.discord_voice_channels.lock().unwrap();
        let held = all.entry((account_id.to_string(), guild_id.to_string())).or_default();
        let changed = *held != channels;
        *held = channels;
        changed
    }

    pub fn discord_voice_channels(&self, account_id: &str, guild_id: &str) -> Vec<VoiceChannelEntry> {
        self.discord_voice_channels.lock().unwrap().get(&(account_id.to_string(), guild_id.to_string())).cloned().unwrap_or_default()
    }

    /// What a stage is about right now, while it is live. Gone when the stage
    /// ends, which is when Discord deletes the stage instance.
    pub fn set_discord_stage_topic(&self, account_id: &str, channel_id: &str, topic: Option<&str>) {
        let mut all = self.discord_stage_topics.lock().unwrap();
        let key = (account_id.to_string(), channel_id.to_string());
        match topic {
            Some(t) => all.insert(key, t.to_string()),
            None => all.remove(&key),
        };
    }

    pub fn discord_stage_topic(&self, account_id: &str, channel_id: &str) -> Option<String> {
        self.discord_stage_topics.lock().unwrap().get(&(account_id.to_string(), channel_id.to_string())).cloned()
    }

    /// The same, carrying what they are doing in there.
    ///
    /// Discord puts these on every voice state it sends, and they are the only
    /// notice anyone gets that a screen is being shared or a camera is on -
    /// there is no separate dispatch for it.
    pub fn set_discord_voice_presence(
        &self,
        account_id: &str,
        user_id: &str,
        channel_id: Option<&str>,
        name: Option<&str>,
        avatar_url: Option<&str>,
        flags: VoiceFlags,
    ) -> Option<String> {
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            self.remember_discord_name(account_id, user_id, name);
        }
        if let Some(url) = avatar_url.filter(|u| !u.is_empty()) {
            self.remember_discord_avatar(account_id, user_id, url);
        }
        let mut states = self.discord_voice_states.lock().unwrap();
        let key = (account_id.to_string(), user_id.to_string());
        match channel_id {
            Some(c) => states
                .insert(key, VoicePresence { channel_id: c.to_string(), flags })
                .map(|p| p.channel_id),
            None => states.remove(&key).map(|p| p.channel_id),
        }
    }

    /// Everyone currently in a voice channel, excluding `except`.
    pub fn discord_voice_occupants(&self, account_id: &str, channel_id: &str, except: &str) -> Vec<String> {
        self.discord_voice_states
            .lock()
            .unwrap()
            .iter()
            .filter(|((a, u), p)| a == account_id && p.channel_id == channel_id && u != except)
            .map(|((_, u), _)| u.clone())
            .collect()
    }

    /// Records what to call someone, from wherever their name was seen.
    ///
    /// Kept after they leave a channel: names change rarely, and having one
    /// ready matters more than the handful of bytes it costs.
    pub fn remember_discord_name(&self, account_id: &str, user_id: &str, name: &str) {
        if name.is_empty() {
            return;
        }
        self.discord_voice_names
            .lock()
            .unwrap()
            .insert((account_id.to_string(), user_id.to_string()), name.to_string());
    }

    /// Records somebody's picture, from wherever it was seen.
    ///
    /// Kept like the name is, and for a better reason: a voice state in a
    /// direct call carries no member object at all, so the only chance to
    /// learn a face there is a message they sent earlier.
    pub fn remember_discord_avatar(&self, account_id: &str, user_id: &str, url: &str) {
        if url.is_empty() {
            return;
        }
        self.discord_voice_avatars
            .lock()
            .unwrap()
            .insert((account_id.to_string(), user_id.to_string()), url.to_string());
    }

    /// What this account has previously learned to call somebody.
    ///
    /// A typing notice from a DM carries no member object to read a name
    /// out of, and "Someone is typing" is worse than the name we already
    /// saw on their last message.
    /// Every name this account has seen, with whose it is.
    ///
    /// The reverse of discord_known_name, and for the one thing that needs
    /// the mapping that way round: turning a name somebody typed into the id
    /// Discord pings on.
    pub fn discord_known_names(&self, account_id: &str) -> Vec<(String, String)> {
        self.discord_voice_names
            .lock()
            .unwrap()
            .iter()
            .filter(|((account, _), _)| account == account_id)
            .map(|((_, user_id), name)| (name.clone(), user_id.clone()))
            .collect()
    }

    pub fn discord_known_name(&self, account_id: &str, user_id: &str) -> Option<String> {
        self.discord_voice_names
            .lock()
            .unwrap()
            .get(&(account_id.to_string(), user_id.to_string()))
            .cloned()
    }

    /// The same, with what each of them is doing.
    /// Records a new offer, unless this person already has too many waiting.
    ///
    /// Returns None when the offer was dropped, so the caller can say so in
    /// the log rather than the offer vanishing without explanation.
    pub fn add_dcc_offer(&self, transfer: DccTransfer) -> Option<DccTransfer> {
        let mut list = self.dcc_transfers.lock().unwrap();
        let waiting = list
            .iter()
            .filter(|t| t.account_id == transfer.account_id && t.from == transfer.from && t.state == DccState::Offered)
            .count();
        if waiting >= DCC_PENDING_PER_NICK {
            return None;
        }
        list.insert(0, transfer.clone());
        list.truncate(DCC_KEEP);
        Some(transfer)
    }

    pub fn set_irc_transport(&self, account_id: &str, transport: Option<crate::net::tor::Transport>) {
        let mut map = self.irc_transports.lock().unwrap();
        match transport {
            Some(t) => {
                map.insert(account_id.to_string(), t);
            }
            None => {
                map.remove(account_id);
            }
        }
    }

    pub fn irc_transport(&self, account_id: &str) -> Option<crate::net::tor::Transport> {
        self.irc_transports.lock().unwrap().get(account_id).cloned()
    }

    /// Puts a transfer back, without the checks a new offer goes through.
    ///
    /// For history read off disk: it has already happened, so there is nothing
    /// to rate-limit and nobody to refuse.
    pub fn push_dcc_transfer(&self, transfer: DccTransfer) {
        let mut list = self.dcc_transfers.lock().unwrap();
        if list.iter().any(|t| t.id == transfer.id) {
            return;
        }
        list.push(transfer);
        list.sort_by_key(|t| std::cmp::Reverse(t.started_at));
        list.truncate(DCC_KEEP);
    }

    pub fn dcc_transfers(&self) -> Vec<DccTransfer> {
        self.dcc_transfers.lock().unwrap().clone()
    }

    pub fn dcc_transfer(&self, id: &str) -> Option<DccTransfer> {
        self.dcc_transfers.lock().unwrap().iter().find(|t| t.id == id).cloned()
    }

    /// How many are offered or running, against the concurrency limit.
    pub fn dcc_active_count(&self) -> usize {
        self.dcc_transfers.lock().unwrap().iter().filter(|t| t.state.active()).count()
    }

    /// Applies `edit` to one transfer and hands back what it became.
    pub fn update_dcc(&self, id: &str, edit: impl FnOnce(&mut DccTransfer)) -> Option<DccTransfer> {
        let mut list = self.dcc_transfers.lock().unwrap();
        let t = list.iter_mut().find(|t| t.id == id)?;
        edit(t);
        Some(t.clone())
    }

    /// Takes settled transfers out of the list, and says which went.
    ///
    /// Only what has finished, failed or been turned down: one that is still
    /// offered or moving is a socket and a decision, not a line of history,
    /// and is cancelled first if it is to go.
    pub fn forget_dcc(&self, mut goes: impl FnMut(&DccTransfer) -> bool) -> Vec<String> {
        let mut list = self.dcc_transfers.lock().unwrap();
        let mut gone = Vec::new();
        list.retain(|t| {
            let settled = matches!(t.state, DccState::Done | DccState::Failed | DccState::Declined);
            if settled && goes(t) {
                gone.push(t.id.clone());
                false
            } else {
                true
            }
        });
        gone
    }

    /// Stops everything belonging to an account that is going away.
    ///
    /// A transfer outliving the connection that carried its offer would be a
    /// socket nobody is watching any more.
    pub fn cancel_dcc_for_account(&self, account_id: &str) {
        for t in self.dcc_transfers.lock().unwrap().iter_mut() {
            if t.account_id == account_id && t.state.active() {
                t.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                if t.state == DccState::Offered {
                    t.state = DccState::Declined;
                    t.error = Some("disconnected before it was answered".to_string());
                }
            }
        }
    }

    pub fn discord_voice_roster(&self, account_id: &str, channel_id: &str) -> Vec<VoiceRosterEntry> {
        let names = self.discord_voice_names.lock().unwrap();
        let avatars = self.discord_voice_avatars.lock().unwrap();
        let mut out: Vec<VoiceRosterEntry> = self
            .discord_voice_states
            .lock()
            .unwrap()
            .iter()
            .filter(|((a, _), p)| a == account_id && p.channel_id == channel_id)
            .map(|((a, u), p)| {
                let key = (a.clone(), u.clone());
                VoiceRosterEntry {
                    user_id: u.clone(),
                    name: names.get(&key).cloned().unwrap_or_else(|| u.clone()),
                    avatar_url: avatars.get(&key).cloned(),
                    flags: p.flags,
                }
            })
            .collect();
        // Stable order, so a list does not reshuffle itself on every update.
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }

    /// Which guild a voice channel belongs to, if it is one we know about.
    pub fn discord_guild_of_voice_channel(&self, account_id: &str, channel_id: &str) -> Option<String> {
        self.discord_voice_channels
            .lock()
            .unwrap()
            .iter()
            .find(|((a, _), channels)| a == account_id && channels.iter().any(|c| c.id == channel_id))
            .map(|((_, g), _)| g.clone())
    }

    pub fn set_discord_voice_self(&self, account_id: &str, channel_id: Option<&str>) {
        let mut own = self.discord_voice_self.lock().unwrap();
        match channel_id {
            Some(c) => own.insert(account_id.to_string(), c.to_string()),
            None => own.remove(account_id),
        };
    }

    pub fn discord_voice_self(&self, account_id: &str) -> Option<String> {
        self.discord_voice_self.lock().unwrap().get(account_id).cloned()
    }

    /// Records that a conversation is ringing, or has stopped.
    ///
    /// Returns whether that was news. Discord repeats CALL_UPDATE for every
    /// change to a call - somebody muting, somebody's video - and each one
    /// carries the same ringing list, so without this a single call would
    /// re-announce itself several times and a frontend would restart its
    /// ringtone on each.
    pub fn set_ringing(&self, buffer_id: &str, account_id: &str, channel_id: &str, ringing: bool) -> bool {
        let mut calls = self.ringing_calls.lock().unwrap();
        if ringing {
            calls
                .insert(buffer_id.to_string(), (account_id.to_string(), channel_id.to_string()))
                .is_none()
        } else {
            calls.remove(buffer_id).is_some()
        }
    }

    /// Everything ringing right now, for a frontend that has just connected.
    pub fn ringing_calls(&self) -> Vec<(String, String, String)> {
        self.ringing_calls
            .lock()
            .unwrap()
            .iter()
            .map(|(buffer, (account, channel))| (buffer.clone(), account.clone(), channel.clone()))
            .collect()
    }

    /// The buffer showing a Discord channel, for one account.
    ///
    /// Scoped, for the same reason the Matrix one is: two accounts signed in
    /// here can be in the same guild, and each has its own buffer for its
    /// channels. Unscoped, a call arriving on one account could ring against
    /// the other account's conversation.
    pub fn discord_buffer_for_channel(&self, account_id: &str, channel_id: &str) -> Option<String> {
        let prefix = format!("{account_id}|");
        self.discord_channels
            .lock()
            .unwrap()
            .iter()
            .find(|(buffer_id, channel)| channel.as_str() == channel_id && buffer_id.starts_with(&prefix))
            .map(|(buffer_id, _)| buffer_id.clone())
    }

    /// The gateway session this account is on.
    ///
    /// Kept because an interaction - running a slash command, pressing a
    /// button - has to say which live session it came from, and Discord
    /// refuses one that names a session it has never heard of. The value is
    /// only handed out by the gateway at READY, and only to whoever holds the
    /// socket, so it is remembered here rather than asked for.
    pub fn set_discord_gateway_session(&self, account_id: &str, session_id: &str) {
        self.discord_gateway_sessions.lock().unwrap().insert(account_id.to_string(), session_id.to_string());
    }

    pub fn discord_gateway_session(&self, account_id: &str) -> Option<String> {
        self.discord_gateway_sessions.lock().unwrap().get(account_id).cloned()
    }

    pub fn get_discord_channel(&self, buffer_id: &str) -> Option<String> {
        self.discord_channels.lock().unwrap().get(buffer_id).cloned()
    }

    pub fn set_discord_guild(&self, buffer_id: &str, guild_id: &str) {
        self.discord_guild_id.lock().unwrap().insert(buffer_id.to_string(), guild_id.to_string());
    }

    pub fn get_discord_guild(&self, buffer_id: &str) -> Option<String> {
        self.discord_guild_id.lock().unwrap().get(buffer_id).cloned()
    }

    /// One account's buffers in a guild.
    ///
    /// For a guild that has gone away: leaving one from another client, or
    /// being removed from it, has to take its channels with it rather than
    /// leaving them sitting there looking joinable.
    ///
    /// Scoped to the account, and that is the whole point. Two accounts
    /// signed in here can be in the same server, and this map is keyed by
    /// buffer alone - so answering the question guild-wide meant one account
    /// being kicked took the other account's channels with it, and one
    /// account's permission check could delete the other's buffers.
    /// Records what an account has muted in one guild, replacing whatever was
    /// held for it. Discord sends an entry whole, both in READY and in an
    /// update, so a merge would only ever preserve an override that has since
    /// been taken off.
    pub fn set_discord_mute(&self, account_id: &str, guild_key: &str, mute: DiscordMute) {
        self.discord_mutes
            .lock()
            .unwrap()
            .insert((account_id.to_string(), guild_key.to_string()), mute);
    }

    /// What this account says about a channel on Discord: what was set on it,
    /// and what that comes to once its server is taken into account.
    pub fn discord_notify(&self, account_id: &str, guild_key: &str, channel_id: &str) -> (crate::notify::NotifyLevel, crate::notify::NotifyLevel) {
        let mutes = self.discord_mutes.lock().unwrap();
        match mutes.get(&(account_id.to_string(), guild_key.to_string())) {
            Some(entry) => entry.levels(channel_id),
            None => (crate::notify::NotifyLevel::Default, crate::notify::NotifyLevel::Default),
        }
    }

    pub fn discord_buffers_in_guild(&self, account_id: &str, guild_id: &str) -> Vec<String> {
        let prefix = format!("{account_id}|");
        self.discord_guild_id
            .lock()
            .unwrap()
            .iter()
            .filter(|(buffer_id, g)| g.as_str() == guild_id && buffer_id.starts_with(&prefix))
            .map(|(buffer_id, _)| buffer_id.clone())
            .collect()
    }

    /// Replaces this account's whole friends snapshot - called once from
    /// READY (see backend/discord/gateway.rs), never incrementally, since that's
    /// the only point a full, authoritative relationships list exists.
    /// Live changes after that are per-user PRESENCE_UPDATE patches via
    /// update_discord_presence below, not further full replaces.
    pub fn set_discord_friends(&self, account_id: &str, friends: Vec<serde_json::Value>) {
        self.discord_friends.lock().unwrap().insert(account_id.to_string(), friends);
    }

    pub fn get_discord_friends(&self, account_id: &str) -> Vec<serde_json::Value> {
        self.discord_friends.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// Patches one friend's live status in place from a PRESENCE_UPDATE
    /// dispatch. Returns false (no-op) for a user_id not already in the
    /// friends list (a guild-mate's presence, not a friend's - Discord's
    /// gateway sends PRESENCE_UPDATE for both once subscribed) or when the
    /// status didn't actually change, so backend/discord/presence.rs can skip
    /// emitting a redundant discordPresenceUpdate event.
    pub fn update_discord_presence(&self, account_id: &str, user_id: &str, status: &str) -> bool {
        let mut friends = self.discord_friends.lock().unwrap();
        let Some(list) = friends.get_mut(account_id) else { return false };
        let Some(friend) = list.iter_mut().find(|f| f["userId"] == user_id) else { return false };
        if friend["status"].as_str() == Some(status) {
            return false;
        }
        friend["status"] = serde_json::Value::String(status.to_string());
        true
    }

    /// Ties a buffer to its Matrix room, both ways.
    ///
    /// Published on the buffer as `remoteId` as well as kept in the map, the
    /// same pairing set_discord_channel makes and for a related reason: the
    /// map is how events find their buffer, while the field is how a frontend
    /// recognises the room it just asked to join - the buffer's own id is
    /// derived from a name nothing knows until the room's state arrives.
    pub fn set_matrix_room(&self, state: &AppState, buffer_id: &str, room_id: &str) {
        self.matrix_rooms.lock().unwrap().insert(buffer_id.to_string(), room_id.to_string());
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.remote_id.as_deref() != Some(room_id) => {
                    b.remote_id = Some(room_id.to_string());
                    Some(b.clone())
                }
                _ => None,
            }
        };
        // Only on a real change - this runs again for every room on every
        // reconnect, and a frontend redrawing its whole list each time would
        // flicker.
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Every room this account currently has a buffer for.
    ///
    /// Used to say "already joined" against a directory listing - a join
    /// button that quietly does nothing because you are in the room is worse
    /// than no button.
    pub fn matrix_joined_rooms(&self, account_id: &str) -> std::collections::HashSet<String> {
        let prefix = format!("{account_id}|");
        self.matrix_rooms
            .lock()
            .unwrap()
            .iter()
            .filter(|(buffer_id, _)| buffer_id.starts_with(&prefix))
            .map(|(_, room_id)| room_id.clone())
            .collect()
    }

    /// Marks a buffer as waiting for the service to say what is in it, and
    /// tells everybody. Emitting from here rather than leaving it to callers
    /// is what makes the room appear in the list the moment it is set.
    /// Says whether a buffer's own connection is up, and why not when it is
    /// not - see model::BufferLink. Broadcast only when it changes, since
    /// a retry loop sets the same answer on every attempt.
    pub fn set_buffer_link(&self, state: &AppState, buffer_id: &str, link: Option<model::BufferLink>) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.link == link {
                return;
            }
            buffer.link = link;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    /// Puts a warning on a conversation, or takes it off. Broadcast only when it
    /// changes, so a notice Steam says again is not announced again.
    pub fn set_buffer_notice(&self, state: &AppState, buffer_id: &str, notice: Option<model::BufferNotice>) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.notice == notice {
                return;
            }
            buffer.notice = notice;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    pub fn set_buffer_syncing(&self, state: &AppState, buffer_id: &str, syncing: bool) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(buffer) if buffer.syncing != syncing => {
                    buffer.syncing = syncing;
                    Some(buffer.clone())
                }
                _ => None,
            }
        };
        if let Some(buffer) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&buffer).unwrap());
        }
    }

    pub fn get_matrix_room(&self, buffer_id: &str) -> Option<String> {
        self.matrix_rooms.lock().unwrap().get(buffer_id).cloned()
    }

    /// Reverse of get_matrix_room - which buffer (if any) a room id is
    /// currently mapped to. Used by open_dm to detect and reconcile a
    /// race against the background sync loop, which runs concurrently and
    /// can independently discover (and buffer, under a worse name - see
    /// open_dm's own doc comment) the exact same freshly-created room.
    pub fn get_buffer_id_for_matrix_room(&self, account_id: &str, room_id: &str) -> Option<String> {
        self.matrix_buffer_for_room(account_id, room_id)
    }

    pub fn set_matrix_room_name(&self, account_id: &str, room_id: &str, name: &str, kind: &str) {
        self.matrix_room_names
            .lock()
            .unwrap()
            .insert((account_id.to_string(), room_id.to_string()), (name.to_string(), kind.to_string()));
    }

    pub fn get_matrix_room_name(&self, account_id: &str, room_id: &str) -> Option<(String, String)> {
        self.matrix_room_names.lock().unwrap().get(&(account_id.to_string(), room_id.to_string())).cloned()
    }

    /// An already-known "dm"-kind room this account shares with
    /// `target_user_id`, if any - used by backend/matrix/mod.rs's open_dm
    /// to reuse an existing DM instead of creating a duplicate one every
    /// time "Open DM" is clicked. A plain linear scan of this account's
    /// rooms (cheap at the scale of rooms a single account realistically
    /// has, same reasoning as matrix_rooms_containing_member).
    pub fn find_matrix_dm_room(&self, account_id: &str, target_user_id: &str) -> Option<String> {
        let names = self.matrix_room_names.lock().unwrap();
        let members = self.matrix_room_members.lock().unwrap();
        names
            .iter()
            .filter(|((acct, _), (_, kind))| acct == account_id && kind == "dm")
            .find(|((_, room_id), _)| {
                members
                    .get(&(account_id.to_string(), room_id.clone()))
                    .is_some_and(|roster| roster.contains_key(target_user_id))
            })
            .map(|((_, room_id), _)| room_id.clone())
    }

    pub fn set_matrix_machine(&self, account_id: &str, session: std::sync::Arc<crate::backend::matrix::crypto::CryptoSession>) {
        self.matrix_machines.lock().unwrap().insert(account_id.to_string(), session);
    }

    pub fn get_matrix_machine(&self, account_id: &str) -> Option<std::sync::Arc<crate::backend::matrix::crypto::CryptoSession>> {
        self.matrix_machines.lock().unwrap().get(account_id).cloned()
    }

    pub fn remove_matrix_machine(&self, account_id: &str) {
        self.matrix_machines.lock().unwrap().remove(account_id);
    }

    /// Records this sync's encryption check for a room and reflects it
    /// onto the buffer's own `encrypted` field (re-broadcast in place -
    /// same "re-send the whole buffer object" convention set_matrix_room_
    /// avatar/refresh_buffer_activity already use), driving the input
    /// field's lock/unlock indicator. `is_encrypted` only ever *sets*
    /// matrix_encrypted_rooms, never clears it - the spec forbids
    /// un-encrypting a room once turned on, so a stray `false` result on
    /// some later sync (there shouldn't be one, but this doesn't trust
    /// that) can't un-confirm it. The buffer field itself mirrors
    /// whichever is true.
    pub fn set_matrix_room_encrypted(&self, state: &AppState, buffer_id: &str, is_encrypted: bool) {
        if is_encrypted {
            self.matrix_encrypted_rooms.lock().unwrap().insert(buffer_id.to_string());
        }
        let confirmed = self.matrix_encrypted_rooms.lock().unwrap().contains(buffer_id);
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.encrypted != Some(confirmed) => {
                    b.encrypted = Some(confirmed);
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Says whether a conversation is encrypted, for the services where that is something a person turns on (XMPP's OMEMO), as
    /// the lock beside the message box.
    pub fn set_buffer_encrypted(&self, state: &AppState, buffer_id: &str, on: bool) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.encrypted != Some(on) => {
                    b.encrypted = Some(on);
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    pub fn is_matrix_room_encrypted(&self, buffer_id: &str) -> bool {
        self.matrix_encrypted_rooms.lock().unwrap().contains(buffer_id)
    }

    /// Records a reaction event we just learned about (ours or anyone
    /// else's) so a later `m.room.redaction` targeting it can be resolved -
    /// see matrix_reaction_targets's doc comment. `is_me` additionally
    /// populates matrix_own_reactions so our own un-react (toggleReaction)
    /// can find its event id by (buffer, message, emoji) without a
    /// reverse scan.
    pub fn record_matrix_reaction_event(&self, buffer_id: &str, msg_id: &str, emoji: &str, event_id: &str, is_me: bool, sender: &str) {
        {
            let mut targets = self.matrix_reaction_targets.lock().unwrap();
            // One entry per reaction seen, and only a redaction takes one out
            // again - which most reactions never get. Left alone it is a list
            // of everything anybody has ever reacted with in front of us.
            cap_cache(&mut targets, CACHE_LIMIT);
            targets.insert(
                event_id.to_string(),
                ReactionEvent { buffer_id: buffer_id.to_string(), msg_id: msg_id.to_string(), emoji: emoji.to_string(), is_me, sender: sender.to_string() },
            );
        }
        if is_me {
            let mut mine = self.matrix_own_reactions.lock().unwrap();
            cap_cache(&mut mine, CACHE_LIMIT);
            mine.insert((buffer_id.to_string(), msg_id.to_string(), emoji.to_string()), event_id.to_string());
        }
    }

    pub fn get_matrix_own_reaction_event(&self, buffer_id: &str, msg_id: &str, emoji: &str) -> Option<String> {
        self.matrix_own_reactions.lock().unwrap().get(&(buffer_id.to_string(), msg_id.to_string(), emoji.to_string())).cloned()
    }

    /// Looks up and forgets a reaction event id in one step - a redaction
    /// only ever needs to resolve to its target once (the reaction is
    /// gone afterward either way), so removing it here also keeps these
    /// maps from growing unboundedly over a long-running buffer's life.
    pub fn take_matrix_reaction_target(&self, event_id: &str) -> Option<(String, String, String, bool)> {
        let target = self.matrix_reaction_targets.lock().unwrap().remove(event_id);
        if let Some(ReactionEvent { buffer_id, msg_id, emoji, is_me: true, .. }) = &target {
            self.matrix_own_reactions.lock().unwrap().remove(&(buffer_id.clone(), msg_id.clone(), emoji.clone()));
        }
        target.map(|r| (r.buffer_id, r.msg_id, r.emoji, r.is_me))
    }

    /// Who has reacted to a message with one emoji, as far as this session has
    /// seen: the ids of the senders, in no particular order. A reaction seen
    /// before this started is only here if the room's history was read again,
    /// so a short list is an honest answer and an empty one is "not known".
    pub fn matrix_reactors(&self, buffer_id: &str, msg_id: &str, emoji: &str) -> Vec<String> {
        let mut who: Vec<String> = self
            .matrix_reaction_targets
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.buffer_id == buffer_id && r.msg_id == msg_id && r.emoji == emoji)
            .map(|r| r.sender.clone())
            .collect();
        who.sort();
        who.dedup();
        who
    }

    /// What a room member is called in this room, if it is known.
    pub fn matrix_member_name(&self, account_id: &str, room_id: &str, user_id: &str) -> Option<String> {
        self.matrix_room_members
            .lock()
            .unwrap()
            .get(&(account_id.to_string(), room_id.to_string()))
            .and_then(|roster| roster.get(user_id))
            .cloned()
            .filter(|n| !n.is_empty())
    }

    pub fn insert_matrix_verification(&self, account_id: &str, id: &str, v: crate::backend::matrix::verification::ActiveVerification) {
        self.matrix_verifications.lock().unwrap().insert((account_id.to_string(), id.to_string()), v);
    }

    pub fn get_matrix_verification(&self, account_id: &str, id: &str) -> Option<crate::backend::matrix::verification::ActiveVerification> {
        self.matrix_verifications.lock().unwrap().get(&(account_id.to_string(), id.to_string())).cloned()
    }

    /// Changes one that is still there, in place.
    ///
    /// Not "write this copy back": the sync loop and the window's calls both work on a verification with awaits in the
    /// middle, and writing a whole copy back undid what the other had stored meanwhile - or brought back one that had
    /// just been cancelled.
    pub fn modify_matrix_verification(&self, account_id: &str, id: &str, change: impl FnOnce(&mut crate::backend::matrix::verification::ActiveVerification)) {
        if let Some(v) = self.matrix_verifications.lock().unwrap().get_mut(&(account_id.to_string(), id.to_string())) {
            change(v);
        }
    }

    pub fn remove_matrix_verification(&self, account_id: &str, id: &str) {
        self.matrix_verifications.lock().unwrap().remove(&(account_id.to_string(), id.to_string()));
    }

    /// Every verification tracked for one account - used both to enforce
    /// "one at a time per account" (start_verification cancels these first)
    /// and by the sync loop's per-account tick to know which entries to poll,
    /// and which incoming requests it has already surfaced.
    pub fn matrix_verification_ids_for_account(&self, account_id: &str) -> Vec<String> {
        self.matrix_verifications.lock().unwrap().keys().filter(|(account, _)| account == account_id).map(|(_, id)| id.clone()).collect()
    }

    pub fn mark_matrix_backup_enabled(&self, account_id: &str) {
        self.matrix_backup_enabled.lock().unwrap().insert(account_id.to_string());
    }

    pub fn has_matrix_backup(&self, account_id: &str) -> bool {
        self.matrix_backup_enabled.lock().unwrap().contains(account_id)
    }

    pub fn set_matrix_member_avatar(&self, account_id: &str, user_id: &str, avatar_url: &str) {
        self.matrix_member_avatars.lock().unwrap().insert((account_id.to_string(), user_id.to_string()), avatar_url.to_string());
    }

    pub fn get_matrix_member_avatar(&self, account_id: &str, user_id: &str) -> Option<String> {
        self.matrix_member_avatars.lock().unwrap().get(&(account_id.to_string(), user_id.to_string())).cloned()
    }

    /// Sets a room's resolved avatar and, if the room's buffer already
    /// exists, updates it in place and re-broadcasts bufferListChange -
    /// same "re-send the whole buffer object" convention refresh_buffer_
    /// activity already uses for a lastActivityTs bump, just for a
    /// different field. A no-op broadcast-wise if the buffer doesn't exist
    /// yet (the avatar is still cached for whenever ensure_buffer creates
    /// it - see get_matrix_room_avatar, checked at that point).
    pub fn set_account_status_text(&self, account_id: &str, text: &str) {
        let mut all = self.account_status_text.lock().unwrap();
        if text.is_empty() {
            all.remove(account_id);
        } else {
            all.insert(account_id.to_string(), text.to_string());
        }
    }

    /// Holds an account's notifications to these conversations (and mentions, if `mentions`), or lets them go (`None`).
    pub fn set_quiet(&self, account_id: &str, quiet: Option<Quiet>) {
        let mut all = self.quiet.lock().unwrap();
        match quiet {
            Some(q) => {
                all.insert(account_id.to_string(), q);
            }
            None => {
                all.remove(account_id);
            }
        }
    }

    /// Whether a held account still announces this message.
    fn quiet_allows(&self, account_id: &str, remote: Option<&str>, is_highlight: bool) -> bool {
        match self.quiet.lock().unwrap().get(account_id) {
            None => true,
            Some(q) => (is_highlight && q.mentions) || remote.is_some_and(|r| q.allowed.iter().any(|a| a == r)),
        }
    }

    pub fn account_status_text(&self, account_id: &str) -> String {
        self.account_status_text.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// Records whether the person is away, and whether that changed.
    pub fn set_user_idle(&self, idle: bool) -> bool {
        self.user_idle.swap(idle, std::sync::atomic::Ordering::SeqCst) != idle
    }

    pub fn user_idle(&self) -> bool {
        self.user_idle.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether this account is idle because its person is away, rather than
    /// because they chose it.
    ///
    /// Only an account that is online is ever moved: Idle, Do not disturb and
    /// Invisible are what somebody said, and are kept until they say otherwise.
    /// Only where the service has an idle to move to, and not while in a call,
    /// which is somebody here by definition - the same two rules Discord's own
    /// client keeps.
    pub fn auto_idle_applies(&self, state: &AppState, account_id: &str) -> bool {
        auto_idle_rule(
            self.user_idle(),
            &self.account_status(account_id),
            crate::model::status_supported(account_id, "idle"),
            state.voice.current_channel(account_id).is_some(),
        )
    }

    /// What the account shows as: what its person chose, unless they are away
    /// and it is online.
    pub fn effective_status(&self, state: &AppState, account_id: &str) -> String {
        if self.auto_idle_applies(state, account_id) {
            "idle".to_string()
        } else {
            self.account_status(account_id)
        }
    }

    pub fn set_account_status(&self, account_id: &str, status: &str) {
        self.account_status.lock().unwrap().insert(account_id.to_string(), status.to_string());
    }

    /// Defaults to online: an account that has never been set is online, which
    /// is what connecting does regardless.
    pub fn account_status(&self, account_id: &str) -> String {
        self.account_status.lock().unwrap().get(account_id).cloned().unwrap_or_else(|| "online".to_string())
    }

    pub fn set_discord_gateway_sender(&self, account_id: &str, sender: tokio::sync::mpsc::UnboundedSender<String>) {
        self.discord_gateway_senders.lock().unwrap().insert(account_id.to_string(), sender);
    }

    pub fn clear_discord_gateway_sender(&self, account_id: &str) {
        self.discord_gateway_senders.lock().unwrap().remove(account_id);
    }

    pub fn discord_gateway_sender(&self, account_id: &str) -> Option<tokio::sync::mpsc::UnboundedSender<String>> {
        self.discord_gateway_senders.lock().unwrap().get(account_id).cloned()
    }

    /// Records this account's roles in a guild, answering whether they
    /// differ from what was there before.
    ///
    /// The first sighting is not a change: it is the baseline, and treating
    /// it as one would re-read every guild on the first member update after
    /// connecting.
    pub fn remember_discord_member(&self, guild_id: &str, user_id: &str, member: &serde_json::Value) {
        let mut members = self.discord_members.lock().unwrap();
        // A member window scrolled through a large guild is thousands of these,
        // each a JSON object, and every one of them stayed for the life of the
        // process. What they answer - when somebody joined - is asked about
        // whoever is on screen, so a ceiling costs a re-read at worst.
        cap_cache(&mut members, CACHE_LIMIT);
        members.insert((guild_id.to_string(), user_id.to_string()), member.clone());
    }

    pub fn discord_member(&self, guild_id: &str, user_id: &str) -> Option<serde_json::Value> {
        self.discord_members.lock().unwrap().get(&(guild_id.to_string(), user_id.to_string())).cloned()
    }

    /// Who owns a guild, which is the one permission that overrides every
    /// other: an owner may do anything in their own server, and Discord does
    /// not spell that out in any role.
    pub fn set_discord_guild_owner(&self, guild_id: &str, owner_id: &str) {
        self.discord_guild_owners.lock().unwrap().insert(guild_id.to_string(), owner_id.to_string());
    }

    pub fn discord_guild_owner(&self, guild_id: &str) -> Option<String> {
        self.discord_guild_owners.lock().unwrap().get(guild_id).cloned()
    }

    pub fn set_discord_guild_roles(&self, guild_id: &str, roles: Vec<serde_json::Value>) {
        self.discord_guild_roles.lock().unwrap().insert(guild_id.to_string(), roles);
    }

    /// Every role a guild has, as the service described it.
    ///
    /// Wanted whole rather than filtered, for the two questions that need all
    /// of them: what this account is allowed to do here, and which roles it
    /// could give somebody.
    pub fn discord_guild_roles(&self, guild_id: &str) -> Vec<serde_json::Value> {
        self.discord_guild_roles.lock().unwrap().get(guild_id).cloned().unwrap_or_default()
    }

    /// Every role in a guild that can be mentioned, most senior first.
    ///
    /// `mentionable` is the guild's own answer to "may an ordinary member
    /// ping this?" - offering the rest would be offering pings that come back
    /// as errors. @everyone is excluded: it is a role in the data and a
    /// keyword in the message, and Discord reads the keyword.
    pub fn discord_mentionable_roles(&self, guild_id: &str) -> Vec<serde_json::Value> {
        let all = self.discord_guild_roles.lock().unwrap();
        let Some(roles) = all.get(guild_id) else { return Vec::new() };
        let mut listed: Vec<(i64, serde_json::Value)> = roles
            .iter()
            .filter(|r| r["mentionable"].as_bool().unwrap_or(false))
            .filter(|r| r["id"].as_str() != Some(guild_id))
            .map(|r| {
                (
                    r["position"].as_i64().unwrap_or(0),
                    serde_json::json!({
                        "id": r["id"].as_str().unwrap_or(""),
                        "name": r["name"].as_str().unwrap_or(""),
                        // A role's colour is how people recognise it in a
                        // member list, so the picker can look like the thing
                        // being picked. Zero means "no colour of its own".
                        "colour": r["color"].as_i64().filter(|c| *c > 0).map(|c| format!("#{c:06x}")),
                    }),
                )
            })
            .collect();
        listed.sort_by_key(|l| std::cmp::Reverse(l.0));
        listed.into_iter().map(|(_, role)| role).collect()
    }

    /// The names of the roles somebody holds, in the guild's own order -
    /// which is its hierarchy, so the first is the one that matters most.
    /// `@everyone` is dropped: it is not a role anybody was given.
    pub fn discord_role_names(&self, guild_id: &str, held: &[serde_json::Value]) -> Vec<String> {
        let held: std::collections::HashSet<&str> = held.iter().filter_map(|v| v.as_str()).collect();
        let all = self.discord_guild_roles.lock().unwrap();
        let Some(roles) = all.get(guild_id) else { return Vec::new() };
        let mut named: Vec<(i64, String)> = roles
            .iter()
            .filter(|r| r["id"].as_str().is_some_and(|id| held.contains(id) && id != guild_id))
            .filter_map(|r| Some((r["position"].as_i64().unwrap_or(0), r["name"].as_str()?.to_string())))
            .collect();
        named.sort_by_key(|n| std::cmp::Reverse(n.0));
        named.into_iter().map(|(_, name)| name).collect()
    }

    /// Whether any role they hold can act on other people. The four bits that
    /// mean it: administrator, kick, ban, and managing other people's
    /// messages - which is what "moderator" means to anybody being asked.
    pub fn discord_roles_moderate(&self, guild_id: &str, held: &[serde_json::Value]) -> bool {
        const ADMINISTRATOR: u64 = 1 << 3;
        const KICK_MEMBERS: u64 = 1 << 1;
        const BAN_MEMBERS: u64 = 1 << 2;
        const MANAGE_MESSAGES: u64 = 1 << 13;
        let can_moderate = ADMINISTRATOR | KICK_MEMBERS | BAN_MEMBERS | MANAGE_MESSAGES;

        let held: std::collections::HashSet<&str> = held.iter().filter_map(|v| v.as_str()).collect();
        let all = self.discord_guild_roles.lock().unwrap();
        let Some(roles) = all.get(guild_id) else { return false };
        roles
            .iter()
            .filter(|r| r["id"].as_str().is_some_and(|id| held.contains(id)))
            .any(|r| r["permissions"].as_str().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0) & can_moderate != 0)
    }

    pub fn set_discord_own_roles(&self, group_id: &str, roles: Vec<String>) -> bool {
        let mut sorted = roles;
        sorted.sort();
        let mut all = self.discord_own_roles.lock().unwrap();
        match all.insert(group_id.to_string(), sorted.clone()) {
            Some(before) => before != sorted,
            None => false,
        }
    }

    /// Claims the right to re-read a guild, or notes that one more change
    /// arrived while somebody else is already doing it.
    pub fn try_start_guild_resync(&self, group_id: &str) -> bool {
        let mut running = self.discord_resync.lock().unwrap();
        match running.get_mut(group_id) {
            Some(again) => {
                *again = true;
                false
            }
            None => {
                running.insert(group_id.to_string(), false);
                true
            }
        }
    }

    /// Finishes a pass, answering whether anything changed while it ran and
    /// so whether the result it just wrote may already be out of date.
    pub fn finish_guild_resync(&self, group_id: &str) -> bool {
        self.discord_resync.lock().unwrap().remove(group_id).unwrap_or(false)
    }

    /// Records that a guild's channel list will need rebuilding once its
    /// gate lifts, and answers whether it still does.
    pub fn note_discord_gated(&self, group_id: &str, gated: bool) {
        let mut set = self.discord_gated.lock().unwrap();
        if gated {
            set.insert(group_id.to_string());
        } else {
            set.remove(group_id);
        }
    }

    pub fn take_discord_gated(&self, group_id: &str) -> bool {
        self.discord_gated.lock().unwrap().remove(group_id)
    }

    /// A rail entry as it currently stands, for a caller rebuilding one.
    ///
    /// Rebuilding from a REST fetch loses whatever the gateway alone knew -
    /// a guild's position is the order somebody dragged their servers into
    /// and is not in the REST guild object at all, so re-registering without
    /// it would silently reshuffle the rail.
    pub fn get_buffer_group(&self, group_id: &str) -> Option<crate::model::BufferGroup> {
        self.buffer_groups.lock().unwrap().get(group_id).cloned()
    }

    pub fn has_buffer_group(&self, group_id: &str) -> bool {
        self.buffer_groups.lock().unwrap().contains_key(group_id)
    }

    pub fn set_matrix_space_parent(&self, account_id: &str, child_room_id: &str, group_id: &str) {
        self.matrix_space_parents
            .lock()
            .unwrap()
            .insert((account_id.to_string(), child_room_id.to_string()), group_id.to_string());
    }

    pub fn get_matrix_space_parent(&self, account_id: &str, child_room_id: &str) -> Option<String> {
        self.matrix_space_parents.lock().unwrap().get(&(account_id.to_string(), child_room_id.to_string())).cloned()
    }

    /// The buffer showing a Matrix room, if one has been created for it.
    /// The buffer showing a Matrix room, for one account.
    ///
    /// Scoped to the account, because two accounts in this client can be in
    /// the same room and the answer is a different buffer for each. It was
    /// not: whichever the map happened to yield first was returned, so one
    /// account registering a space could remove the *other* account's buffer
    /// for a room they share, or file it under a group it does not belong to.
    pub fn matrix_buffer_for_room(&self, account_id: &str, room_id: &str) -> Option<String> {
        let prefix = format!("{account_id}|");
        self.matrix_rooms
            .lock()
            .unwrap()
            .iter()
            .find(|(buffer_id, room)| room.as_str() == room_id && buffer_id.starts_with(&prefix))
            .map(|(buffer_id, _)| buffer_id.clone())
    }

    pub fn set_matrix_room_avatar(&self, state: &AppState, account_id: &str, room_id: &str, avatar_url: &str) {
        self.matrix_room_avatars.lock().unwrap().insert((account_id.to_string(), room_id.to_string()), avatar_url.to_string());
        // This account's buffer for the room, not whichever account's the map
        // yields first - two accounts here can be in one room, and a picture
        // set for one of them is not a picture for the other's copy of it.
        let Some(buffer_id) = self.matrix_buffer_for_room(account_id, room_id) else { return };
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(&buffer_id) {
                Some(b) if b.avatar_url.as_deref() != Some(avatar_url) => {
                    b.avatar_url = Some(avatar_url.to_string());
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Sets what a conversation says it is for, whatever service it came from.
    /// Empty clears it. Broadcast only when it changed: a channel's topic is
    /// sent again on every reconnect.
    pub fn set_buffer_topic(&self, state: &AppState, buffer_id: &str, topic: &str) {
        let topic = topic.trim();
        let new = (!topic.is_empty()).then(|| topic.to_string());
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.topic != new => {
                    b.topic = new;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Marks a buffer as a forum: a list of posts rather than a conversation.
    /// Marks a conversation as age-restricted by its service, or not.
    pub fn set_buffer_age_restricted(&self, state: &AppState, buffer_id: &str, restricted: bool) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.age_restricted != restricted => {
                    b.age_restricted = restricted;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    pub fn set_buffer_forum(&self, state: &AppState, buffer_id: &str, forum: bool) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.forum != forum => {
                    b.forum = forum;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// The tags a forum offers its posts, as Discord described them.
    pub fn set_discord_forum_tags(&self, account_id: &str, channel_id: &str, tags: Vec<Value>) {
        self.discord_forum_tags.lock().unwrap().insert((account_id.to_string(), channel_id.to_string()), tags);
    }

    pub fn discord_forum_tags(&self, account_id: &str, channel_id: &str) -> Vec<Value> {
        self.discord_forum_tags.lock().unwrap().get(&(account_id.to_string(), channel_id.to_string())).cloned().unwrap_or_default()
    }

    /// Says a conversation cannot be written in, and why; `None` says it can.
    /// Broadcast only when it changes.
    pub fn set_buffer_read_only(&self, state: &AppState, buffer_id: &str, reason: Option<&str>) {
        let new = reason.map(str::to_string);
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.read_only != new => {
                    b.read_only = new;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Sets the channel's effective slowmode interval in seconds (0 = none or bypassed).
    pub fn set_buffer_slowmode(&self, state: &AppState, buffer_id: &str, seconds: u64) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.slowmode_secs != seconds => {
                    b.slowmode_secs = seconds;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// What the service counts as unread in a conversation, and how many of those mention this account: see
    /// `Buffer::unread_seed`. Said to the windows when it changes, which set their own count to it.
    pub fn set_buffer_unread(&self, state: &AppState, buffer_id: &str, unread: u32, mentions: u32) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if (b.unread_seed, b.mentions_seed) != (unread, mentions) => {
                    b.unread_seed = unread;
                    b.mentions_seed = mentions;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// A Matrix room's topic, kept against the room so a buffer made after it
    /// was read still gets it.
    pub fn set_matrix_room_topic(&self, state: &AppState, account_id: &str, room_id: &str, topic: &str) {
        self.matrix_room_topics.lock().unwrap().insert((account_id.to_string(), room_id.to_string()), topic.to_string());
        if let Some(buffer_id) = self.matrix_buffer_for_room(account_id, room_id) {
            self.set_buffer_topic(state, &buffer_id, topic);
        }
    }

    pub fn get_matrix_room_topic(&self, account_id: &str, room_id: &str) -> Option<String> {
        self.matrix_room_topics.lock().unwrap().get(&(account_id.to_string(), room_id.to_string())).cloned()
    }

    /// Files a buffer under a heading, in the order the service puts it.
    ///
    /// Broadcast only when something changed: guild channels are re-registered
    /// on every reconnect, and a client that redrew its whole list each time
    /// would flicker.
    pub fn set_buffer_category(&self, state: &AppState, buffer_id: &str, category: Option<&str>, position: i64) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.category.as_deref() != category || b.position != position => {
                    b.category = category.map(String::from);
                    b.position = position;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Gives a buffer a picture, whatever protocol it came from.
    ///
    /// A room's avatar for Matrix, the other person's for a direct message.
    /// Broadcast so a list already on screen redraws, and only when it
    /// actually changed - a DM's avatar is set again on every reconnect, and
    /// a client that redraws its whole buffer list each time would flicker.
    pub fn set_buffer_avatar(&self, state: &AppState, buffer_id: &str, avatar_url: &str) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.avatar_url.as_deref() != Some(avatar_url) => {
                    b.avatar_url = Some(avatar_url.to_string());
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    pub fn get_matrix_room_avatar(&self, account_id: &str, room_id: &str) -> Option<String> {
        self.matrix_room_avatars.lock().unwrap().get(&(account_id.to_string(), room_id.to_string())).cloned()
    }

    pub fn set_matrix_power_levels(&self, account_id: &str, room_id: &str, content: Value) {
        self.matrix_power_levels.lock().unwrap().insert((account_id.to_string(), room_id.to_string()), content);
    }

    pub fn set_matrix_ignored(&self, account_id: &str, users: HashSet<String>) {
        self.matrix_ignored.lock().unwrap().insert(account_id.to_string(), users);
    }

    pub fn matrix_ignored(&self, account_id: &str) -> HashSet<String> {
        self.matrix_ignored.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// Whether this account has asked never to hear from somebody.
    pub fn matrix_is_ignored(&self, account_id: &str, user_id: &str) -> bool {
        self.matrix_ignored.lock().unwrap().get(account_id).is_some_and(|list| list.contains(user_id))
    }

    pub fn note_matrix_verification_peer(&self, account_id: &str, user_id: &str) {
        self.matrix_verification_peers
            .lock()
            .unwrap()
            .entry(account_id.to_string())
            .or_default()
            .insert(user_id.to_string());
    }

    pub fn matrix_verification_peers(&self, account_id: &str) -> HashSet<String> {
        self.matrix_verification_peers.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// Records a widget, or takes it down when its content was emptied.
    pub fn set_matrix_widget(&self, account_id: &str, room_id: &str, widget_id: &str, widget: Option<serde_json::Value>) {
        let mut held = self.matrix_widgets.lock().unwrap();
        let room = held.entry((account_id.to_string(), room_id.to_string())).or_default();
        match widget {
            Some(widget) => {
                room.insert(widget_id.to_string(), widget);
            }
            None => {
                room.remove(widget_id);
            }
        }
    }

    /// What a room is carrying, in a stable order - a list that reshuffles
    /// itself every time a room's state is re-read is a list nobody can point
    /// at.
    /// Replaces this account's whole `m.direct` list.
    ///
    /// Whole rather than merged, because that is how the event itself
    /// arrives: a room removed from the list in another client is removed by
    /// its absence, and merging would make un-DMing a room impossible here.
    pub fn set_matrix_directs(&self, account_id: &str, pairs: Vec<(String, String)>) {
        let mut held = self.matrix_directs.lock().unwrap();
        held.retain(|(account, _), _| account != account_id);
        for (room_id, user_id) in pairs {
            held.insert((account_id.to_string(), room_id), user_id);
        }
    }

    /// Who a room is a direct message with, if the account says it is one.
    pub fn matrix_direct_peer(&self, account_id: &str, room_id: &str) -> Option<String> {
        self.matrix_directs.lock().unwrap().get(&(account_id.to_string(), room_id.to_string())).cloned()
    }

    pub fn matrix_widgets(&self, account_id: &str, room_id: &str) -> Vec<serde_json::Value> {
        self.matrix_widgets
            .lock()
            .unwrap()
            .get(&(account_id.to_string(), room_id.to_string()))
            .map(|room| room.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_matrix_pinned(&self, account_id: &str, room_id: &str, events: Vec<String>) {
        self.matrix_pinned.lock().unwrap().insert((account_id.to_string(), room_id.to_string()), events);
    }

    pub fn get_matrix_pinned(&self, account_id: &str, room_id: &str) -> Vec<String> {
        self.matrix_pinned
            .lock()
            .unwrap()
            .get(&(account_id.to_string(), room_id.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn get_matrix_power_levels(&self, account_id: &str, room_id: &str) -> Option<Value> {
        self.matrix_power_levels.lock().unwrap().get(&(account_id.to_string(), room_id.to_string())).cloned()
    }

    /// Upserts a joined member's display name into a room's roster - see
    /// matrix_room_members's own doc comment. Called for `membership ==
    /// "join"`; anything else (leave/ban/invite) goes through
    /// remove_matrix_member instead, since only actual joins belong in a
    /// userlist.
    /// Where to carry on reading a room's history backwards from.
    ///
    /// Set once from the first sync that mentions the room and then moved by
    /// each page fetched, so it always means "older than everything already
    /// held". Set-if-absent on the sync side matters: a later sync's token
    /// points at newer history, and taking it would skip everything between.
    pub fn set_matrix_back_token(&self, account_id: &str, room_id: &str, token: &str, only_if_absent: bool) {
        let mut all = self.matrix_back_tokens.lock().unwrap();
        let key = (account_id.to_string(), room_id.to_string());
        if only_if_absent && all.contains_key(&key) {
            return;
        }
        all.insert(key, token.to_string());
    }

    pub fn matrix_back_token(&self, account_id: &str, room_id: &str) -> Option<String> {
        self.matrix_back_tokens.lock().unwrap().get(&(account_id.to_string(), room_id.to_string())).cloned()
    }

    pub fn set_matrix_member(&self, account_id: &str, room_id: &str, user_id: &str, display_name: &str) {
        self.matrix_room_members
            .lock()
            .unwrap()
            .entry((account_id.to_string(), room_id.to_string()))
            .or_default()
            .insert(user_id.to_string(), display_name.to_string());
    }

    pub fn remove_matrix_member(&self, account_id: &str, room_id: &str, user_id: &str) {
        if let Some(members) = self.matrix_room_members.lock().unwrap().get_mut(&(account_id.to_string(), room_id.to_string())) {
            members.remove(user_id);
        }
    }

    pub fn set_matrix_push_rules(&self, account_id: &str, rules: serde_json::Value) {
        self.matrix_push_rules.lock().unwrap().insert(account_id.to_string(), rules);
    }

    pub fn matrix_push_rules(&self, account_id: &str) -> Option<serde_json::Value> {
        self.matrix_push_rules.lock().unwrap().get(account_id).cloned()
    }

    /// Notes a room this account should follow an upgrade into.
    ///
    /// Recorded rather than joined on the spot: the join registers the new
    /// room, which processes its state, which is where this was noticed - so
    /// doing it here would be a function calling itself. The sync loop drains
    /// these once it has finished with the response it is holding.
    pub fn note_matrix_upgrade(&self, account_id: &str, successor: &str) {
        let mut pending = self.matrix_upgrades.lock().unwrap();
        let entry = (account_id.to_string(), successor.to_string());
        if !pending.contains(&entry) {
            pending.push(entry);
        }
    }

    /// The upgrades waiting to be followed, taken off the list.
    pub fn take_matrix_upgrades(&self, account_id: &str) -> Vec<String> {
        let mut pending = self.matrix_upgrades.lock().unwrap();
        let (mine, theirs): (Vec<_>, Vec<_>) = pending.drain(..).partition(|(account, _)| account == account_id);
        *pending = theirs;
        mine.into_iter().map(|(_, room)| room).collect()
    }

    /// Records where somebody has read up to, and says whether that was news.
    ///
    /// A room's own sync repeats receipts that have not moved, so a caller
    /// that emitted on every one would redraw the whole room's markers
    /// whenever anything at all happened in it.
    /// Adds somebody to a running netsplit. Returns true when this is the
    /// first of its split in this channel, which is the caller's cue to
    /// schedule the line that reports it.
    pub fn add_irc_split(&self, account_id: &str, channel: &str, reason: &str, nick: &str) -> bool {
        let mut all = self.irc_splits.lock().unwrap();
        let entry = all.entry((account_id.to_string(), channel.to_string(), reason.to_string())).or_default();
        entry.push(nick.to_string());
        entry.len() == 1
    }

    /// Everybody who went in one split, taken off the pile.
    pub fn take_irc_split(&self, account_id: &str, channel: &str, reason: &str) -> Vec<String> {
        self.irc_splits
            .lock()
            .unwrap()
            .remove(&(account_id.to_string(), channel.to_string(), reason.to_string()))
            .unwrap_or_default()
    }

    /// Starts collecting a WHOIS answer for `nick`, discarding any half-built
    /// one - a second lookup of the same person is a fresh question.
    pub fn begin_irc_whois(&self, account_id: &str, nick: &str) {
        self.irc_whois
            .lock()
            .unwrap()
            .insert((account_id.to_string(), nick.to_lowercase()), json!({ "nick": nick }));
    }

    /// Adds one numeric's worth of answer. Ignored when nothing asked: a
    /// WHOIS somebody else triggered (a script, another client on the same
    /// bouncer) would otherwise open a window nobody asked for.
    pub fn add_irc_whois_field(&self, account_id: &str, nick: &str, field: &str, value: Value) {
        let mut all = self.irc_whois.lock().unwrap();
        if let Some(entry) = all.get_mut(&(account_id.to_string(), nick.to_lowercase())) {
            entry[field] = value;
        }
    }

    /// The finished answer, removed from the pile.
    pub fn take_irc_whois(&self, account_id: &str, nick: &str) -> Option<Value> {
        self.irc_whois.lock().unwrap().remove(&(account_id.to_string(), nick.to_lowercase()))
    }

    /// Records that somebody is away, or is back. Returns whether this
    /// changed anything, so a caller only redraws rosters that moved.
    pub fn set_irc_away(&self, account_id: &str, nick: &str, away: bool) -> bool {
        self.set_irc_away_because(account_id, nick, away.then_some(None))
    }

    /// As `set_irc_away`, with what they said when they went: `None` is back,
    /// `Some(None)` is away without a word, `Some(Some(words))` away with some.
    /// A change of words alone counts as a change, since it is drawn.
    pub fn set_irc_away_because(&self, account_id: &str, nick: &str, away: Option<Option<String>>) -> bool {
        let mut all = self.irc_away.lock().unwrap();
        let held = all.entry(account_id.to_string()).or_default();
        let key = nick.to_lowercase();
        match away {
            Some(reason) => {
                let reason = reason.map(|r| r.trim().to_string()).filter(|r| !r.is_empty());
                // A reason is only known from an AWAY; learning somebody is away
                // some other way (a WHOIS) must not forget what they said.
                if reason.is_none() && held.contains_key(&key) {
                    return false;
                }
                held.insert(key, reason.clone()) != Some(reason)
            }
            None => held.remove(&key).is_some(),
        }
    }

    pub fn is_irc_away(&self, account_id: &str, nick: &str) -> bool {
        self.irc_away.lock().unwrap().get(account_id).is_some_and(|held| held.contains_key(&nick.to_lowercase()))
    }

    /// What somebody who is away said when they went.
    pub fn irc_away_reason(&self, account_id: &str, nick: &str) -> Option<String> {
        self.irc_away.lock().unwrap().get(account_id).and_then(|held| held.get(&nick.to_lowercase()).cloned().flatten())
    }

    pub fn sneedchat_room_catalogue(&self, account_id: &str) -> Option<Vec<crate::accounts::SneedChatRoom>> {
        self.sneedchat_rooms.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_sneedchat_room_catalogue(&self, account_id: &str, rooms: Vec<crate::accounts::SneedChatRoom>) {
        self.sneedchat_rooms.lock().unwrap().insert(account_id.to_string(), rooms);
    }

    /// Marks a buffer as being filled with history, so nothing in it is
    /// announced until it stops. Paired - a caller that sets this must clear
    /// it, including on the error paths, or the buffer goes quiet for good.
    pub fn set_replaying(&self, buffer_id: &str, replaying: bool) {
        let mut all = self.replaying.lock().unwrap();
        if replaying {
            all.insert(buffer_id.to_string());
        } else {
            all.remove(buffer_id);
        }
    }

    /// Records what the account itself says about a conversation's
    /// notifications. Unlike a level kept here, this comes from the service,
    /// so it holds wherever that account is signed in - and it is the service's
    /// to change, from any client, at any time.
    ///
    /// `shown` is the level set on this conversation, which is what a menu
    /// ticks; `applies` is what actually decides whether a message announces,
    /// which differs while the conversation is left on its default and the
    /// account's own default has an opinion (a Discord server set to mentions
    /// only). They are told together because a client that learned only the
    /// first would draw a conversation that never makes a sound, which reads
    /// as a bug - and one that learned only the second could not say why.
    pub fn set_notify_level(&self, state: &AppState, buffer_id: &str, shown: crate::notify::NotifyLevel, applies: crate::notify::NotifyLevel) {
        self.notify_held.lock().unwrap().insert(buffer_id.to_string(), (shown, applies));
        // Kept as the service said it; shown, and applied, as it means here
        // (see `NotifyLevel::Direct`).
        let levels = &state.notify_levels;
        self.show_notify_level(state, buffer_id, levels.overlaid(buffer_id, shown), levels.overlaid(buffer_id, applies));
    }

    /// Shows a conversation's level again from what is already known, for
    /// when what it means here changed and the service had nothing new to say.
    pub fn reshow_notify_level(&self, state: &AppState, buffer_id: &str) {
        let held = self.notify_held.lock().unwrap().get(buffer_id).copied();
        if let Some((shown, applies)) = held {
            let levels = &state.notify_levels;
            self.show_notify_level(state, buffer_id, levels.overlaid(buffer_id, shown), levels.overlaid(buffer_id, applies));
        }
    }

    /// Whether what is aimed at everybody is left out of this conversation's mentions.
    pub fn direct_only(&self, state: &AppState, buffer_id: &str) -> bool {
        self.notify_level(state, buffer_id) == crate::notify::NotifyLevel::Direct
    }

    /// Lets go of a level the account's service held on a conversation (a mute set on Signal's phone that was lifted
    /// there), so the one chosen in this daemon applies again.
    pub fn release_notify_level(&self, state: &AppState, buffer_id: &str) {
        if self.notify_held.lock().unwrap().remove(buffer_id).is_none() {
            return;
        }
        let local = state.notify_levels.get(buffer_id);
        self.show_notify_level(state, buffer_id, local, local);
    }

    /// Sets the level of a conversation whose service has nowhere to keep one,
    /// and remembers it across restarts. Says whether anything changed.
    pub fn set_local_notify(&self, state: &AppState, buffer_id: &str, level: crate::notify::NotifyLevel) -> bool {
        let changed = state.notify_levels.set(buffer_id, level);
        self.show_notify_level(state, buffer_id, level, level);
        changed
    }

    /// Puts a level on the buffer and tells every client, if it moved.
    fn show_notify_level(&self, state: &AppState, buffer_id: &str, shown: crate::notify::NotifyLevel, applies: crate::notify::NotifyLevel) {
        let applied = (applies != shown).then_some(applies);
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.notify != shown || b.notify_applied != applied => {
                    b.notify = shown;
                    b.notify_applied = applied;
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// The level that decides whether a message here announces itself: the
    /// account's answer where it keeps one, and this daemon's own otherwise.
    pub fn notify_level(&self, state: &AppState, buffer_id: &str) -> crate::notify::NotifyLevel {
        match self.notify_held.lock().unwrap().get(buffer_id) {
            Some((_, applies)) => state.notify_levels.overlaid(buffer_id, *applies),
            None => state.notify_levels.get(buffer_id),
        }
    }

    fn is_replaying(&self, buffer_id: &str) -> bool {
        self.replaying.lock().unwrap().contains(buffer_id)
    }

    pub fn set_matrix_read_receipt(&self, account_id: &str, room_id: &str, user_id: &str, event_id: &str) -> bool {
        let mut all = self.matrix_read_receipts.lock().unwrap();
        let room = all.entry((account_id.to_string(), room_id.to_string())).or_default();
        match room.get(user_id) {
            Some(existing) if existing == event_id => false,
            _ => {
                room.insert(user_id.to_string(), event_id.to_string());
                true
            }
        }
    }

    pub fn get_matrix_read_receipts(&self, account_id: &str, room_id: &str) -> HashMap<String, String> {
        self.matrix_read_receipts
            .lock()
            .unwrap()
            .get(&(account_id.to_string(), room_id.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn get_matrix_room_members(&self, account_id: &str, room_id: &str) -> HashMap<String, String> {
        self.matrix_room_members
            .lock()
            .unwrap()
            .get(&(account_id.to_string(), room_id.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_matrix_presence(&self, account_id: &str, user_id: &str, online: bool) {
        self.matrix_presence.lock().unwrap().insert((account_id.to_string(), user_id.to_string()), online);
    }

    pub fn is_matrix_user_online(&self, account_id: &str, user_id: &str) -> bool {
        self.matrix_presence.lock().unwrap().get(&(account_id.to_string(), user_id.to_string())).copied().unwrap_or(false)
    }

    /// Every room (by room id) this account currently has `user_id` as a
    /// joined member of - used when a presence.events update arrives for
    /// that user (a global event, not tied to one room) to know which
    /// rooms' userlists need re-emitting. A linear scan over this account's
    /// rooms is fine at the scale a single account's joined-room count
    /// realistically reaches.
    pub fn matrix_rooms_containing_member(&self, account_id: &str, user_id: &str) -> Vec<String> {
        self.matrix_room_members
            .lock()
            .unwrap()
            .iter()
            .filter(|((acct, _), members)| acct == account_id && members.contains_key(user_id))
            .map(|((_, room_id), _)| room_id.clone())
            .collect()
    }

    /// Drops every room's sender for this account - called when the whole
    /// account-level connection is being rebuilt from scratch (see
    /// backend::sneedchat::run_with_retry), so a stale sender from a
    /// pre-restart room task can't be mistaken for a live one.
    /// What this daemon knows about one watched Kick channel.
    ///
    /// Held rather than re-fetched because all three parts are answers to
    /// questions asked constantly and changing rarely: which room to post to,
    /// what the emote picker should show, and whether this account may use the
    /// subscriber half of it.
    pub fn set_kick_channel(&self, buffer_id: &str, channel: KickChannel) {
        self.kick_channels.lock().unwrap().insert(buffer_id.to_string(), channel);
    }

    /// Fills in a channel's emote table once it has been fetched.
    ///
    /// Separate from `set_kick_channel` because the two are known at different
    /// times on purpose: the room id is needed before the first message can
    /// land, while the emotes are only needed when somebody opens the picker.
    /// Matched on the buffer rather than replacing it wholesale, so a channel
    /// closed while its emotes were in flight stays closed.
    pub fn set_kick_emotes(&self, buffer_id: &str, emotes: Vec<crate::backend::kick::api::Emote>, subscribed: bool) {
        if let Some(channel) = self.kick_channels.lock().unwrap().get_mut(buffer_id) {
            channel.emotes = emotes;
            channel.subscribed = subscribed;
        }
    }

    pub fn set_kick_stream(&self, buffer_id: &str, stream: serde_json::Value) {
        self.kick_streams.lock().unwrap().insert(buffer_id.to_string(), stream);
    }

    /// Whether this channel is due a direct fetch, marking it fetched if so.
    ///
    /// One call rather than a read and a write, because two callers deciding
    /// at the same moment must not both decide yes.
    pub fn kick_stream_due(&self, buffer_id: &str, every: std::time::Duration) -> bool {
        let now = std::time::Instant::now();
        let mut seen = self.kick_stream_fetched.lock().unwrap();
        match seen.get(buffer_id) {
            Some(last) if now.duration_since(*last) < every => false,
            _ => {
                seen.insert(buffer_id.to_string(), now);
                true
            }
        }
    }

    /// Keyed by kind as well as conversation: a channel can have a poll and
    /// a prediction running at once, and they are two cards.
    pub fn set_live_card(&self, buffer_id: &str, kind: &str, poll: serde_json::Value) {
        self.live_cards.lock().unwrap().insert(format!("{buffer_id}|{kind}"), poll);
    }

    /// Remembers a poll's question and answers, which arrive once, in the
    /// event that started it - every vote afterwards names only an answer id.
    pub fn set_matrix_poll(&self, buffer_id: &str, poll_id: &str, question: &str, answers: &[(String, String)]) {
        let key = (buffer_id.to_string(), poll_id.to_string());
        let mut polls = self.matrix_polls.lock().unwrap();
        // A poll seen twice - a backfill after a live one, say - keeps
        // whether it had already been ended.
        let ended = polls.get(&key).map(|(_, _, ended)| *ended).unwrap_or(false);
        polls.insert(key, (question.to_string(), answers.to_vec(), ended));
    }

    pub fn matrix_poll(&self, buffer_id: &str, poll_id: &str) -> Option<MatrixPoll> {
        self.matrix_polls.lock().unwrap().get(&(buffer_id.to_string(), poll_id.to_string())).cloned()
    }

    pub fn matrix_poll_ended(&self, buffer_id: &str, poll_id: &str) -> bool {
        self.matrix_polls
            .lock()
            .unwrap()
            .get(&(buffer_id.to_string(), poll_id.to_string()))
            .map(|(_, _, ended)| *ended)
            .unwrap_or(false)
    }

    /// The counting is over. Recorded even for a poll this client never saw
    /// start, so a late-arriving start cannot reopen it.
    pub fn end_matrix_poll(&self, buffer_id: &str, poll_id: &str) {
        let key = (buffer_id.to_string(), poll_id.to_string());
        let mut polls = self.matrix_polls.lock().unwrap();
        match polls.get_mut(&key) {
            Some(entry) => entry.2 = true,
            None => {
                polls.insert(key, (String::new(), Vec::new(), true));
            }
        }
    }

    /// Records one person's answer, replacing whatever they answered before.
    pub fn set_matrix_poll_vote(&self, buffer_id: &str, poll_id: &str, voter: &str, answer: &str) {
        self.matrix_poll_votes
            .lock()
            .unwrap()
            .entry((buffer_id.to_string(), poll_id.to_string()))
            .or_default()
            .insert(voter.to_string(), answer.to_string());
    }

    pub fn matrix_poll_votes(&self, buffer_id: &str, poll_id: &str) -> HashMap<String, String> {
        self.matrix_poll_votes
            .lock()
            .unwrap()
            .get(&(buffer_id.to_string(), poll_id.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn live_card(&self, buffer_id: &str, kind: &str) -> Option<serde_json::Value> {
        self.live_cards.lock().unwrap().get(&format!("{buffer_id}|{kind}")).cloned()
    }

    /// Every card running in a conversation, for a window that has just
    /// opened it.
    pub fn live_cards_for(&self, buffer_id: &str) -> Vec<serde_json::Value> {
        let prefix = format!("{buffer_id}|");
        self.live_cards
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(_, card)| card.clone())
            .collect()
    }

    pub fn forget_live_card(&self, buffer_id: &str, kind: &str) {
        self.live_cards.lock().unwrap().remove(&format!("{buffer_id}|{kind}"));
    }

    /// Clears every active poll/prediction card for a buffer (used when an
    /// on-demand channel goes idle so stale cards do not linger).
    pub fn clear_live_cards(&self, state: &AppState, buffer_id: &str) {
        let prefix = format!("{buffer_id}|");
        let kinds: Vec<String> = {
            let mut cards = self.live_cards.lock().unwrap();
            let found: Vec<String> = cards.keys().filter(|k| k.starts_with(&prefix)).cloned().collect();
            let mut kinds = Vec::new();
            for key in found {
                if let Some(kind) = key.strip_prefix(&prefix) {
                    kinds.push(kind.to_string());
                }
                cards.remove(&key);
            }
            kinds
        };
        for kind in kinds {
            state.events.emit("pollCard", json!({ "bufferId": buffer_id, "kind": kind, "poll": serde_json::Value::Null }));
        }
    }

    /// Marks the stream metadata as freshly fetched right now, avoiding a
    /// redundant direct refresh right after `prepare()` already called `/channels/<slug>`.
    pub fn mark_kick_stream_fetched(&self, buffer_id: &str) {
        self.kick_stream_fetched.lock().unwrap().insert(buffer_id.to_string(), std::time::Instant::now());
    }

    // -----------------------------------------------------------------------
    // On-demand channel connections (Kick and Twitch)
    // -----------------------------------------------------------------------

    fn apply_channel_state(
        &self,
        state: &AppState,
        buffer_id: &str,
        channel_state: model::ChannelState,
        error: Option<String>,
        prior_chat_end: Option<model::PriorChatEnd>,
    ) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(b) = buffers.get_mut(buffer_id) else { return };
            let changed = b.channel_state != Some(channel_state)
                || b.channel_state_error != error
                || b.prior_chat_end != prior_chat_end;
            if !changed {
                return;
            }
            b.channel_state = Some(channel_state);
            b.channel_state_error = error.clone();
            b.prior_chat_end = prior_chat_end.clone();
            b.clone()
        };
        let mut payload = json!({
            "bufferId": buffer_id,
            "state": channel_state,
        });
        if let Some(ref e) = error {
            payload["error"] = json!(e);
        }
        if let Some(ref end) = prior_chat_end {
            payload["priorChatEnd"] = serde_json::to_value(end).unwrap();
        }
        state.events.emit("channelStateChange", payload);
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    pub fn channel_state_of(&self, buffer_id: &str) -> Option<model::ChannelState> {
        self.demand.lock().unwrap().state_of(buffer_id)
    }

    pub fn set_buffer_channel_flags(&self, state: &AppState, buffer_id: &str, autojoin: Option<bool>, notify_live: Option<bool>) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(b) = buffers.get_mut(buffer_id) else { return };
            let mut changed = false;
            if let Some(v) = autojoin {
                if b.autojoin != v {
                    b.autojoin = v;
                    changed = true;
                }
            }
            if let Some(v) = notify_live {
                if b.notify_live != v {
                    b.notify_live = v;
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            b.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    /// Captures the latest stored message before an idle channel connects, so
    /// frontends can show where earlier chat ended without saving markers into
    /// scrollback.
    fn capture_prior_chat_end(state: &AppState, buffer_id: &str) -> Option<model::PriorChatEnd> {
        state
            .store
            .get_backlog(buffer_id, 0, 1)
            .ok()
            .and_then(|mut rows| rows.pop())
            .map(|m| model::PriorChatEnd { message_id: m.id, ts: m.ts })
    }

    pub fn demand_register(&self, state: &AppState, account_id: &str, channel: &str) -> bool {
        let buffer_id = model::buffer_id(account_id, channel);
        let effective = state.accounts.is_effective_autojoin(account_id, channel);
        let now = crate::channel_demand::monotonic_ms();
        let action = self.demand.lock().unwrap().register(&buffer_id, effective, now);
        action.is_some()
    }

    pub fn demand_should_be_connected(&self, account_id: &str) -> Vec<String> {
        let now = crate::channel_demand::monotonic_ms();
        self.demand.lock().unwrap().should_be_connected(account_id, now)
    }

    pub fn demand_mark_connecting(&self, state: &AppState, buffer_id: &str) {
        let prior = Self::capture_prior_chat_end(state, buffer_id);
        let (st, held_prior) = self.demand.lock().unwrap().mark_connecting(buffer_id, prior);
        self.apply_channel_state(state, buffer_id, st, None, held_prior);
    }

    pub fn demand_mark_connected(&self, state: &AppState, buffer_id: &str) {
        let now = crate::channel_demand::monotonic_ms();
        let held_prior = self.demand.lock().unwrap().mark_connected(buffer_id, now);
        self.apply_channel_state(state, buffer_id, model::ChannelState::Connected, None, held_prior);
    }

    pub fn demand_mark_failed(&self, state: &AppState, buffer_id: &str, error: String) {
        let held_prior = self.demand.lock().unwrap().mark_failed(buffer_id, error.clone());
        self.apply_channel_state(state, buffer_id, model::ChannelState::Failed, Some(error), held_prior);
    }

    pub fn demand_mark_idle(&self, state: &AppState, buffer_id: &str) {
        self.demand.lock().unwrap().mark_idle(buffer_id);
        self.clear_presence(state, buffer_id);
        self.clear_live_cards(state, buffer_id);
        if buffer_id.starts_with("kick:") {
            crate::backend::kick::pins::announce(state, buffer_id, None);
            if let Some(account_id) = buffer_id.split('|').next() {
                self.set_kick_watching(account_id, buffer_id, None);
            }
        }
        self.apply_channel_state(state, buffer_id, model::ChannelState::Idle, None, None);
    }

    pub fn demand_set_viewer(&self, state: &AppState, client_id: u64, viewer_id: &str, buffer_ids: HashSet<String>) {
        let now = crate::channel_demand::monotonic_ms();
        let actions = self.demand.lock().unwrap().set_viewer(client_id, viewer_id, buffer_ids, now);
        for action in actions {
            self.dispatch_demand_action(state, action);
        }
    }

    pub fn demand_release_client(&self, state: &AppState, client_id: u64) {
        let now = crate::channel_demand::monotonic_ms();
        let actions = self.demand.lock().unwrap().release_client(client_id, now);
        for action in actions {
            self.dispatch_demand_action(state, action);
        }
    }

    pub fn demand_set_autojoin(&self, state: &AppState, buffer_id: &str, effective_autojoin: bool) {
        let now = crate::channel_demand::monotonic_ms();
        let action = self.demand.lock().unwrap().set_autojoin(buffer_id, effective_autojoin, now);
        if let Some(action) = action {
            self.dispatch_demand_action(state, action);
        }
    }

    pub fn demand_reconcile_service(&self, state: &AppState, service_prefix: &str) {
        let now = crate::channel_demand::monotonic_ms();
        let buffer_ids = self.demand.lock().unwrap().buffers_with_prefix(service_prefix);
        let mut actions = Vec::new();
        for buffer_id in buffer_ids {
            let Some((account_id, channel)) = buffer_id.split_once('|') else { continue };
            let effective = state.accounts.is_effective_autojoin(account_id, channel);
            if let Some(action) = self.demand.lock().unwrap().set_autojoin(&buffer_id, effective, now) {
                actions.push(action);
            }
        }
        for action in actions {
            self.dispatch_demand_action(state, action);
        }
    }

    pub fn demand_touch_for_send(&self, state: &AppState, buffer_id: &str) {
        let now = crate::channel_demand::monotonic_ms();
        let action = self.demand.lock().unwrap().touch_for_send(buffer_id, now);
        if let Some(action) = action {
            self.dispatch_demand_action(state, action);
        }
    }

    pub fn demand_reap_idle(&self, state: &AppState) {
        let now = crate::channel_demand::monotonic_ms();
        let due = self.demand.lock().unwrap().collect_due_idle(now);
        for buffer_id in due {
            self.dispatch_demand_action(state, crate::channel_demand::DemandAction::GoIdle(buffer_id));
        }
    }

    pub fn demand_forget_account(&self, account_id: &str) {
        self.demand.lock().unwrap().forget_account(account_id);
        self.live_notifier.lock().unwrap().forget_account(account_id);
    }

    pub fn dispatch_demand_action(&self, state: &AppState, action: crate::channel_demand::DemandAction) {
        match action {
            crate::channel_demand::DemandAction::Connect(buffer_id) => {
                let Some((account_id, channel)) = buffer_id.split_once('|') else { return };
                if account_id.starts_with("kick:") {
                    if let Some(sender) = self.kick_sender(account_id) {
                        let _ = sender.send(crate::backend::kick::Command::Connect(channel.to_string(), None));
                    }
                } else if account_id.starts_with("twitch:") {
                    if let Some(sender) = self.twitch_sender(account_id) {
                        let _ = sender.send(crate::backend::twitch::Command::Connect(channel.to_string(), None));
                    }
                }
            }
            crate::channel_demand::DemandAction::GoIdle(buffer_id) => {
                let Some((account_id, channel)) = buffer_id.split_once('|') else { return };
                if account_id.starts_with("kick:") {
                    if let Some(sender) = self.kick_sender(account_id) {
                        let _ = sender.send(crate::backend::kick::Command::GoIdle(channel.to_string()));
                    } else {
                        self.demand_mark_idle(state, &buffer_id);
                    }
                } else if account_id.starts_with("twitch:") {
                    if let Some(sender) = self.twitch_sender(account_id) {
                        let _ = sender.send(crate::backend::twitch::Command::GoIdle(channel.to_string()));
                    } else {
                        self.demand_mark_idle(state, &buffer_id);
                    }
                }
            }
        }
    }

    /// Feeds a live-status observation into [`LiveNotifier`] and emits the
    /// standard `"notification"` event when a channel with "Notify me when live"
    /// transitions from offline to live (once per stream ID, never on startup).
    #[allow(clippy::too_many_arguments)]
    pub fn observe_live_status(
        &self,
        state: &AppState,
        account_id: &str,
        buffer_id: &str,
        display_name: &str,
        live: bool,
        stream_id: Option<&str>,
        title: Option<&str>,
        category: Option<&str>,
        avatar_url: Option<&str>,
    ) {
        let Some(channel) = buffer_id.split_once('|').map(|(_, c)| c) else { return };
        let notify_enabled = state.accounts.is_channel_notify_live(account_id, channel);
        let should_notify = self.live_notifier.lock().unwrap().observe(buffer_id, live, stream_id, notify_enabled);
        if !should_notify {
            return;
        }
        let body = match (title.map(str::trim).filter(|s| !s.is_empty()), category.map(str::trim).filter(|s| !s.is_empty())) {
            (Some(t), Some(c)) => format!("{t} · {c}"),
            (Some(t), None) => t.to_string(),
            (None, Some(c)) => c.to_string(),
            (None, None) => "Started streaming".to_string(),
        };
        let avatar = avatar_url
            .map(str::to_string)
            .or_else(|| self.get_buffer(buffer_id).and_then(|b| b.avatar_url));
        state.events.emit(
            "notification",
            json!({
                "accountId": account_id,
                "bufferId": buffer_id,
                "title": format!("{display_name} is live"),
                "body": body,
                "avatarUrl": avatar,
                "kind": "live",
            }),
        );
    }

    pub fn seed_live_notifier_if_live(&self, buffer_id: &str) {
        if let Some(stream) = self.kick_stream(buffer_id) {
            if stream["live"].as_bool() == Some(true) {
                let sid = stream["livestreamId"].as_u64().map(|n| n.to_string());
                self.live_notifier.lock().unwrap().seed_already_live(buffer_id, sid.as_deref());
            }
        }
    }

    pub fn kick_stream(&self, buffer_id: &str) -> Option<serde_json::Value> {
        self.kick_streams.lock().unwrap().get(buffer_id).cloned()
    }

    /// The conversation an account has open for a Kick channel, by the channel's
    /// own number - which is how the points event names it.
    pub fn kick_buffer_of_channel(&self, account_id: &str, channel_id: u64) -> Option<String> {
        let prefix = format!("{account_id}|");
        self.kick_channels
            .lock()
            .unwrap()
            .iter()
            .find(|(buffer_id, channel)| buffer_id.starts_with(&prefix) && channel.channel_id == channel_id)
            .map(|(buffer_id, _)| buffer_id.clone())
    }

    pub fn kick_channel(&self, buffer_id: &str) -> Option<KickChannel> {
        self.kick_channels.lock().unwrap().get(buffer_id).cloned()
    }

    /// Records how a channel's chat is currently restricted, and says so on
    /// the buffer where a client can show it.
    pub fn set_kick_chat_mode(
        &self,
        state: &AppState,
        buffer_id: &str,
        followers_only: bool,
        subscribers_only: bool,
        slow_seconds: Option<u32>,
    ) {
        if let Some(channel) = self.kick_channels.lock().unwrap().get_mut(buffer_id) {
            channel.followers_only = followers_only;
            channel.subscribers_only = subscribers_only;
            channel.slow_seconds = slow_seconds;
        }
        // Worded rather than lettered. IRC writes its modes as "+mnt" because
        // that is what its server says; Kick has no such spelling, and
        // inventing one would be a code only this client knew.
        let mut said: Vec<String> = Vec::new();
        if subscribers_only {
            said.push("subscribers only".into());
        } else if followers_only {
            said.push("followers only".into());
        }
        if let Some(seconds) = slow_seconds {
            said.push(format!("slow mode {seconds}s"));
        }
        let modes = (!said.is_empty()).then(|| said.join(", "));

        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.channel_modes == modes {
                return;
            }
            buffer.channel_modes = modes;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    /// Says this Kick channel is being looked at, or is no longer.
    ///
    /// The set is what the watch connection subscribes to, so it is exactly
    /// what moho claims to be watching - see backend/kick/watch.rs. A channel
    /// with no live broadcast has no livestream id and cannot be watched,
    /// which is why the id rather than a flag is what gets stored.
    pub fn set_kick_watching(&self, account_id: &str, buffer_id: &str, livestream_id: Option<u64>) {
        let mut all = self.kick_watching.lock().unwrap();
        let mine = all.entry(account_id.to_string()).or_default();
        match livestream_id {
            Some(id) => mine.insert(buffer_id.to_string(), id),
            None => mine.remove(buffer_id),
        };
    }

    pub fn kick_watching(&self, account_id: &str) -> crate::backend::kick::watch::Watching {
        self.kick_watching.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    pub fn set_kick_history_cursor(&self, buffer_id: &str, cursor: Option<String>) {
        if let Some(channel) = self.kick_channels.lock().unwrap().get_mut(buffer_id) {
            channel.history_cursor = cursor;
        }
    }

    pub fn forget_kick_channel(&self, buffer_id: &str) {
        self.kick_channels.lock().unwrap().remove(buffer_id);
    }

    pub fn set_kick_sender(&self, account_id: &str, sender: tokio::sync::mpsc::UnboundedSender<crate::backend::kick::Command>) {
        self.kick_senders.lock().unwrap().insert(account_id.to_string(), sender);
    }

    pub fn set_twitch_sender(&self, account_id: &str, sender: tokio::sync::mpsc::UnboundedSender<crate::backend::twitch::Command>) {
        self.twitch_senders.lock().unwrap().insert(account_id.to_string(), sender);
    }

    pub fn set_twitch_rights(&self, buffer_id: &str, moderator: bool) {
        self.twitch_rights.lock().unwrap().insert(buffer_id.to_string(), moderator);
    }

    pub fn twitch_rights(&self, buffer_id: &str) -> Option<bool> {
        self.twitch_rights.lock().unwrap().get(buffer_id).copied()
    }

    pub fn twitch_sender(&self, account_id: &str) -> Option<tokio::sync::mpsc::UnboundedSender<crate::backend::twitch::Command>> {
        self.twitch_senders.lock().unwrap().get(account_id).cloned()
    }

    pub fn kick_sender(&self, account_id: &str) -> Option<tokio::sync::mpsc::UnboundedSender<crate::backend::kick::Command>> {
        self.kick_senders.lock().unwrap().get(account_id).cloned()
    }

    /// Records one of a channel's own modes, as the server announced it.
    ///
    /// Letter by letter, because that is how a MODE change arrives: a channel
    /// going moderated says `+m` and nothing about the modes it already had.
    pub fn set_irc_channel_mode(&self, state: &AppState, account_id: &str, channel: &str, letter: char, adding: bool) {
        // A mode that takes an argument - a key, a limit, a ban - is not part
        // of the channel's mode string in any useful sense here: `+k` without
        // the key says nothing a reader can act on, and bans have their own
        // list.
        if matches!(letter, 'b' | 'e' | 'I' | 'o' | 'v' | 'q' | 'a' | 'h') {
            return;
        }
        let buffer_id = crate::model::buffer_id(account_id, channel);
        let mut letters: Vec<char> = self
            .buffers
            .lock()
            .unwrap()
            .get(&buffer_id)
            .and_then(|b| b.channel_modes.clone())
            .unwrap_or_default()
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .collect();
        letters.retain(|c| *c != letter);
        if adding {
            letters.push(letter);
        }
        letters.sort_unstable();
        self.publish_channel_modes(state, &buffer_id, &letters);
    }

    /// Replaces the whole set, for the server's answer to a bare `MODE`.
    pub fn set_irc_channel_modes(&self, state: &AppState, account_id: &str, channel: &str, modes: &str) {
        let mut letters: Vec<char> = modes.chars().filter(|c| c.is_ascii_alphabetic()).collect();
        letters.sort_unstable();
        letters.dedup();
        self.publish_channel_modes(state, &crate::model::buffer_id(account_id, channel), &letters);
    }

    fn publish_channel_modes(&self, state: &AppState, buffer_id: &str, letters: &[char]) {
        let modes = if letters.is_empty() { String::new() } else { format!("+{}", letters.iter().collect::<String>()) };
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            let next = (!modes.is_empty()).then_some(modes);
            if buffer.channel_modes == next {
                return;
            }
            buffer.channel_modes = next;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    pub fn grant_irc_caps(&self, account_id: &str, caps: &str) {
        let mut all = self.irc_caps.lock().unwrap();
        let granted = all.entry(account_id.to_string()).or_default();
        for cap in caps.split_whitespace() {
            // A server may answer with `cap=value`; the name is what matters.
            granted.insert(cap.split('=').next().unwrap_or(cap).to_string());
        }
    }

    /// Takes back capabilities the server has withdrawn (`CAP DEL`).
    ///
    /// No acknowledgement is involved, which is what separates this from
    /// `grant_irc_caps`: a `CAP DEL` is the server stating a fact, not
    /// offering something to be asked for, so the capability is gone the
    /// moment the line arrives and nothing is sent back.
    pub fn revoke_irc_caps(&self, account_id: &str, caps: &str) {
        let mut all = self.irc_caps.lock().unwrap();
        let Some(granted) = all.get_mut(account_id) else { return };
        for cap in caps.split_whitespace() {
            granted.remove(cap.split('=').next().unwrap_or(cap));
        }
    }

    /// Records one published fact. An absent value clears the key, which is
    /// somebody taking their avatar down rather than never having had one.
    pub fn set_irc_metadata(&self, account_id: &str, nick: &str, key: &str, value: Option<String>) {
        // Anybody can publish any string as their avatar, and it is drawn as a
        // picture. Only a web address is kept: a `file://` URL or a bare path
        // would have the window load a file from this computer on somebody
        // else's say-so (#247).
        let value = if key == "avatar" { value.filter(|v| crate::model::is_web_url(v)) } else { value };
        let mut all = self.irc_metadata.lock().unwrap();
        let people = all.entry(account_id.to_string()).or_default();
        let nick = nick.to_ascii_lowercase();
        match value {
            Some(v) => {
                people.entry(nick).or_default().insert(key.to_string(), v);
            }
            None => {
                if let Some(theirs) = people.get_mut(&nick) {
                    theirs.remove(key);
                    if theirs.is_empty() {
                        people.remove(&nick);
                    }
                }
            }
        }
    }

    /// Everything this person has published, or nothing.
    pub fn irc_metadata(&self, account_id: &str, nick: &str) -> crate::backend::irc::metadata::Metadata {
        self.irc_metadata
            .lock()
            .unwrap()
            .get(account_id)
            .and_then(|people| people.get(&nick.to_ascii_lowercase()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn clear_irc_caps(&self, account_id: &str) {
        self.irc_caps.lock().unwrap().remove(account_id);
        // Published facts are per connection in the same way capabilities
        // are: the next session subscribes again and is told afresh, and
        // keeping the old answers would show an avatar somebody has since
        // taken down.
        self.irc_metadata.lock().unwrap().remove(account_id);
        self.irc_isupport.lock().unwrap().remove(account_id);
        // Rosters are per connection: a reconnect rejoins every channel and
        // the answers from the last session are about people who may not be
        // there any more.
        let prefix = format!("{account_id}|");
        self.irc_rostered.lock().unwrap().retain(|id| !id.starts_with(&prefix));
    }

    /// Whether this channel's roster still needs asking for, and marks it
    /// asked.
    ///
    /// Asked when a conversation is opened rather than when it is joined,
    /// which is what `no-implicit-names` is for: an account that autojoins
    /// twenty channels was fetching twenty member lists at connect, every one
    /// of them about a room nobody had looked at yet. True exactly once per
    /// channel per connection - the roster stays current after that from the
    /// joins and parts that arrive anyway.
    pub fn irc_roster_needed(&self, buffer_id: &str) -> bool {
        self.irc_rostered.lock().unwrap().insert(buffer_id.to_string())
    }

    /// The channels this account was in when its connection ended. Leaving one, or being kicked, takes its conversation
    /// away, so what is still open was not left. Not those only put back from the last run: nobody has been in them yet.
    pub fn irc_open_channels(&self, account_id: &str) -> Vec<(String, Option<String>)> {
        // One table after the other: restore_layout holds the first two at once.
        let mut open: Vec<(String, String)> = self
            .buffers
            .lock()
            .unwrap()
            .values()
            .filter(|b| b.account_id == account_id && b.kind == "channel")
            .map(|b| (b.id.clone(), b.name.clone()))
            .collect();
        {
            let restored = self.restored_buffers.lock().unwrap();
            open.retain(|(id, _)| !restored.contains_key(id));
        }
        open.sort();
        let keys = self.irc_keys.lock().unwrap();
        open.into_iter()
            .map(|(_, name)| {
                let key = keys.get(&(account_id.to_string(), name.to_lowercase())).cloned();
                (name, key)
            })
            .collect()
    }

    /// Keeps the keys a JOIN was sent with; the first key is the first channel's.
    pub fn remember_irc_keys(&self, account_id: &str, channels: &str, keys: &str) {
        let mut known = self.irc_keys.lock().unwrap();
        for (channel, key) in channels.split(',').zip(keys.split(',')) {
            known.insert((account_id.to_string(), channel.to_lowercase()), key.to_string());
        }
    }

    /// Records the tokens a server advertises in RPL_ISUPPORT.
    ///
    /// Kept separately from capabilities because they are a different
    /// mechanism answering a different question: a capability is negotiated
    /// and changes what the server sends, while an ISUPPORT token is simply
    /// announced and describes what the server will accept. WHOX is the one
    /// that matters here - it is a ratified IRCv3 extension with no CAP of
    /// its own, advertised this way and no other.
    pub fn note_irc_isupport(&self, account_id: &str, tokens: &str) {
        let mut all = self.irc_isupport.lock().unwrap();
        let known = all.entry(account_id.to_string()).or_default();
        for token in tokens.split_whitespace() {
            // `TOKEN=value` and a bare `TOKEN` both count; the name is the
            // part that answers "does this server do that", and the value is
            // kept for the few tokens whose answer is a list (CLIENTTAGDENY).
            // `-TOKEN` withdraws one announced earlier.
            let (name, value) = token.split_once('=').unwrap_or((token, ""));
            if let Some(gone) = name.strip_prefix('-') {
                known.remove(&gone.to_ascii_uppercase());
            } else {
                known.insert(name.to_ascii_uppercase(), value.to_string());
            }
        }
    }

    pub fn kick_pin(&self, buffer_id: &str) -> Option<crate::backend::kick::pins::Pin> {
        self.kick_pins.lock().unwrap().get(buffer_id).cloned()
    }

    pub fn set_kick_pin(&self, buffer_id: &str, pin: Option<crate::backend::kick::pins::Pin>) {
        match pin {
            Some(pin) => self.kick_pins.lock().unwrap().insert(buffer_id.to_string(), pin),
            None => self.kick_pins.lock().unwrap().remove(buffer_id),
        };
    }

    pub fn set_matrix_server_facts(&self, account_id: &str, facts: crate::backend::matrix::server::ServerFacts) {
        self.matrix_server_facts.lock().unwrap().insert(account_id.to_string(), facts);
    }

    pub fn matrix_server_facts(&self, account_id: &str) -> Option<crate::backend::matrix::server::ServerFacts> {
        self.matrix_server_facts.lock().unwrap().get(account_id).cloned()
    }

    pub fn irc_has_isupport(&self, account_id: &str, token: &str) -> bool {
        self.irc_isupport
            .lock()
            .unwrap()
            .get(account_id)
            .is_some_and(|tokens| tokens.contains_key(&token.to_ascii_uppercase()))
    }

    /// The value a server gave an ISUPPORT token, where it announced one.
    /// `Some("")` for a token announced bare.
    pub fn irc_isupport_value(&self, account_id: &str, token: &str) -> Option<String> {
        self.irc_isupport.lock().unwrap().get(account_id)?.get(&token.to_ascii_uppercase()).cloned()
    }

    pub fn discord_last_interaction(&self, account_id: &str) -> Option<String> {
        self.discord_last_interaction.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_discord_last_interaction(&self, account_id: &str, buffer_id: &str) {
        self.discord_last_interaction.lock().unwrap().insert(account_id.to_string(), buffer_id.to_string());
    }

    /// Who made this room, as its create event said.
    pub fn matrix_room_creators(&self, account_id: &str, room_id: &str) -> Vec<String> {
        self.matrix_room_creators
            .lock()
            .unwrap()
            .get(&format!("{account_id}|{room_id}"))
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_matrix_room_creators(&self, account_id: &str, room_id: &str, creators: Vec<String>) {
        if creators.is_empty() {
            return;
        }
        self.matrix_room_creators.lock().unwrap().insert(format!("{account_id}|{room_id}"), creators);
    }

    pub fn matrix_room_version(&self, account_id: &str, room_id: &str) -> Option<String> {
        self.matrix_room_versions.lock().unwrap().get(&format!("{account_id}|{room_id}")).cloned()
    }

    pub fn set_matrix_room_version(&self, account_id: &str, room_id: &str, version: &str) {
        self.matrix_room_versions
            .lock()
            .unwrap()
            .insert(format!("{account_id}|{room_id}"), version.to_string());
    }

    /// Everybody currently in this room's call, as the state last said.
    pub fn matrix_call_members(&self, account_id: &str, room_id: &str) -> Vec<serde_json::Value> {
        self.matrix_call_members
            .lock()
            .unwrap()
            .get(&format!("{account_id}|{room_id}"))
            .cloned()
            .unwrap_or_default()
    }

    /// Replaces one membership in a room, and answers with everybody in the
    /// call afterwards.
    ///
    /// Keyed by the state key rather than by the person, because that is what
    /// the event is keyed by: one per device, so somebody in a call from a
    /// phone and a desktop is two participants and leaving on one leaves the
    /// other there.
    pub fn set_matrix_call_membership(
        &self,
        account_id: &str,
        room_id: &str,
        state_key: &str,
        membership: Option<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let mut all = self.matrix_call_members.lock().unwrap();
        let room = all.entry(format!("{account_id}|{room_id}")).or_default();
        room.retain(|m| m["state_key"].as_str() != Some(state_key));
        if let Some(mut membership) = membership {
            membership["state_key"] = serde_json::json!(state_key);
            room.push(membership);
        }
        room.clone()
    }

    /// Records one sticker pack, replacing whatever was under that key.
    ///
    /// An empty pack removes the key rather than leaving an empty group in
    /// the picker: a pack somebody emptied should stop being offered.
    pub fn set_matrix_sticker_pack(&self, account_id: &str, key: &str, fallback_name: &str, content: &serde_json::Value) {
        let stickers = crate::backend::matrix::stickers::read_pack(content, fallback_name);
        let mut all = self.matrix_stickers.lock().unwrap();
        let packs = all.entry(account_id.to_string()).or_default();
        if stickers.is_empty() {
            packs.remove(key);
        } else {
            packs.insert(key.to_string(), stickers);
        }
    }

    /// This account's emoticons, by shortcode - what the send path needs to
    /// turn `:name:` into the image it stands for.
    pub fn set_matrix_emoticons(&self, account_id: &str, by_code: std::collections::BTreeMap<String, String>) {
        self.matrix_emoticons.lock().unwrap().insert(account_id.to_string(), by_code);
    }

    pub fn matrix_emoticons(&self, account_id: &str) -> std::collections::BTreeMap<String, String> {
        self.matrix_emoticons.lock().unwrap().get(account_id).cloned().unwrap_or_default()
    }

    /// Every sticker this account has, pack by pack.
    pub fn matrix_stickers(&self, account_id: &str) -> Vec<crate::backend::matrix::stickers::Sticker> {
        self.matrix_stickers
            .lock()
            .unwrap()
            .get(account_id)
            .map(|packs| packs.values().flatten().cloned().collect())
            .unwrap_or_default()
    }

    /// Whether this server answers MONITOR, learnt from it doing so.
    ///
    /// Not negotiated and not advertised in a way worth parsing: a server that
    /// has it replies to `MONITOR +`, and a server that has not answers 421.
    /// So this is set by the first answer that arrives, and its absence means
    /// the ISON poll stays on.
    pub fn irc_monitors(&self, account_id: &str) -> bool {
        self.irc_monitor.lock().unwrap().contains(account_id)
    }

    pub fn set_irc_monitors(&self, account_id: &str, yes: bool) {
        let mut all = self.irc_monitor.lock().unwrap();
        if yes {
            all.insert(account_id.to_string());
        } else {
            all.remove(account_id);
        }
    }

    /// Whether the server granted a capability by this name.
    pub fn irc_has_cap(&self, account_id: &str, cap: &str) -> bool {
        self.irc_caps.lock().unwrap().get(account_id).is_some_and(|caps| caps.contains(cap))
    }

    /// Whether this connection may be asked for history.
    ///
    /// Either spelling counts: the capability was `draft/chathistory` for
    /// years and is `chathistory` now, and a server offering one and not the
    /// other is the ordinary case rather than an edge one.
    pub fn irc_has_chathistory(&self, account_id: &str) -> bool {
        self.irc_caps
            .lock()
            .unwrap()
            .get(account_id)
            .is_some_and(|caps| caps.contains("draft/chathistory") || caps.contains("chathistory"))
    }

    pub fn begin_irc_channel_list(&self, account_id: &str) {
        self.irc_channel_lists.lock().unwrap().insert(account_id.to_string(), Vec::new());
    }

    pub fn push_irc_channel_list(&self, account_id: &str, name: &str, users: u32, topic: &str) {
        // Started implicitly if the server sent no 321, which many do not.
        let mut lists = self.irc_channel_lists.lock().unwrap();
        let list = lists.entry(account_id.to_string()).or_default();
        // A ceiling, so a network that never stops cannot grow this without end;
        // and a topic is cut to what a row can show.
        if list.len() < IRC_DIRECTORY_LIMIT {
            list.push(IrcChannelListing { name: name.to_string(), users, topic: topic.chars().take(300).collect() });
        }
    }

    /// Announces the finished directory, busiest first - by how many there are,
    /// not by what they are: the list itself is asked for in pieces with
    /// `irc_channels`.
    ///
    /// Sorted here rather than in the client because every client would want
    /// the same order, and because "which of these has anybody in it" is the
    /// only question somebody scrolling a list of forty thousand channels is
    /// actually asking.
    pub fn finish_irc_channel_list(&self, state: &AppState, account_id: &str) {
        let mut channels = self.irc_channel_lists.lock().unwrap().remove(account_id).unwrap_or_default();
        channels.sort_by(|a, b| b.users.cmp(&a.users).then_with(|| a.name.cmp(&b.name)));
        let count = channels.len();
        self.irc_channel_directory.lock().unwrap().insert(account_id.to_string(), channels);
        state.events.emit("ircChannelList", json!({ "accountId": account_id, "count": count }));
    }

    /// The server refused the list, or said to come back later: what it said,
    /// to whoever is waiting on it.
    pub fn fail_irc_channel_list(&self, state: &AppState, account_id: &str, reason: &str) {
        self.irc_channel_lists.lock().unwrap().remove(account_id);
        state.events.emit("ircChannelList", json!({ "accountId": account_id, "error": reason }));
    }

    /// A page of the last directory, those matching `query` in a name or topic,
    /// busiest first. Returns how many there are in all and how many match.
    pub fn irc_channels(&self, account_id: &str, query: &str, limit: usize) -> (usize, usize, Vec<IrcChannelListing>) {
        let all = self.irc_channel_directory.lock().unwrap();
        let Some(list) = all.get(account_id) else { return (0, 0, Vec::new()) };
        let q = query.trim().to_lowercase();
        let mut matching = 0;
        let mut page = Vec::new();
        for c in list {
            if !q.is_empty() && !c.name.to_lowercase().contains(&q) && !c.topic.to_lowercase().contains(&q) {
                continue;
            }
            matching += 1;
            if page.len() < limit {
                page.push(c.clone());
            }
        }
        (list.len(), matching, page)
    }

    pub fn clear_kick_sender(&self, account_id: &str) {
        self.kick_senders.lock().unwrap().remove(account_id);
    }

    /// Registers a signed-in Steam connection.
    pub fn set_telegram_handle(&self, account_id: &str, handle: crate::backend::telegram::Handle) {
        self.telegram_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_telegram_handle(&self, account_id: &str) {
        self.telegram_handles.lock().unwrap().remove(account_id);
    }

    pub fn telegram_handle(&self, account_id: &str) -> Option<crate::backend::telegram::Handle> {
        self.telegram_handles.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_mattermost_handle(&self, account_id: &str, handle: crate::backend::mattermost::Handle) {
        self.mattermost_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_mattermost_handle(&self, account_id: &str) {
        self.mattermost_handles.lock().unwrap().remove(account_id);
    }

    /// Every connected Mattermost account.
    pub fn all_mattermost_handles(&self) -> Vec<crate::backend::mattermost::Handle> {
        self.mattermost_handles.lock().unwrap().values().cloned().collect()
    }

    pub fn mattermost_handle(&self, account_id: &str) -> Option<crate::backend::mattermost::Handle> {
        self.mattermost_handles.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_fluxer_handle(&self, account_id: &str, handle: crate::backend::fluxer::Handle) {
        self.fluxer_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_fluxer_handle(&self, account_id: &str) {
        self.fluxer_handles.lock().unwrap().remove(account_id);
    }

    /// Every connected Fluxer account.
    pub fn all_fluxer_handles(&self) -> Vec<crate::backend::fluxer::Handle> {
        self.fluxer_handles.lock().unwrap().values().cloned().collect()
    }

    /// A connected Fluxer account's client.
    pub fn fluxer_handle(&self, account_id: &str) -> Option<crate::backend::fluxer::Handle> {
        self.fluxer_handles.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_rocketchat_handle(&self, account_id: &str, handle: crate::backend::rocketchat::Handle) {
        self.rocketchat_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_rocketchat_handle(&self, account_id: &str) {
        self.rocketchat_handles.lock().unwrap().remove(account_id);
    }

    #[allow(dead_code)]
    pub fn all_rocketchat_handles(&self) -> Vec<crate::backend::rocketchat::Handle> {
        self.rocketchat_handles.lock().unwrap().values().cloned().collect()
    }

    pub fn rocketchat_handle(&self, account_id: &str) -> Option<crate::backend::rocketchat::Handle> {
        self.rocketchat_handles.lock().unwrap().get(account_id).cloned()
    }

    /// Every connected Slack account.
    pub fn all_slack_handles(&self) -> Vec<crate::backend::slack::Handle> {
        self.slack_handles.lock().unwrap().values().cloned().collect()
    }

    pub fn set_slack_handle(&self, account_id: &str, handle: crate::backend::slack::Handle) {
        self.slack_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_slack_handle(&self, account_id: &str) {
        self.slack_handles.lock().unwrap().remove(account_id);
    }

    pub fn slack_handle(&self, account_id: &str) -> Option<crate::backend::slack::Handle> {
        self.slack_handles.lock().unwrap().get(account_id).cloned()
    }

    /// Every connected Google Chat account.
    pub fn all_googlechat_handles(&self) -> Vec<crate::backend::googlechat::Handle> {
        self.googlechat_handles.lock().unwrap().values().cloned().collect()
    }

    pub fn set_googlechat_handle(&self, account_id: &str, handle: crate::backend::googlechat::Handle) {
        self.googlechat_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_googlechat_handle(&self, account_id: &str) {
        self.googlechat_handles.lock().unwrap().remove(account_id);
    }

    pub fn googlechat_handle(&self, account_id: &str) -> Option<crate::backend::googlechat::Handle> {
        self.googlechat_handles.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_stoat_handle(&self, account_id: &str, handle: crate::backend::stoat::Handle) {
        self.stoat_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn set_xmpp_handle(&self, account_id: &str, handle: crate::backend::xmpp::Handle) {
        self.xmpp_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    /// Forgets the handle only if it is still the one of the connection that owns `session`: a connection being torn down
    /// must not take its successor's handle with it.
    pub fn clear_xmpp_handle_of(&self, account_id: &str, session: &std::sync::Arc<std::sync::Mutex<crate::backend::xmpp::session::Session>>) {
        let mut handles = self.xmpp_handles.lock().unwrap();
        if handles.get(account_id).is_some_and(|h| h.is_of(session)) {
            handles.remove(account_id);
        }
    }

    pub fn clear_xmpp_handle(&self, account_id: &str) {
        self.xmpp_handles.lock().unwrap().remove(account_id);
    }

    pub fn xmpp_handle(&self, account_id: &str) -> Option<crate::backend::xmpp::Handle> {
        self.xmpp_handles.lock().unwrap().get(account_id).cloned()
    }

    pub fn clear_stoat_handle(&self, account_id: &str) {
        self.stoat_handles.lock().unwrap().remove(account_id);
    }

    pub fn stoat_handle(&self, account_id: &str) -> Option<crate::backend::stoat::Handle> {
        self.stoat_handles.lock().unwrap().get(account_id).cloned()
    }

    pub fn set_signal_handle(&self, account_id: &str, handle: crate::backend::signal::Handle) {
        self.signal_handles.lock().unwrap().insert(account_id.to_string(), handle);
    }

    pub fn clear_signal_handle(&self, account_id: &str) {
        self.signal_handles.lock().unwrap().remove(account_id);
    }

    pub fn signal_handle(&self, account_id: &str) -> Option<crate::backend::signal::Handle> {
        self.signal_handles.lock().unwrap().get(account_id).cloned()
    }

    /// Every connected Stoat account.
    pub fn all_stoat_handles(&self) -> Vec<crate::backend::stoat::Handle> {
        self.stoat_handles.lock().unwrap().values().cloned().collect()
    }

    pub fn set_steam_link(&self, account_id: &str, link: crate::backend::steam::link::Link) {
        self.steam_links.lock().unwrap().insert(account_id.to_string(), link);
    }

    /// The account's connection, if it is signed in right now.
    pub fn steam_link(&self, account_id: &str) -> Option<crate::backend::steam::link::Link> {
        self.steam_links.lock().unwrap().get(account_id).filter(|l| l.is_open()).cloned()
    }

    /// Remembers the friend requests an account has, as the window shows them.
    pub fn set_steam_requests(&self, account_id: &str, requests: serde_json::Value) {
        self.steam_requests.lock().unwrap().insert(account_id.to_string(), requests);
    }

    /// The friend requests last remembered for the account.
    pub fn steam_requests(&self, account_id: &str) -> serde_json::Value {
        self.steam_requests
            .lock()
            .unwrap()
            .get(account_id)
            .cloned()
            .unwrap_or_else(|| serde_json::json!({ "incoming": [], "outgoing": [] }))
    }

    /// Takes the connection out, leaving none: ending a session means
    /// nothing else can reach it.
    pub fn take_steam_link(&self, account_id: &str) -> Option<crate::backend::steam::link::Link> {
        self.steam_links.lock().unwrap().remove(account_id)
    }

    /// Records which person a conversation is with, as the service names them,
    /// and says so when it changed. The conversation's own name can change
    /// under it - a person renames themselves - and this does not.
    pub fn set_buffer_remote_id(&self, state: &AppState, buffer_id: &str, remote_id: &str) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(buffer_id) {
                Some(b) if b.remote_id.as_deref() != Some(remote_id) => {
                    b.remote_id = Some(remote_id.to_string());
                    Some(b.clone())
                }
                _ => None,
            }
        };
        if let Some(b) = updated {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }
    }

    /// Sends QUIT to every currently-connected account - called on
    /// shutdown (SIGTERM/SIGINT/Ctrl-C, see main.rs) so a `kill`'d or
    /// restarted daemon doesn't just drop its TCP connections, which can
    /// leave a "ghost" session holding the nick hostage server-side until
    /// the network's own ping-timeout notices the dead peer (confirmed
    /// live against Libera: this is exactly what caused a real reconnect
    /// failure - "Nickname is already in use" - after an abrupt kill).
    /// `fallback` is used only for an account that set no message of its own:
    /// the account's is its own whatever ends the connection, and the daemon
    /// shutting down is not a reason to say something different to the
    /// channel than a disconnect would.
    pub fn quit_all(&self, fallback: &str) {
        // Nothing should try to come back up on the way out. IRC reconnects
        // by itself now, and its loop reads this on the way out of a
        // session - a QUIT sent here ends one, so without clearing the
        // intent first the daemon would spend its shutdown reconnecting.
        self.wants_connected.lock().unwrap().clear();
        let farewells: Vec<_> = self
            .irc_handles
            .lock()
            .unwrap()
            .values()
            .map(|h| (h.sender.clone(), h.quit_message.clone()))
            .collect();
        for (sender, message) in farewells {
            let _ = sender.send_quit(if message.is_empty() { fallback } else { &message });
        }
        // Steam is told it is being left rather than dropped. The links stay
        // held, so the goodbye has the rest of the shutdown to be written.
        for link in self.steam_links.lock().unwrap().values() {
            crate::backend::steam::say_goodbye(link);
        }
    }

    /// Stops a connection: gracefully QUITs if it already reached the
    /// connected state (has a Sender), otherwise aborts the in-flight
    /// connection task directly - the only way to interrupt something
    /// still stuck in DNS/TCP/TLS/registration, which has no Sender yet.
    /// Returns false if this account has neither (nothing to stop).
    pub fn disconnect(&self, state: &AppState, account_id: &str) -> bool {
        // Before the QUIT, not after: the session ends as a result of it,
        // and an IRC retry loop reading this flag on the way out must see
        // that the ending was asked for.
        self.set_wants_connected(account_id, false);
        if let Some((sender, quit_message)) = self.irc_farewell(account_id) {
            let _ = sender.send_quit(&quit_message);
            return true;
        }
        // A signed-in Steam session says goodbye first: the abort below stops
        // the task without letting it, and a session that is dropped instead
        // of left stays listed as online for a while.
        if let Some(link) = self.take_steam_link(account_id) {
            crate::backend::steam::sign_off(link);
        }
        let handle = self.task_handles.lock().unwrap().remove(account_id);
        match handle {
            Some(handle) => {
                handle.abort();
                // abort() drops the task at its next await point without
                // running any of its own cleanup, so the state transition
                // that would normally happen at the end of backend::irc::
                // spawn()'s task has to happen here instead.
                // No error: this is the disconnect somebody asked for. Said
                // as one, every Disconnect and every removal put up an error
                // toast reading "cancelled".
                self.set_conn_state(state, account_id, ConnState::Disconnected, None);
                true
            }
            None => false,
        }
    }

    /// The sender for this account and the message to sign off with.
    ///
    /// One lookup rather than two, so the pair cannot come from different
    /// moments - and so nobody has to remember that ending a connection means
    /// asking about the message as well.
    fn irc_farewell(&self, account_id: &str) -> Option<(irc::client::Sender, String)> {
        self.irc_handles
            .lock()
            .unwrap()
            .get(account_id)
            .map(|h| (h.sender.clone(), h.quit_message.clone()))
    }

    pub fn irc_sender(&self, account_id: &str) -> Option<irc::client::Sender> {
        self.irc_handles.lock().unwrap().get(account_id).map(|h| h.sender.clone())
    }

    /// Our own nick changed on this connection.
    pub fn set_irc_current_nick(&self, account_id: &str, nick: &str) {
        if let Some(handle) = self.irc_handles.lock().unwrap().get_mut(account_id) {
            handle.nick = nick.to_string();
        }
    }

    pub fn irc_current_nick(&self, account_id: &str) -> Option<String> {
        self.irc_handles.lock().unwrap().get(account_id).map(|h| h.nick.clone())
    }

    /// Records an inbound/outbound message: ensures the buffer exists,
    /// writes scrollback, computes highlight, emits "message" and (for
    /// highlights or DMs) "notification". Protocol-agnostic by design -
    /// every backend should funnel messages through this single path
    /// rather than duplicating highlight/store/emit logic (see project
    /// plan's "Architecture" section on why this lives in the daemon core,
    /// not per-backend).
    #[allow(clippy::too_many_arguments)]
    pub fn record_message(
        &self,
        state: &AppState,
        account_id: &str,
        buffer_name: &str,
        buffer_kind: &str,
        from: &str,
        body: &str,
        is_action: bool,
        kind: &str,
        reply_to: Option<ReplyPreview>,
        msg_id_override: Option<String>,
        force_highlight: bool,
        avatar_url: Option<String>,
        embeds: Vec<Embed>,
        attachments: Vec<Attachment>,
        sender_id: Option<String>,
    ) -> bool {
        self.record_message_at(
            state, account_id, buffer_name, buffer_kind, from, body, is_action, kind, reply_to,
            msg_id_override, force_highlight, avatar_url, embeds, attachments, sender_id, None, None, None,
        )
    }

    /// As `record_message`, for a protocol that knows when the message was
    /// actually sent.
    ///
    /// `sent_at` is unix seconds from the wire. Without one the clock at the
    /// moment of reading stands in, which is right for something just said
    /// and wrong for anything replayed - a burst arriving after a reconnect
    /// otherwise dates itself to the reconnect.
    #[allow(clippy::too_many_arguments)]
    pub fn record_message_at(
        &self,
        state: &AppState,
        account_id: &str,
        buffer_name: &str,
        buffer_kind: &str,
        from: &str,
        body: &str,
        is_action: bool,
        kind: &str,
        reply_to: Option<ReplyPreview>,
        msg_id_override: Option<String>,
        force_highlight: bool,
        avatar_url: Option<String>,
        embeds: Vec<Embed>,
        attachments: Vec<Attachment>,
        sender_id: Option<String>,
        sent_at: Option<i64>,
        html: Option<String>,
        style: Option<model::SenderStyle>,
    ) -> bool {
        // Somebody being ignored, on a service that will not do it for us.
        // Here rather than in each backend because this is the one place
        // every message passes, and here rather than in a window because a
        // window can hide a line and cannot stop it counting as unread,
        // notifying, or being written into the log.
        //
        // Never our own messages, whatever the list says: ignoring yourself
        // would be a way to lose what you just typed.
        if kind != "system" && !state.ignores.for_account(account_id).is_empty() {
            let own = self
                .irc_current_nick(account_id)
                .or_else(|| self.own_identity(account_id))
                .unwrap_or_default();
            let is_own = !own.is_empty() && from == own;
            if !is_own && crate::ignores::is_ignored(&state.ignores.for_account(account_id), from, sender_id.as_deref()) {
                return false;
            }
        }
        let buffer = self.ensure_buffer(state, account_id, buffer_name, buffer_kind);
        let own_nick = self
            .irc_current_nick(account_id)
            .or_else(|| self.own_identity(account_id))
            .unwrap_or_default();
        // `force_highlight` is Discord's own resolved-mentions answer (see
        // backend/discord/messages.rs's mentions_own_user) - authoritative when
        // present, since the nick-substring fallback below can never match
        // a Discord mention (the body still has `<@id>` tokens, not the
        // account's nick, by the time this runs). IRC has no such
        // structured signal, so it always relies on the substring check.
        // The room reporting itself is not somebody addressing you, however
        // much of your name is in it - see model::is_room_event.
        let spoken = !model::is_room_event(kind);
        let is_highlight = force_highlight
            || (spoken
                && !own_nick.is_empty()
                && from != own_nick
                && body.to_lowercase().contains(&own_nick.to_lowercase()))
            // Being addressed with everybody else still counts as being
            // addressed. Only where the service acts on the word: "@everyone"
            // on IRC is somebody typing a phrase, and highlighting it would be
            // this client inventing a mention the network does not have.
            //
            // And not where somebody set the conversation to direct mentions
            // only: there, a word aimed at everybody is not a mention at all,
            // so it does not light the row, count, or announce itself.
            || (spoken
                && from != own_nick
                && mentions_the_room(model::service_of(account_id), body)
                && !self.direct_only(state, &buffer.id))
            // And the words somebody asked to be told about, which is the
            // same question asked about a different list - your name is
            // simply the one word everybody has.
            || (spoken && from != own_nick && matches_keyword(body, &state.highlights.for_account(account_id)));
        let is_own = !own_nick.is_empty() && from == own_nick;
        // Everything above this line reads the real nick, and everything
        // below it reads what you asked to be called. The order is the whole
        // point: a local rename decides how a mention of you is written, and
        // never whether it was one.
        let alias = state.accounts.display_name_override(account_id).filter(|_| !is_own);
        let renamed = match &alias {
            Some(alias) => rename_own_mentions(body, &own_nick, alias),
            None => body.to_string(),
        };
        let body = renamed.as_str();
        let renamed_html = match (&alias, html.as_deref()) {
            (Some(alias), Some(html)) => Some(rename_own_mentions_html(html, &own_nick, alias)),
            _ => html,
        };
        let html = renamed_html;
        let is_dm = buffer_kind == "dm";
        let ts = sent_at.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64
        });
        // IRC has no native per-message id (a PRIVMSG carries none), so it
        // always falls back to nobilis's own generated one - but Discord's
        // MESSAGE_UPDATE/DELETE/REACTION_ADD/REMOVE dispatches reference
        // the *real* message id, and storing live messages under a fake
        // one would make those permanently unable to find their target
        // (confirmed live: only backfilled history, which does use real
        // ids, would ever match). Discord's own MESSAGE_CREATE handling
        // passes its real id through here for exactly that reason.
        let msg_id = msg_id_override.unwrap_or_else(model::next_message_id);

        match state.store.append_message(&buffer.id, &msg_id, from, body, ts, is_action, is_highlight, kind, reply_to.as_ref(), &[], is_own, avatar_url.as_deref(), &embeds, &attachments, sender_id.as_deref(), html.as_deref(), buffer_kind, style.as_ref().and_then(|s| s.color.as_deref()), style.as_ref().map(|s| s.badges.as_slice()).unwrap_or(&[])) {
            // Already had it, so there is nothing to announce. Sneedchat
            // replays a room's recent history whenever its connection comes
            // back, and every backend that carries real message ids can
            // repeat itself the same way after an outage. Without this, a
            // mention in that history is a fresh notification on every
            // reconnect - the same one, over and over, for a message that was
            // read hours ago.
            Ok(false) => return false,
            Ok(true) => {}
            // A message that could not be stored is still shown. Losing it
            // outright would be the worse failure, and a duplicate line is
            // recoverable by scrolling.
            Err(e) => tracing::warn!("failed to persist message: {e}"),
        }

        // Bump the buffer's own activity timestamp and re-broadcast it as a
        // bufferListChange - the frontend re-sorts its buffer list on that
        // event, so a channel/DM with a fresh message moves to the top of
        // its stack without needing a dedicated new event type.
        let updated_buffer = {
            let mut buffers = self.buffers.lock().unwrap();
            match buffers.get_mut(&buffer.id) {
                Some(b) => {
                    b.last_activity_ts = ts;
                    Some(b.clone())
                }
                None => None,
            }
        };
        if let Some(b) = updated_buffer {
            state.events.emit("bufferListChange", serde_json::to_value(&b).unwrap());
        }

        let message = Message {
            html: html.clone(),
            // Filled in by the backend that has them, immediately after this
            // returns - only Discord has any, and it is the one that knows.
            components: Vec::new(),
            moderated: None,
            delivery: None,
            id: msg_id,
            buffer_id: buffer.id.clone(),
            from: from.to_string(),
            body: body.to_string(),
            ts,
            is_action,
            is_highlight,
            kind: kind.to_string(),
            reply_to,
            edited: false,
            edited_ts: None,
            reactions: Vec::new(),
            is_own,
            avatar_url: avatar_url.clone(),
            embeds,
            attachments,
            sender_id,
            sender_color: style.as_ref().and_then(|s| s.color.clone()),
            badges: style.map(|s| s.badges).unwrap_or_default(),
        };
        state.events.emit("message", serde_json::to_value(&message).unwrap());

        // A YouTube link with nothing describing it - every service but
        // Discord, which describes its own. After the line is out, never
        // holding it up.
        if message.embeds.is_empty() && kind != "system" {
            crate::unfurl::youtube_later(state, account_id, &message.buffer_id, &message.id, &message.body);
            // And a link to a GIF, where nothing has said what it is.
            crate::gifs::gif_later(state, account_id, &message.buffer_id, &message.id, &message.body);
            // And one to a file the Sneedchat uploader hosts, in a message from IRC or XMPP.
            crate::backend::sneedchat::media::hosted_links_later(state, account_id, &message.buffer_id, &message.id, &message.body);
        }

        // Notify on every inbound DM regardless of content, or on a
        // highlighted channel message - two distinct rules (see
        // daemon/nobilis/uiops_conv.c's should_notify/is_highlight split).
        // Not what an account on Stoat's Focus asked for: it hears only of mentions, and a direct message that mentions
        // nobody is not one.
        let focused = is_dm && !is_highlight && self.account_status(account_id) == "focus";
        if spoken && from != own_nick && !self.is_replaying(&buffer.id)
            && self.notify_level(state, &buffer.id).announces(is_dm, is_highlight)
            && !focused
            && self.quiet_allows(account_id, buffer.remote_id.as_deref(), is_highlight)
        {
            state.events.emit(
                "notification",
                json!({
                    "accountId": account_id,
                    "bufferId": buffer.id,
                    "title": from,
                    "body": body,
                    "avatarUrl": avatar_url,
                }),
            );
        }
        true
    }

    /// A live edit (Discord's MESSAGE_UPDATE) - a no-op broadcast-wise if
    /// the message was never recorded locally (nothing visible to update).
    /// Returns whether a row was actually found and updated - backend/
    /// sneedchat/mod.rs uses this to fall back to inserting a new message
    /// when an "edit" (a message_edit_date bump) arrives for a uuid it
    /// never actually stored, e.g. seeing a message for the first time
    /// that already carries prior edit history.
    pub fn update_message(&self, state: &AppState, buffer_id: &str, msg_id: &str, body: &str, embeds: &[Embed], attachments: &[Attachment]) -> bool {
        // An edit from a service that describes no links itself says nothing
        // about cards, and is not a reason to lose them: the ones the daemon
        // put on the message stay while their link is still in the text.
        let describes_nothing = embeds.is_empty();
        let embeds: Vec<Embed> = if describes_nothing {
            state
                .store
                .get_message(buffer_id, msg_id)
                .ok()
                .flatten()
                .map(|m| m.embeds)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.url.as_deref().is_some_and(|u| body.contains(u) || crate::unfurl::youtube_id(u).is_some_and(|id| crate::unfurl::youtube_id(body).as_deref() == Some(id.as_str()))))
                .collect()
        } else {
            embeds.to_vec()
        };
        let embeds = &embeds[..];
        match state.store.update_message_body(buffer_id, msg_id, body, embeds, attachments) {
            Ok(true) => {
                state.events.emit("messageUpdated", json!({ "bufferId": buffer_id, "id": msg_id, "body": body, "edited": true, "editedTs": chrono::Utc::now().timestamp(), "embeds": embeds, "attachments": attachments }));
                // A link the edit added is described like any other; one
                // already described is not asked about again.
                if describes_nothing {
                    if let Some(buffer) = self.get_buffer(buffer_id) {
                        crate::unfurl::youtube_later(state, &buffer.account_id, buffer_id, msg_id, body);
                        crate::gifs::gif_later(state, &buffer.account_id, buffer_id, msg_id, body);
                    }
                }
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!("failed to update message: {e}");
                false
            }
        }
    }

    /// A message's cards, arriving after the message did - a link unfurled.
    /// Not an edit, in storage or in the event.
    pub fn set_message_embeds(&self, state: &AppState, buffer_id: &str, msg_id: &str, embeds: &[Embed]) -> bool {
        match state.store.set_message_embeds(buffer_id, msg_id, embeds) {
            Ok(true) => {
                state.events.emit("messageUpdated", json!({ "bufferId": buffer_id, "id": msg_id, "edited": false, "embeds": embeds }));
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!("failed to put a card on a message: {e}");
                false
            }
        }
    }

    /// Like update_message, but for a backend-internal body rewrite that
    /// isn't a real user edit (see backend/sneedchat's attachment-link
    /// resolution) - doesn't set the `edited` flag either in storage or in
    /// the emitted event, so the frontend's "(edited)" label doesn't show
    /// up for something the user never touched.
    /// Moves one of the account's own messages on to a delivery state ("sent", "delivered", "read") and tells the
    /// window, if that is further than it was.
    pub fn set_message_delivery(&self, state: &AppState, buffer_id: &str, msg_id: &str, delivery: &str) {
        match state.store.set_delivery(buffer_id, msg_id, delivery) {
            Ok(true) => state.events.emit("messageDelivery", serde_json::json!({ "bufferId": buffer_id, "messageId": msg_id, "delivery": delivery })),
            Ok(false) => {}
            Err(e) => tracing::debug!("keeping how far {msg_id} got: {e:#}"),
        }
    }

    pub fn update_message_body_only(&self, state: &AppState, buffer_id: &str, msg_id: &str, body: &str) -> bool {
        match state.store.update_message_body_silent(buffer_id, msg_id, body) {
            Ok(true) => {
                state.events.emit("messageUpdated", json!({ "bufferId": buffer_id, "id": msg_id, "body": body, "edited": false, "embeds": [] }));
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!("failed to update message body: {e}");
                false
            }
        }
    }

    /// Says who wrote the message a forward brought here, once that has been
    /// looked up - the row above it says "Forwarded" until then.
    pub fn rename_reply_preview(&self, state: &AppState, buffer_id: &str, msg_id: &str, from: &str) {
        match state.store.rename_reply_from(buffer_id, msg_id, from) {
            Ok(true) => state.events.emit(
                "messageReplyRenamed",
                json!({ "bufferId": buffer_id, "id": msg_id, "from": from }),
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!("failed to name a forwarded message: {e}"),
        }
    }

    /// Says who and what a reply answered, once it has been looked up (a reply to something not read here yet).
    pub fn fill_reply_preview(&self, state: &AppState, buffer_id: &str, msg_id: &str, from: &str, body: &str) {
        match state.store.set_reply_text(buffer_id, msg_id, from, body) {
            Ok(true) => state.events.emit("messageReplyRenamed", json!({ "bufferId": buffer_id, "id": msg_id, "from": from, "body": body })),
            Ok(false) => {}
            Err(e) => tracing::warn!("failed to fill in a reply: {e}"),
        }
    }

    /// Discord's MESSAGE_DELETE - removes the row and tells clients to
    /// drop it from view, same as Discord's own clients (no tombstone).
    /// A message the service took down, kept and marked as taken down. Quiet
    /// about one that is not stored: a removal of something older than this
    /// client's scrollback is not news here.
    pub fn moderate_message(&self, state: &AppState, buffer_id: &str, msg_id: &str, why: &model::Moderated) {
        match state.store.mark_moderated(buffer_id, msg_id, why) {
            Ok(true) => state.events.emit("messageModerated", json!({ "bufferId": buffer_id, "id": msg_id, "moderated": why })),
            Ok(false) => {}
            Err(e) => tracing::warn!("failed to mark a message as removed: {e}"),
        }
    }

    /// Everything a person said in a conversation, kept and marked as removed:
    /// what a timeout or a ban does to their messages.
    pub fn moderate_sender(&self, state: &AppState, buffer_id: &str, sender_id: &str, why: &model::Moderated) {
        match state.store.mark_moderated_by_sender(buffer_id, sender_id, why) {
            Ok(ids) => {
                for id in ids {
                    state.events.emit("messageModerated", json!({ "bufferId": buffer_id, "id": id, "moderated": why }));
                }
            }
            Err(e) => tracing::warn!("failed to mark a person's messages as removed: {e}"),
        }
    }

    /// Says how a channel's chat is restricted, in the words the header shows,
    /// where the service has its own modes (Twitch's room state).
    pub fn set_channel_modes(&self, state: &AppState, buffer_id: &str, modes: Option<String>) {
        let updated = {
            let mut buffers = self.buffers.lock().unwrap();
            let Some(buffer) = buffers.get_mut(buffer_id) else { return };
            if buffer.channel_modes == modes {
                return;
            }
            buffer.channel_modes = modes;
            buffer.clone()
        };
        state.events.emit("bufferListChange", serde_json::to_value(&updated).unwrap());
    }

    pub fn delete_message(&self, state: &AppState, buffer_id: &str, msg_id: &str) {
        match state.store.delete_message(buffer_id, msg_id) {
            Ok(true) => state.events.emit("messageDeleted", json!({ "bufferId": buffer_id, "id": msg_id })),
            Ok(false) => {}
            Err(e) => tracing::warn!("failed to delete message: {e}"),
        }
    }

    /// One emoji's reactions, gone - Discord's REACTION_REMOVE_EMOJI, which
    /// is a moderator clearing a single reaction rather than all of them.
    pub fn remove_reaction_entirely(&self, state: &AppState, buffer_id: &str, msg_id: &str, emoji: &str) {
        let Ok(Some(message)) = state.store.get_message(buffer_id, msg_id) else { return };
        let kept: Vec<_> = message.reactions.into_iter().filter(|r| r.emoji != emoji).collect();
        match state.store.set_reactions(buffer_id, msg_id, &kept) {
            Ok(true) => state.events.emit("reactionsChanged", json!({ "bufferId": buffer_id, "id": msg_id, "reactions": kept })),
            Ok(false) => {}
            Err(e) => tracing::warn!("failed to remove a reaction: {e}"),
        }
    }

    /// Every reaction on a message, gone - Discord's REACTION_REMOVE_ALL,
    /// which is what a moderator clearing a reaction storm sends. Without it
    /// the reactions stayed on screen forever, since the per-user removals
    /// that would have cleared them are not sent.
    pub fn clear_reactions(&self, state: &AppState, buffer_id: &str, msg_id: &str) {
        match state.store.set_reactions(buffer_id, msg_id, &[]) {
            Ok(true) => state.events.emit("reactionsChanged", json!({ "bufferId": buffer_id, "id": msg_id, "reactions": [] })),
            Ok(false) => {}
            Err(e) => tracing::warn!("failed to clear reactions: {e}"),
        }
    }

    /// One Matrix reaction, counted by its own event id so that seeing it
    /// again does nothing.
    ///
    /// Separate from `update_reaction` below rather than folded into it,
    /// because the two services identify a reaction differently and only
    /// Matrix can be counted this way: a Matrix reaction *is* an event with an
    /// id, while Discord sends per-user add/remove notifications carrying no
    /// id of their own and re-syncs the true counts from message snapshots.
    pub fn matrix_reaction(&self, state: &AppState, event_id: &str, buffer_id: &str, msg_id: &str, emoji: &str, is_me: bool) {
        match state.store.matrix_reaction_add(event_id, buffer_id, msg_id, emoji, is_me) {
            Ok(Some(reactions)) => state.events.emit("reactionsChanged", json!({ "bufferId": buffer_id, "id": msg_id, "reactions": reactions })),
            // Already counted - a replayed timeline, which is not news.
            Ok(None) => {}
            Err(e) => tracing::warn!("failed to record matrix reaction: {e}"),
        }
    }

    /// A redacted Matrix reaction. `true` if it really was one, so the caller
    /// can fall back to treating the redaction as a message deletion.
    pub fn matrix_reaction_redacted(&self, state: &AppState, event_id: &str) -> bool {
        match state.store.matrix_reaction_remove(event_id) {
            Ok(Some((buffer_id, msg_id, reactions))) => {
                state.events.emit("reactionsChanged", json!({ "bufferId": buffer_id, "id": msg_id, "reactions": reactions }));
                true
            }
            Ok(None) => false,
            Err(e) => {
                tracing::warn!("failed to remove matrix reaction: {e}");
                false
            }
        }
    }

    /// One reaction add/remove (Discord's REACTION_ADD/REMOVE are
    /// per-user-per-emoji events, not full snapshots) - broadcasts the
    /// message's updated full reaction list once applied.
    pub fn update_reaction(&self, state: &AppState, buffer_id: &str, msg_id: &str, emoji: &str, is_me: bool, add: bool) {
        match state.store.update_reaction(buffer_id, msg_id, emoji, is_me, add) {
            Ok(Some(reactions)) => state.events.emit("reactionsChanged", json!({ "bufferId": buffer_id, "id": msg_id, "reactions": reactions })),
            Ok(None) => {}
            Err(e) => tracing::warn!("failed to update reaction: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_renamed_conversation_keeps_the_id_its_service_knows_it_by() {
        let state = crate::backend::kick::testkit::simulated_daemon("rename-keeps-remote");
        let buffer = state.runtime.ensure_buffer(&state, "xmpp:me@example.org", "Alice", "dm");
        state.runtime.set_buffer_remote_id(&state, &buffer.id, "alice@example.org");
        state.runtime.rename_buffer(&state, "xmpp:me@example.org", "Alice", "Alice Smith", "dm");
        let renamed = state.runtime.get_buffer(&crate::model::buffer_id("xmpp:me@example.org", "Alice Smith")).expect("renamed");
        assert_eq!(renamed.remote_id.as_deref(), Some("alice@example.org"));
        assert!(state.runtime.get_buffer(&buffer.id).is_none());
    }

    #[test]
    fn a_cache_stops_at_its_ceiling() {
        let mut map: HashMap<u32, u32> = HashMap::new();
        for i in 0..20 {
            cap_cache(&mut map, 10);
            map.insert(i, i);
        }
        // Never past the ceiling, and never emptied outright - a cache that
        // threw everything away each time it filled would miss on everything
        // that had just been learned.
        assert!(map.len() <= 10, "len was {}", map.len());
        assert!(map.len() >= 7, "len was {}", map.len());
        // And the newest insert is always there to be found.
        assert_eq!(map.get(&19), Some(&19));
    }
    use super::*;

    /// Closing the client used to say goodbye to you, once per channel.
    ///
    /// A quit line is written *about* whoever left, so it contains their name -
    /// and the check for "does this mention me" is a substring search for your
    /// nick. Shutting down sends a QUIT, the server reports it back in every
    /// channel you were in, and every one of those arrived as a notification
    /// and an entry in the mentions inbox.
    #[test]
    fn a_room_event_that_names_you_is_not_a_mention() {
        let dir = std::env::temp_dir().join(format!("nobilis-mention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let state = AppState {
            store: std::sync::Arc::new(crate::store::Store::open(&dir.join("scrollback.db")).expect("store")),
            accounts: std::sync::Arc::new(crate::accounts::AccountStore::open(dir.join("accounts.toml")).expect("accounts")),
            events: crate::events::EventBus::new(),
            runtime: std::sync::Arc::new(Runtime::new()),
            tor: std::sync::Arc::new(crate::net::tor::TorManager::new(&dir)),
            shutdown: std::sync::Arc::new(tokio::sync::Notify::new()),
            voice: std::sync::Arc::new(crate::backend::discord::voice::VoiceState::new()),
            voice_prefs: std::sync::Arc::new(crate::audio::VoicePrefsStore::open(dir.join("voice.toml"))),
            dcc_prefs: std::sync::Arc::new(crate::backend::irc::dcc::DccPrefsStore::open(dir.join("dcc.toml"))),
            irc_sts: std::sync::Arc::new(crate::backend::irc::sts::StsStore::open(dir.join("irc-sts.toml"))),
            highlights: std::sync::Arc::new(crate::highlights::HighlightStore::open(dir.join("highlights.toml"))),
            ignores: std::sync::Arc::new(crate::ignores::IgnoreStore::open(dir.join("ignores.toml"))),
            notify_levels: std::sync::Arc::new(crate::notify::NotifyStore::open(dir.join("notify.toml"))),
        };
        let account = "irc:tester";
        state.runtime.set_own_identity(account, "Salastil");

        let say = |from: &str, body: &str, kind: &str| {
            state.runtime.record_message(
                &state, account, "#room", "channel", from, body, false, kind,
                None, None, false, None, Vec::new(), Vec::new(), None,
            );
        };
        // Exactly as backend/irc/incoming.rs writes them: the room speaking
        // about somebody, under a placeholder sender.
        say("*", "Salastil has quit (Client closed the connection)", "part");
        say("*", "Salastil entered the room", "join");
        // And somebody actually talking to you.
        say("stranger", "Salastil: are you about?", "chat");

        let rows = state
            .store
            .get_backlog(&crate::model::buffer_id(account, "#room"), 0, 10)
            .expect("backlog");
        let flagged: Vec<(&str, bool)> = rows.iter().map(|m| (m.body.as_str(), m.is_highlight)).collect();
        assert_eq!(
            flagged,
            vec![
                ("Salastil has quit (Client closed the connection)", false),
                ("Salastil entered the room", false),
                ("Salastil: are you about?", true),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Direct mentions only: what is aimed at everybody is not a mention of
    /// you, and what is aimed at you still is.
    ///
    /// On Sneedchat, which keeps no level of its own (so the daemon's is the
    /// whole of it), and on Discord, where the account keeps "mentions only"
    /// and that the room-wide ones are left out is this daemon's.
    #[tokio::test]
    async fn direct_mentions_only_leaves_out_what_is_aimed_at_everybody() {
        use crate::notify::NotifyLevel;
        let state = crate::backend::kick::testkit::simulated_daemon("direct-mentions");
        let flagged = |account: &str, room: &str| -> Vec<(String, bool)> {
            state
                .store
                .get_backlog(&crate::model::buffer_id(account, room), 0, 20)
                .expect("backlog")
                .iter()
                .map(|m| (m.body.clone(), m.is_highlight))
                .collect()
        };
        let say = |account: &str, room: &str, body: &str, forced: bool| {
            state.runtime.record_message(
                &state, account, room, "channel", "stranger", body, false, "chat",
                None, None, forced, None, Vec::new(), Vec::new(), None,
            );
        };

        // Kept by the daemon.
        let sneed = "sneedchat:tester";
        state.runtime.set_own_identity(sneed, "Salastil");
        say(sneed, "#room", "@everyone look at this", false);
        let buffer = state.runtime.get_buffer(&crate::model::buffer_id(sneed, "#room")).expect("the room");
        crate::notify::set_level(&state, &buffer, NotifyLevel::Direct).await.expect("kept here");
        assert_eq!(state.runtime.notify_level(&state, &buffer.id), NotifyLevel::Direct);
        say(sneed, "#room", "@everyone and again", false);
        say(sneed, "#room", "@everyone but Salastil in particular", false);
        assert_eq!(
            flagged(sneed, "#room"),
            vec![
                ("@everyone look at this".to_string(), true),
                ("@everyone and again".to_string(), false),
                ("@everyone but Salastil in particular".to_string(), true),
            ]
        );

        // Kept by the account: Discord says "mentions only", and here that reads as direct once it was asked for.
        let discord = "discord:1";
        say(discord, "Guild/#general", "@here raid in five", false);
        let id = crate::model::buffer_id(discord, "Guild/#general");
        state.runtime.set_notify_level(&state, &id, NotifyLevel::Mentions, NotifyLevel::Mentions);
        assert_eq!(state.runtime.notify_level(&state, &id), NotifyLevel::Mentions);
        state.notify_levels.set_direct(&id, true);
        state.runtime.reshow_notify_level(&state, &id);
        assert_eq!(state.runtime.get_buffer(&id).expect("the channel").notify, NotifyLevel::Direct);
        say(discord, "Guild/#general", "@here raid in two", false);
        // Discord's own word that this account was named, which is not a word in the body.
        say(discord, "Guild/#general", "@everyone and <@1> especially", true);
        assert_eq!(
            flagged(discord, "Guild/#general"),
            vec![
                ("@here raid in five".to_string(), true),
                ("@here raid in two".to_string(), false),
                ("@everyone and <@1> especially".to_string(), true),
            ]
        );
        // Set to everything from a phone: the account's word, not quietly something else here.
        state.runtime.set_notify_level(&state, &id, NotifyLevel::All, NotifyLevel::All);
        assert_eq!(state.runtime.notify_level(&state, &id), NotifyLevel::All);
    }

    /// Two accounts can be in the same room, and each has its own buffer for
    /// it. An unscoped answer let one account's space registration delete the
    /// other's conversation - which is a room disappearing from the list for
    /// no reason anybody could see.
    #[test]
    fn a_room_belongs_to_one_account_at_a_time() {
        let runtime = Runtime::new();
        runtime.matrix_rooms.lock().unwrap().insert("matrix:@a:x.example|Shared".into(), "!shared:x.example".into());
        runtime.matrix_rooms.lock().unwrap().insert("matrix:@b:y.example|Shared".into(), "!shared:x.example".into());

        assert_eq!(
            runtime.matrix_buffer_for_room("matrix:@a:x.example", "!shared:x.example").as_deref(),
            Some("matrix:@a:x.example|Shared")
        );
        assert_eq!(
            runtime.matrix_buffer_for_room("matrix:@b:y.example", "!shared:x.example").as_deref(),
            Some("matrix:@b:y.example|Shared")
        );
        assert_eq!(runtime.matrix_buffer_for_room("matrix:@c:z.example", "!shared:x.example"), None);
    }

    /// Which rooms count as joined, for the directory's "already in this"
    /// label. Scoped per account, because two Matrix accounts in the same
    /// client are in different sets of rooms and a shared answer would offer
    /// to join a room one of them is already in.
    #[test]
    fn joined_rooms_are_the_ones_this_account_has_a_buffer_for() {
        let runtime = Runtime::new();
        runtime.matrix_rooms.lock().unwrap().insert("matrix:@me:a.example|Room One".into(), "!one:a.example".into());
        runtime.matrix_rooms.lock().unwrap().insert("matrix:@me:a.example|Room Two".into(), "!two:a.example".into());
        runtime.matrix_rooms.lock().unwrap().insert("matrix:@other:b.example|Theirs".into(), "!three:b.example".into());

        let mine = runtime.matrix_joined_rooms("matrix:@me:a.example");
        assert_eq!(mine.len(), 2);
        assert!(mine.contains("!one:a.example"));
        assert!(mine.contains("!two:a.example"));
        // Somebody else's room, on this same client, is not ours.
        assert!(!mine.contains("!three:b.example"));
        assert!(runtime.matrix_joined_rooms("matrix:@nobody:c.example").is_empty());
    }

    /// The flag that keeps IRC's retry loop from undoing a deliberate
    /// disconnect. A session ending looks the same from inside the loop
    /// whether the link died or somebody switched the account off, and only
    /// this tells them apart.
    #[test]
    fn connection_intent_survives_until_it_is_cleared() {
        let rt = Runtime::new();
        assert!(!rt.wants_connected("irc:nick@example.org"), "nothing is wanted before a spawn");

        rt.set_wants_connected("irc:nick@example.org", true);
        assert!(rt.wants_connected("irc:nick@example.org"));
        // One account being switched off must not stand the others down.
        rt.set_wants_connected("irc:other@example.org", true);
        rt.set_wants_connected("irc:nick@example.org", false);
        assert!(!rt.wants_connected("irc:nick@example.org"));
        assert!(rt.wants_connected("irc:other@example.org"));
    }

    /// Shutdown stands every account down at once, or the daemon would
    /// spend its exit reconnecting the sessions quit_all just ended.
    #[test]
    fn quitting_everything_stands_every_account_down() {
        let rt = Runtime::new();
        rt.set_wants_connected("irc:a@example.org", true);
        rt.set_wants_connected("irc:b@example.org", true);
        rt.quit_all("bye");
        assert!(!rt.wants_connected("irc:a@example.org"));
        assert!(!rt.wants_connected("irc:b@example.org"));
    }

    /// A newer spawn owns the account; an older attempt still unwinding must
    /// stand down rather than reconnect alongside it.
    #[test]
    fn only_the_newest_attempt_owns_the_account() {
        let rt = Runtime::new();
        let first = rt.next_generation("irc:nick@example.org");
        assert!(rt.is_current_generation("irc:nick@example.org", first));
        let second = rt.next_generation("irc:nick@example.org");
        assert!(!rt.is_current_generation("irc:nick@example.org", first));
        assert!(rt.is_current_generation("irc:nick@example.org", second));
    }

    /// Discord repeats CALL_UPDATE for every change to a live call - somebody
    /// muting, somebody starting video - and each one carries the same ringing
    /// list. Announcing all of them would restart a frontend's ringtone on
    /// each, so only the change is news.
    #[test]
    fn a_call_is_announced_once_however_often_discord_repeats_itself() {
        let runtime = Runtime::new();
        assert!(runtime.set_ringing("acct|alex", "acct", "chan", true));
        assert!(!runtime.set_ringing("acct|alex", "acct", "chan", true));
        assert!(!runtime.set_ringing("acct|alex", "acct", "chan", true));
    }

    /// Stopping is news exactly once too - a caller hanging up produces both a
    /// CALL_UPDATE with an empty ringing list and a CALL_DELETE.
    #[test]
    fn a_call_stops_ringing_once() {
        let runtime = Runtime::new();
        runtime.set_ringing("acct|alex", "acct", "chan", true);
        assert!(runtime.set_ringing("acct|alex", "acct", "chan", false));
        assert!(!runtime.set_ringing("acct|alex", "acct", "chan", false));
    }

    /// Nothing ringing is not the same as never having asked, and a frontend
    /// opening mid-call reads this rather than the event it missed.
    #[test]
    fn what_is_ringing_can_be_asked_for_after_the_fact() {
        let runtime = Runtime::new();
        assert!(runtime.ringing_calls().is_empty());
        runtime.set_ringing("acct|alex", "acct", "chan", true);
        runtime.set_ringing("acct|sam", "acct", "chan2", true);
        let mut ringing: Vec<String> = runtime.ringing_calls().into_iter().map(|(b, _, _)| b).collect();
        ringing.sort();
        assert_eq!(ringing, vec!["acct|alex", "acct|sam"]);

        runtime.set_ringing("acct|alex", "acct", "chan", false);
        assert_eq!(runtime.ringing_calls().len(), 1);
    }

    /// Two people calling at once are two calls, not one that overwrote the
    /// other - the panel stacks them and each needs its own answer.
    #[test]
    fn two_callers_are_two_calls() {
        let runtime = Runtime::new();
        assert!(runtime.set_ringing("acct|alex", "acct", "chan", true));
        assert!(runtime.set_ringing("other|sam", "other", "chan2", true));
        assert_eq!(runtime.ringing_calls().len(), 2);
    }
}

#[cfg(test)]
mod directory_tests {
    use super::*;

    fn directory() -> Runtime {
        let rt = Runtime::new();
        rt.irc_channel_directory.lock().unwrap().insert(
            "a".into(),
            vec![
                IrcChannelListing { name: "#busy".into(), users: 900, topic: "all about birds".into() },
                IrcChannelListing { name: "#quiet".into(), users: 3, topic: "".into() },
                IrcChannelListing { name: "#birdwatch".into(), users: 2, topic: "".into() },
            ],
        );
        rt
    }

    #[test]
    fn a_page_is_the_matches_in_order_with_the_counts() {
        let rt = directory();
        let (total, matching, page) = rt.irc_channels("a", "bird", 10);
        assert_eq!((total, matching), (3, 2));
        assert_eq!(page.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["#busy", "#birdwatch"]);
    }

    #[test]
    fn a_page_is_cut_to_the_limit_but_still_counts_everything() {
        let (total, matching, page) = directory().irc_channels("a", "", 1);
        assert_eq!((total, matching, page.len()), (3, 3, 1));
    }

    #[test]
    fn an_account_with_no_directory_has_nothing() {
        assert_eq!(directory().irc_channels("b", "", 10).0, 0);
    }
}

#[cfg(test)]
mod reactor_tests {
    use super::*;

    #[test]
    fn who_reacted_is_what_was_seen_and_loses_the_redacted() {
        let rt = Runtime::new();
        rt.record_matrix_reaction_event("b", "m1", "👍", "$e1", false, "@ann:x");
        rt.record_matrix_reaction_event("b", "m1", "👍", "$e2", false, "@bob:x");
        rt.record_matrix_reaction_event("b", "m1", "🎉", "$e3", false, "@cat:x");
        rt.record_matrix_reaction_event("b", "m2", "👍", "$e4", true, "@me:x");
        assert_eq!(rt.matrix_reactors("b", "m1", "👍"), vec!["@ann:x", "@bob:x"]);
        assert_eq!(rt.matrix_reactors("b", "m1", "🎉"), vec!["@cat:x"]);
        assert_eq!(rt.matrix_reactors("b", "m2", "👍"), vec!["@me:x"]);

        // A redaction takes that person out and leaves the others.
        assert_eq!(rt.take_matrix_reaction_target("$e1"), Some(("b".into(), "m1".into(), "👍".into(), false)));
        assert_eq!(rt.matrix_reactors("b", "m1", "👍"), vec!["@bob:x"]);
        assert!(rt.matrix_reactors("b", "m3", "👍").is_empty());
    }
}

#[cfg(test)]
mod voice_flag_tests {
    use super::*;

    #[test]
    fn a_shared_screen_is_read_off_the_voice_state() {
        let d = json!({ "self_stream": true, "self_video": false });
        let f = VoiceFlags::from_voice_state(&d);
        assert!(f.streaming);
        assert!(!f.video);
    }

    #[test]
    fn a_camera_is_not_a_screen_share() {
        // Independent, and they look nothing alike to whoever is watching.
        let d = json!({ "self_video": true });
        let f = VoiceFlags::from_voice_state(&d);
        assert!(f.video);
        assert!(!f.streaming);
    }

    #[test]
    fn a_server_mute_counts_as_muted() {
        // Who can undo it differs; whether anything is audible does not.
        let f = VoiceFlags::from_voice_state(&json!({ "mute": true }));
        assert!(f.muted);
        let f = VoiceFlags::from_voice_state(&json!({ "self_mute": true }));
        assert!(f.muted);
    }

    #[test]
    fn a_state_that_says_nothing_claims_nothing() {
        assert_eq!(VoiceFlags::from_voice_state(&json!({})), VoiceFlags::default());
    }
}

#[cfg(test)]
mod guild_buffer_tests {
    use super::Runtime;

    /// Two accounts signed in here can be in the same server, and what
    /// happens to one of them must not happen to the other's channels.
    ///
    /// This is the bug as it was reported: kicking one account out of a
    /// server took the other account's channels with it, because the answer
    /// to "which buffers are in this guild" was the same for both.
    #[test]
    fn one_accounts_channels_are_not_anothers() {
        let runtime = Runtime::new();
        runtime.set_discord_guild("discord:one|Server/#general", "g1");
        runtime.set_discord_guild("discord:one|Server/#other", "g1");
        runtime.set_discord_guild("discord:two|Server/#general", "g1");
        runtime.set_discord_guild("discord:one|Elsewhere/#general", "g2");

        let mine = runtime.discord_buffers_in_guild("discord:one", "g1");
        assert_eq!(mine.len(), 2, "got {mine:?}");
        assert!(mine.iter().all(|b| b.starts_with("discord:one|")));
        assert_eq!(runtime.discord_buffers_in_guild("discord:two", "g1").len(), 1);
        // And an account with nothing there is told nothing, rather than
        // being handed somebody else's.
        assert!(runtime.discord_buffers_in_guild("discord:three", "g1").is_empty());
    }
}

#[cfg(test)]
mod invite_tests {
    use crate::runtime::Runtime;
    use std::collections::HashSet;

    fn invite(room: &str) -> serde_json::Value {
        serde_json::json!({ "roomId": room, "name": room })
    }

    /// The bug this replaced: an incremental sync mentions a room only when
    /// something about it changed, so rebuilding the list from every response
    /// meant an invite lived for exactly one sync cycle and was wiped by the
    /// next one that had nothing to say about it. An invitation nobody has
    /// answered is not news that expires.
    #[test]
    fn an_invite_survives_a_sync_that_does_not_mention_it() {
        let runtime = Runtime::new();
        assert!(runtime.merge_matrix_invites("matrix:@me:example.org", vec![invite("!dm")], &HashSet::new()));
        // The next sync says nothing about it, as every quiet sync does.
        assert!(!runtime.merge_matrix_invites("matrix:@me:example.org", vec![], &HashSet::new()));
        assert_eq!(runtime.matrix_invites("matrix:@me:example.org").len(), 1);
    }

    /// And it does come down when it is actually answered - here or in
    /// another client, which looks the same from a sync: the room turns up
    /// as joined.
    #[test]
    fn answering_an_invite_takes_it_down() {
        let runtime = Runtime::new();
        runtime.merge_matrix_invites("matrix:@me:example.org", vec![invite("!dm")], &HashSet::new());
        let joined: HashSet<String> = ["!dm".to_string()].into_iter().collect();
        assert!(runtime.merge_matrix_invites("matrix:@me:example.org", vec![], &joined));
        assert!(runtime.matrix_invites("matrix:@me:example.org").is_empty());
    }

    /// Seeing the same invite again is not a change, or every sync would
    /// announce the same invitation to the client forever.
    #[test]
    fn the_same_invite_twice_is_not_news() {
        let runtime = Runtime::new();
        assert!(runtime.merge_matrix_invites("matrix:@me:example.org", vec![invite("!dm")], &HashSet::new()));
        assert!(!runtime.merge_matrix_invites("matrix:@me:example.org", vec![invite("!dm")], &HashSet::new()));
        assert_eq!(runtime.matrix_invites("matrix:@me:example.org").len(), 1);
    }
}

#[cfg(test)]
mod keyword_tests {
    use super::matches_keyword;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn a_word_on_its_own_counts() {
        assert!(matches_keyword("has anyone tried moho yet", &words(&["moho"])));
        assert!(matches_keyword("moho", &words(&["moho"])));
        assert!(matches_keyword("what about moho?", &words(&["moho"])));
    }

    /// The rule that decides whether this is usable at all: a keyword that
    /// matched inside longer words would light up half a busy channel.
    #[test]
    fn a_word_inside_another_word_does_not() {
        assert!(!matches_keyword("the catalogue is out", &words(&["cat"])));
        assert!(!matches_keyword("mohogany table", &words(&["moho"])));
        assert!(!matches_keyword("some_word", &words(&["some"])));
    }

    /// And the same word said properly later in the message still counts.
    #[test]
    fn one_bad_match_does_not_hide_a_good_one() {
        assert!(matches_keyword("the catalogue, and also the cat", &words(&["cat"])));
    }

    #[test]
    fn case_is_not_part_of_the_question() {
        assert!(matches_keyword("MOHO shipped", &words(&["moho"])));
        assert!(matches_keyword("moho shipped", &words(&["MoHo"])));
    }

    #[test]
    fn a_keyword_can_be_a_phrase() {
        assert!(matches_keyword("is it release day yet", &words(&["release day"])));
        assert!(!matches_keyword("release something", &words(&["release day"])));
    }

    #[test]
    fn nothing_asked_for_never_matches() {
        assert!(!matches_keyword("anything at all", &[]));
        assert!(!matches_keyword("anything at all", &words(&["", "   "])));
        assert!(!matches_keyword("", &words(&["moho"])));
    }

    /// Punctuation is not part of a word, so a keyword still counts when it
    /// is the thing being asked about.
    #[test]
    fn punctuation_around_a_word_is_not_part_of_it() {
        assert!(matches_keyword("(moho)", &words(&["moho"])));
        assert!(matches_keyword("moho: any news", &words(&["moho"])));
        assert!(matches_keyword("@moho", &words(&["moho"])));
    }
}

#[cfg(test)]
mod irc_cap_tests {
    use super::Runtime;

    /// A `CAP DEL` is the server stating a fact, so the capability is gone
    /// the moment it arrives - no acknowledgement, and nothing left behind.
    ///
    /// This is the half that matters: before it, moho went on believing it
    /// held a capability the server had withdrawn, and kept using it.
    #[test]
    fn a_withdrawn_capability_stops_being_held() {
        let rt = Runtime::new();
        rt.grant_irc_caps("a", "server-time away-notify chghost");
        assert!(rt.irc_has_cap("a", "away-notify"));

        rt.revoke_irc_caps("a", "away-notify");
        assert!(!rt.irc_has_cap("a", "away-notify"));
        // And only that one.
        assert!(rt.irc_has_cap("a", "server-time"));
        assert!(rt.irc_has_cap("a", "chghost"));
    }

    /// ISUPPORT keeps a token's value, and `-TOKEN` takes one back.
    #[test]
    fn isupport_keeps_values_and_takes_withdrawals() {
        let rt = Runtime::new();
        rt.note_irc_isupport("a", "WHOX CLIENTTAGDENY=*,-draft/react NETWORK=Libera");
        assert!(rt.irc_has_isupport("a", "whox"));
        assert_eq!(rt.irc_isupport_value("a", "WHOX").as_deref(), Some(""));
        assert_eq!(rt.irc_isupport_value("a", "clienttagdeny").as_deref(), Some("*,-draft/react"));
        rt.note_irc_isupport("a", "-CLIENTTAGDENY");
        assert_eq!(rt.irc_isupport_value("a", "CLIENTTAGDENY"), None);
        assert!(rt.irc_has_isupport("a", "NETWORK"));
    }

    /// Withdrawn by name, whatever value it was granted with.
    #[test]
    fn a_value_does_not_stop_a_capability_being_withdrawn() {
        let rt = Runtime::new();
        rt.grant_irc_caps("a", "sasl=PLAIN,EXTERNAL");
        assert!(rt.irc_has_cap("a", "sasl"));
        rt.revoke_irc_caps("a", "sasl=PLAIN");
        assert!(!rt.irc_has_cap("a", "sasl"));
    }

    /// A `CAP DEL` for an account that never negotiated anything, and for a
    /// capability never held, are both nothing rather than a panic.
    #[test]
    fn withdrawing_what_was_never_held_is_quiet() {
        let rt = Runtime::new();
        rt.revoke_irc_caps("nobody", "away-notify");
        rt.grant_irc_caps("a", "server-time");
        rt.revoke_irc_caps("a", "batch");
        assert!(rt.irc_has_cap("a", "server-time"));
    }
}

#[cfg(test)]
mod irc_metadata_tests {
    use super::Runtime;

    /// The same person is `Alice` in a roster and `alice` in a notification,
    /// and IRC matches nicks case-insensitively - so one of those must not be
    /// a different person.
    #[test]
    fn a_nick_is_the_same_nick_in_any_case() {
        let rt = Runtime::new();
        rt.set_irc_metadata("a", "Alice", "avatar", Some("https://example.net/a.png".into()));
        assert_eq!(rt.irc_metadata("a", "alice").get("avatar").map(String::as_str), Some("https://example.net/a.png"));
        assert_eq!(rt.irc_metadata("a", "ALICE").get("avatar").map(String::as_str), Some("https://example.net/a.png"));
    }

    /// A cleared key is somebody taking their avatar down, and has to leave
    /// nothing behind rather than an empty string that would render as a
    /// broken picture.
    #[test]
    fn clearing_a_key_removes_it() {
        let rt = Runtime::new();
        rt.set_irc_metadata("a", "alice", "avatar", Some("x".into()));
        rt.set_irc_metadata("a", "alice", "status", Some("away".into()));
        rt.set_irc_metadata("a", "alice", "avatar", None);
        let theirs = rt.irc_metadata("a", "alice");
        assert!(!theirs.contains_key("avatar"));
        assert_eq!(theirs.get("status").map(String::as_str), Some("away"));
    }

    /// Published facts are per connection, like capabilities: the next
    /// session subscribes again and is told afresh, and keeping the old
    /// answers would show an avatar somebody has since taken down.
    #[test]
    fn a_reconnect_forgets_what_was_published() {
        let rt = Runtime::new();
        rt.set_irc_metadata("a", "alice", "avatar", Some("x".into()));
        rt.clear_irc_caps("a");
        assert!(rt.irc_metadata("a", "alice").is_empty());
    }

    #[test]
    fn somebody_who_published_nothing_has_nothing() {
        let rt = Runtime::new();
        assert!(rt.irc_metadata("a", "nobody").is_empty());
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;

    #[test]
    fn a_mention_of_you_is_written_the_way_you_asked_to_be_called() {
        let say = |body: &str| rename_own_mentions(body, "Salastil", "You");
        assert_eq!(say("Salastil textgoeshere"), "@You textgoeshere");
        assert_eq!(say("@Salastil textgoeshere"), "@You textgoeshere");
        assert_eq!(say("hey salastil, look"), "hey @You, look");
        assert_eq!(say("thanks Salastil"), "thanks @You");
        // Twice in one line is twice.
        assert_eq!(say("Salastil: ask Salastil"), "@You: ask @You");
    }

    #[test]
    fn a_nick_inside_a_longer_word_is_not_a_mention() {
        let say = |body: &str| rename_own_mentions(body, "sal", "You");
        assert_eq!(say("salad for lunch"), "salad for lunch");
        assert_eq!(say("ask sal_ about it"), "ask sal_ about it");
        assert_eq!(say("ask sal about it"), "ask @You about it");
    }

    #[test]
    fn a_mention_pill_keeps_its_address_and_loses_its_name() {
        let html = "<a href=\"https://matrix.to/#/@salastil:example.org\">Salastil</a> textgoeshere";
        assert_eq!(
            rename_own_mentions_html(html, "salastil", "You"),
            "<a href=\"https://matrix.to/#/@salastil:example.org\">@You</a> textgoeshere"
        );
    }

    #[test]
    fn nothing_to_rename_leaves_the_line_alone() {
        assert_eq!(rename_own_mentions("hello there", "", "You"), "hello there");
        assert_eq!(rename_own_mentions("hello there", "sal", ""), "hello there");
        // The rename that is not one - the same name in different case.
        assert_eq!(rename_own_mentions("hi Sal", "sal", "Sal"), "hi Sal");
    }
}

/// Whether an account should show as idle because its person is away.
///
/// Only one that is online is moved: what somebody chose - idle, do not
/// disturb, invisible - stays until they choose again. Only where the service
/// has an idle, and not in a call.
pub(crate) fn auto_idle_rule(away: bool, chosen: &str, service_has_idle: bool, in_call: bool) -> bool {
    away && chosen == "online" && service_has_idle && !in_call
}

#[cfg(test)]
mod auto_idle_tests {
    use super::auto_idle_rule;

    #[test]
    fn an_online_account_goes_idle_when_its_person_is_away() {
        assert!(auto_idle_rule(true, "online", true, false));
        assert!(!auto_idle_rule(false, "online", true, false));
    }

    #[test]
    fn what_somebody_chose_is_kept() {
        for chosen in ["idle", "dnd", "invisible"] {
            assert!(!auto_idle_rule(true, chosen, true, false), "{chosen}");
        }
    }

    #[test]
    fn a_service_with_no_idle_is_left_alone() {
        assert!(!auto_idle_rule(true, "online", false, false));
    }

    #[test]
    fn nobody_is_idle_in_a_call() {
        assert!(!auto_idle_rule(true, "online", true, true));
    }
}

/// Whether a key belongs to an account being forgotten.
///
/// One rule for every map in this struct, which is what makes forgetting an
/// account tractable at all: a key is either the account id itself, or a
/// buffer id, and a buffer id is `<account id>|<whatever the service calls
/// it>`. Anything else - a guild id, an event id, a room id - cannot match
/// either shape, so a map keyed by one of those is left alone by the same
/// test rather than needing to be identified and skipped.
fn belongs_to(account_id: &str, key: &str) -> bool {
    key == account_id || (key.len() > account_id.len() && key.starts_with(account_id) && key.as_bytes()[account_id.len()] == b'|')
}

impl Runtime {
    /// Forgets everything this process is holding about an account.
    ///
    /// Removing an account used to clear its buffers, its groups, its
    /// highlights and its ignores, and leave the rest of this struct alone -
    /// seventy-odd maps, some keyed by account and most by buffer. Nothing
    /// there is written to disk, so it survived only until the daemon
    /// restarted; what it did do was follow an account that was removed and
    /// added again in the same session, which is exactly when somebody is
    /// most likely to be trying to fix something.
    ///
    /// Swept on the rule in `belongs_to` above rather than by knowing what
    /// each map means, which is what makes seventy-odd of them tractable: the
    /// rule never needs revisiting, only the list of fields does. That list is
    /// not automatic - a map added to this struct has to be added here too, or
    /// it is the one thing an account leaves behind.
    pub fn forget_account(&self, account_id: &str) {
        macro_rules! sweep {
            ($($field:ident),* $(,)?) => {
                $( self.$field.lock().unwrap().retain(|key, _| !belongs_to(account_id, key)); )*
            };
        }
        macro_rules! sweep_pairs {
            ($($field:ident),* $(,)?) => {
                $( self.$field.lock().unwrap().retain(|key, _| !belongs_to(account_id, &key.0)); )*
            };
        }
        // A set has no value half, so `retain` hands it one argument rather
        // than two - which is the whole reason these are separate macros, and
        // the reason three sets quietly escaped the sweep until the test
        // below learned to look for them.
        macro_rules! sweep_set {
            ($($field:ident),* $(,)?) => {
                $( self.$field.lock().unwrap().retain(|key| !belongs_to(account_id, key)); )*
            };
        }
        macro_rules! sweep_set_pairs {
            ($($field:ident),* $(,)?) => {
                $( self.$field.lock().unwrap().retain(|key| !belongs_to(account_id, &key.0)); )*
            };
        }

        sweep!(
            conn_states, connected_at, irc_handles, buffers, quiet,
            buffer_groups, task_handles, last_connect_attempt,
            restored_buffers, restored_groups, layout_confirmed,
            connect_generation, matrix_invites, discord_resync,
            discord_own_roles, discord_guild_roles, discord_guild_owners,
            discord_member_windows, presence, presence_total, own_identity,
            discord_channels, discord_gateway_sessions, ringing_calls,
            discord_guild_id, discord_buffer_emojis, emoji_catalogue,
            kick_watching, matrix_emoticons, discord_friends,
            kick_senders, twitch_senders, twitch_rights, steam_links, telegram_handles, stoat_handles, fluxer_handles, mattermost_handles, rocketchat_handles, googlechat_handles, slack_handles, signal_handles, xmpp_handles, steam_requests, kick_channels,
            kick_streams, kick_stream_fetched, live_cards,
            irc_channel_lists, irc_channel_directory, irc_caps, irc_metadata,
            discord_last_interaction, matrix_room_creators, matrix_room_versions,
            matrix_call_members, matrix_stickers, matrix_rooms,
            account_status, account_status_text, discord_voice_self, irc_transports,
            discord_gateway_senders, matrix_machines, matrix_reaction_targets,
            matrix_ignored, matrix_verification_peers,
            matrix_push_rules, irc_away, kick_pins,
            matrix_server_facts, irc_isupport, sneedchat_rooms,
            discord_premium, notify_held, discord_arrangements, rail_folders,
        );
        // Keyed by (account, something) or (buffer, something): the first
        // element carries the account either way.
        sweep_pairs!(
            discord_members, matrix_back_tokens, matrix_polls,
            matrix_poll_votes, matrix_room_names, matrix_space_parents,
            discord_member_list_targets, discord_voice_channels, discord_voice_states,
            discord_voice_names, discord_voice_avatars, discord_forum_tags, matrix_member_avatars,
            matrix_room_avatars, matrix_room_topics, matrix_power_levels, matrix_pinned,
            matrix_room_members, matrix_read_receipts,
            irc_whois, irc_keys, discord_mutes, matrix_presence,
            matrix_own_reactions, irc_splits, matrix_widgets,
            matrix_directs, discord_stage_topics, matrix_verifications, discord_joined,
        );
        sweep_set!(
            discord_history_inflight, matrix_encrypted_rooms, matrix_backup_enabled,
            emoji_unrestricted, wants_connected, discord_gated, irc_monitor, replaying,
            irc_rostered,
        );
        sweep_set_pairs!(matrix_previews_off);
    }
}

#[cfg(test)]
mod forget_tests {
    use super::belongs_to;

    /// Every map in the struct has to be in the sweep, and the list is
    /// hand-written - so this reads both and says which was forgotten.
    ///
    /// Source-reading in a test is unusual and earns its place here: the cost
    /// of a missing field is an account that leaves something behind, and the
    /// failure is silent in exactly the way the whole change exists to stop.
    #[test]
    fn every_map_is_swept_when_an_account_is_forgotten() {
        let src = include_str!("runtime.rs");
        let start = src.find("pub struct Runtime {").expect("the struct");
        let end = src[start..].find("\n}").expect("its end") + start;
        let fields: Vec<&str> = src[start..end]
            .lines()
            .filter_map(|line| {
                let line = line.trim_start();
                // Sets as well as maps. Three of them escaped this test for
                // as long as it only looked for HashMap - which is the
                // failure it exists to catch, happening to itself.
                // Also the ones written `std::collections::HashSet<`, which
                // the plain match above never saw: `wants_connected`,
                // `irc_monitor`, `silenced` and others were outside the test,
                // and outside the sweep with it.
                let (name, ty) = line.split_once(": Mutex<")?;
                ((ty.starts_with("HashMap<") || ty.starts_with("HashSet<") || ty.starts_with("std::collections::HashSet<")) && !name.contains(' '))
                    .then_some(name)
            })
            .collect();
        assert!(fields.len() > 70, "found only {} maps - the parse is wrong", fields.len());

        // To the end of the function rather than a fixed number of bytes: a
        // cap is a thing to outgrow silently, and outgrowing this one would
        // make the test start reporting maps that are in fact swept.
        let sweep = src.find("pub fn forget_account").expect("the sweep");
        let end = src[sweep..].find("\n    }\n}").expect("its end") + sweep;
        let sweep_body = &src[sweep..end];
        // As a whole word: `buffers` is inside `restored_buffers`, and
        // `presence` inside `matrix_presence`, so a plain substring test
        // passed with either of them missing from the sweep.
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let swept = |name: &str| {
            sweep_body.match_indices(name).any(|(at, _)| {
                let before = sweep_body[..at].chars().next_back();
                let after = sweep_body[at + name.len()..].chars().next();
                !before.is_some_and(is_word) && !after.is_some_and(is_word)
            })
        };
        let missing: Vec<&&str> = fields.iter().filter(|f| !swept(f)).collect();
        assert!(missing.is_empty(), "these maps would survive removing an account: {missing:?}");
    }

    /// The sweep itself, run: the other test reads the list, this one checks
    /// that what it names is actually emptied - for this account and its
    /// buffers, and for nobody else's.
    #[test]
    fn away_remembers_what_was_said_and_a_change_of_words_is_a_change() {
        let rt = super::Runtime::new();
        assert!(rt.set_irc_away_because("irc:a", "Bob", Some(Some("gone fishing".into()))));
        assert_eq!(rt.irc_away_reason("irc:a", "bob").as_deref(), Some("gone fishing"));
        assert!(!rt.set_irc_away_because("irc:a", "bob", Some(Some("gone fishing".into()))), "the same again is nothing");
        assert!(rt.set_irc_away_because("irc:a", "bob", Some(Some("lunch".into()))), "new words are drawn");
        // Learning they are away some other way must not forget the words.
        assert!(!rt.set_irc_away("irc:a", "bob", true));
        assert_eq!(rt.irc_away_reason("irc:a", "bob").as_deref(), Some("lunch"));
        // Away with nothing said, and back.
        assert!(rt.set_irc_away_because("irc:a", "amy", Some(None)));
        assert!(rt.is_irc_away("irc:a", "amy") && rt.irc_away_reason("irc:a", "amy").is_none());
        assert!(rt.set_irc_away("irc:a", "bob", false));
        assert!(!rt.is_irc_away("irc:a", "bob"));
        assert!(!rt.set_irc_away("irc:a", "bob", false), "back when already back is nothing");
    }

    #[test]
    fn forgetting_an_account_empties_it_and_only_it() {
        let rt = super::Runtime::new();
        rt.set_own_identity("irc:a", "alice");
        rt.set_own_identity("irc:ab", "bob");
        rt.matrix_rooms.lock().unwrap().insert("irc:a|#one".into(), "!one".into());
        rt.matrix_rooms.lock().unwrap().insert("irc:ab|#one".into(), "!one".into());
        rt.set_wants_connected("irc:a", true);
        rt.set_wants_connected("irc:ab", true);
        rt.notify_held.lock().unwrap().insert("irc:a|#one".into(), Default::default());
        rt.notify_held.lock().unwrap().insert("irc:ab|#one".into(), Default::default());
        rt.discord_members.lock().unwrap().insert(("irc:a|#one".into(), "u".into()), serde_json::json!({}));
        rt.set_steam_requests("irc:a", serde_json::json!({ "incoming": [1], "outgoing": [] }));
        rt.set_steam_requests("irc:ab", serde_json::json!({ "incoming": [2], "outgoing": [] }));

        rt.forget_account("irc:a");

        assert_eq!(rt.steam_requests("irc:a")["incoming"], serde_json::json!([]), "a forgotten account has no requests");
        assert_eq!(rt.steam_requests("irc:ab")["incoming"], serde_json::json!([2]));

        assert!(rt.own_identity.lock().unwrap().get("irc:a").is_none());
        assert!(rt.own_identity.lock().unwrap().get("irc:ab").is_some(), "a longer id that starts the same is another account");
        assert_eq!(rt.matrix_rooms.lock().unwrap().keys().collect::<Vec<_>>(), ["irc:ab|#one"]);
        assert!(rt.discord_members.lock().unwrap().is_empty());
        assert!(!rt.wants_connected("irc:a"), "a removed account is not wanted online");
        assert!(rt.wants_connected("irc:ab"));
        assert_eq!(rt.notify_held.lock().unwrap().len(), 1);
    }

    /// The whole of forgetting an account rests on this one test, so it is
    /// worth being explicit about what it must and must not match.
    #[test]
    fn a_key_belongs_to_an_account_or_it_does_not() {
        let account = "matrix:@salastil:matrix.salastil.com";

        // The account itself, and its buffers.
        assert!(belongs_to(account, account));
        assert!(belongs_to(account, "matrix:@salastil:matrix.salastil.com|!room:server"));
        assert!(belongs_to(account, "matrix:@salastil:matrix.salastil.com|"));

        // A different account on the same homeserver, whose id is a prefix of
        // nothing and shares a great deal of text with this one.
        assert!(!belongs_to(account, "matrix:@someone:matrix.salastil.com"));
        assert!(!belongs_to(account, "matrix:@someone:matrix.salastil.com|!room:server"));

        // The dangerous one: an account id that starts with this account's id.
        // Without the separator check, removing one would empty the other.
        assert!(!belongs_to(account, "matrix:@salastil:matrix.salastil.com.evil"));
        assert!(!belongs_to(account, "matrix:@salastil:matrix.salastil.com.evil|!room:server"));

        // And the keys that are neither: guild ids, event ids, room ids. A map
        // holding these is left alone by the same rule rather than needing to
        // be recognised and skipped.
        assert!(!belongs_to(account, "$event:server"));
        assert!(!belongs_to(account, "1295580917137670182"));
        assert!(!belongs_to(account, ""));
    }
}

#[cfg(test)]
mod a_disconnect_ends_when_a_connection_starts {
    use crate::backend::kick::testkit::{on_the_daemons_runtime, simulated_daemon};
    use crate::rpc::methods::dispatch;

    fn disconnected_account(state: &crate::AppState) -> String {
        let config: crate::accounts::SneedChatAccountConfig = serde_json::from_value(serde_json::json!({ "username": "tester", "password": "" })).expect("config");
        let id = state.accounts.add_sneedchat(config).expect("added").account_id();
        state.accounts.set_disconnected(&id, true).expect("marked");
        id
    }

    /// Signing in again is a `spawn`, and every `spawn` starts here.
    #[test]
    fn signing_in_again_clears_the_mark() {
        let state = simulated_daemon("disconnect-mark");
        let id = disconnected_account(&state);
        state.runtime.begin_connection(&state, &id);
        assert!(!state.accounts.is_disconnected(&id));
    }

    #[test]
    fn a_change_of_route_leaves_a_disconnected_account_alone() {
        let state = simulated_daemon("disconnect-route");
        let id = disconnected_account(&state);
        let (asked, account) = (state.clone(), id.clone());
        on_the_daemons_runtime(async move {
            // Off, not on: the router is one for the whole process, and a routed account would send other tests
            // through Tor. Either way an account whose route is set is otherwise started again.
            let params = serde_json::json!({ "accountId": account, "enabled": false });
            assert_eq!(dispatch(&asked, "setAccountRouted", &params, &Default::default()).await.1, None);
        });
        assert!(state.accounts.is_disconnected(&id));
    }
}
