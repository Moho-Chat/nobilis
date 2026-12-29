use serde::{Deserialize, Serialize};

/// One place an account's emoji come from: a Discord guild, a Kick channel,
/// Sneedchat's own table, a Matrix emoticon pack.
///
/// A source rather than a flat list because the picker is organised by where
/// things came from - that is how somebody finds an emote they half remember,
/// and it is the only way to say *why* one cannot be sent here.
///
/// ## Adding one
///
/// A backend calls `Runtime::set_emoji_source` with one of these and it
/// appears in every picker, with its own section and its own icon in the jump
/// strip. There is nothing to register, no list of services to extend, and no
/// change to the window: a source says where it can be sent, what choosing one
/// does (`kind`), and which of its entries are locked, and that is everything
/// the picker asks of it.
///
/// The one thing a new service must decide is what goes in `EmojiEntry::id` -
/// it is written into the message verbatim for a `"text"` source, so it has to
/// already be in whatever form that service reads.
#[derive(Serialize, Clone, Debug)]
pub struct EmojiSource {
    /// Unique within an account. A Discord guild id, a Kick channel slug.
    pub id: String,
    pub name: String,
    pub service: String,
    /// What choosing one of these does, which is not the same everywhere and
    /// is the thing a picker cannot guess.
    ///
    /// `"text"` - the entry's `id` is written into the message being composed.
    /// Discord, Kick, Sneedchat and Matrix emoticons all work this way: what
    /// is sent is a
    /// run of characters the service recognises.
    ///
    /// `"event"` - the entry is sent on its own, immediately, and never
    /// appears in the composer. A Matrix sticker is this.
    ///
    /// Adding a service means adding a source with one of these; nothing in
    /// the picker needs to learn its name. That is the whole of the contract -
    /// see `EmojiSource`'s own comment.
    pub kind: String,
    /// The guild's icon or the channel's avatar, for the jump strip.
    #[serde(rename = "iconUrl", skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
    /// Where these can be sent. Empty means anywhere this account can talk -
    /// which is what Sneedchat's table and a Matrix account's own pack are -
    /// and a
    /// non-empty list names the buffers, for the ones that are tied to a
    /// place unless a subscription says otherwise.
    #[serde(rename = "buffers")]
    pub buffers: Vec<String>,
    /// Usable away from `buffers` too, because something was paid for: Nitro,
    /// or a Kick subscription to this channel.
    #[serde(rename = "sendableAnywhere")]
    pub sendable_anywhere: bool,
    pub emoji: Vec<EmojiEntry>,
}

#[derive(Serialize, Clone, Debug)]
pub struct EmojiEntry {
    /// What goes in the message. Kick's `[emote:id:name]`, Discord's id, a
    /// a Sneedchat shortcode, a Matrix `:name:` - whatever this service reads.
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub animated: bool,
    /// Owned by somewhere this account has not paid into, so it can be looked
    /// at and not sent. Shown rather than hidden: the picker is also how
    /// somebody learns what subscribing would buy.
    #[serde(default)]
    pub locked: bool,
}

/// Matches the wire contract's Account JSON shape exactly (see
/// daemon/nobilis/model.c's nobilis_account_json) - the frontend renders these
/// fields directly, so names/shape here are not negotiable.
#[derive(Serialize, Clone, Debug)]
pub struct Account {
    pub id: String,
    pub service: String,
    /// How the user is presenting themselves: "online" or "idle".
    /// Distinct from `state`, which is whether the connection is up - a
    /// disconnected account still remembers the status it will reconnect with.
    #[serde(default)]
    pub status: String,
    /// What the account says beside its status - Discord's custom status,
    /// Matrix's status message. Empty for none, and for every service with
    /// nowhere to put one.
    #[serde(rename = "statusText", default)]
    pub status_text: String,
    /// Shown as idle because the person has stepped away, and not because they
    /// said so: `status` then reads idle while what they chose is online, and
    /// coming back puts it right without anyone touching it.
    #[serde(rename = "autoIdle", default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_idle: bool,
    #[serde(rename = "displayName")]
    pub display_name: String,
    pub state: String,
    /// Whether the user explicitly disconnected this account, persisted across restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disconnected: bool,
    pub autojoin: String,
    #[serde(rename = "hasNickservPassword")]
    pub has_nickserv_password: bool,
    #[serde(rename = "saslEnabled")]
    pub sasl_enabled: bool,
    #[serde(rename = "saslUsername")]
    pub sasl_username: String,
    #[serde(rename = "allowPlaintextSasl")]
    pub allow_plaintext_sasl: bool,
    /// Whether to reconnect to log in when SASL returns mid-connection and
    /// the server will not take a live login. IRC-only; false elsewhere.
    #[serde(rename = "reconnectForSasl")]
    pub reconnect_for_sasl: bool,
    /// Which SASL mechanism this account is pinned to, or empty for the
    /// default. IRC-only; empty everywhere else.
    #[serde(rename = "saslMechanism")]
    pub sasl_mechanism: String,
    /// Whether a TLS client certificate is configured for SASL EXTERNAL. The
    /// path itself is not reported - a frontend never needs it, and it names a
    /// file on the machine the daemon is running on rather than this one.
    #[serde(rename = "hasSaslCertificate")]
    pub has_sasl_certificate: bool,
    /// The words that make a message here worth being told about, besides
    /// this account's own name. Reported with the account so the field that
    /// edits them can be filled in without a second question.
    #[serde(rename = "highlightKeywords", default)]
    pub highlight_keywords: Vec<String>,
    /// The nick this account is actually using right now.
    ///
    /// Not the same as the configured one: a session that landed on the alt
    /// nick is using that until GHOST reclaims the real one. Reported because
    /// a client cannot otherwise tell which row in a member list is the person
    /// using it - and therefore cannot tell whether they hold op.
    ///
    /// Empty for every service that has no such concept.
    #[serde(rename = "currentNick")]
    pub current_nick: String,
    /// Whether this account's connection is encrypted.
    ///
    /// Reported so a frontend can tell the truth about what sending
    /// credentials over it would mean. SASL PLAIN on a cleartext link is the
    /// password in the clear, and a settings pane that cannot see the
    /// difference can only nag about it always or never mention it at all.
    /// Every other service is encrypted by construction - they are all HTTPS
    /// or WSS - so only IRC ever reports false.
    pub ssl: bool,
    #[serde(rename = "hasPassword")]
    pub has_password: bool,
    /// A real avatar image URL (currently Discord's CDN only - IRC has no
    /// such concept) for the account switcher/sidebar to render instead of
    /// a generic colored initial.
    #[serde(rename = "avatarUrl", skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// Currently-enabled Sneedchat rooms (empty for every other service) -
    /// see accounts.rs's SneedChatRoom / the setSneedChatRooms RPC. There's
    /// no server-side "list every room" endpoint wired up yet, so the
    /// settings UI's own known-channel catalog cross-references against
    /// this to know which toggles should show as on.
    #[serde(rename = "sneedchatRooms", skip_serializing_if = "Vec::is_empty")]
    pub sneedchat_rooms: Vec<SneedChatRoomInfo>,
    #[serde(rename = "torMode", skip_serializing_if = "Option::is_none")]
    pub tor_mode: Option<String>,
    #[serde(rename = "torProxy", skip_serializing_if = "Option::is_none")]
    pub tor_proxy: Option<String>,
    /// IRC-only: tunnel this account's connection through a SOCKS5 proxy
    /// (an external Tor daemon/Tor Browser, not the embedded Arti client -
    /// see accounts.rs's IrcAccountConfig::use_tor doc comment). Always
    /// false for every other service.
    #[serde(rename = "useTor")]
    pub use_tor: bool,
    /// "clearnet", "service" or "strict" - see accounts::route_level.
    #[serde(rename = "routeLevel")]
    pub route_level: String,
    /// Matrix-only: whether this account currently has server-side room
    /// key backup (a recovery key) set up - see backend/matrix/backup.rs.
    /// Always false for every other service.
    #[serde(rename = "hasKeyBackup")]
    pub has_key_backup: bool,
    /// Matrix only: a media server for room calls, where the homeserver names
    /// none of its own. Absent on every other service and on a Matrix account
    /// that has not been given one.
    #[serde(rename = "rtcFocusUrl", skip_serializing_if = "Option::is_none")]
    pub rtc_focus_url: Option<String>,
    /// Matrix only: whether this account uses sliding sync where offered.
    #[serde(rename = "slidingSync", default)]
    pub sliding_sync: bool,
    /// Matrix only: whether this account keeps a dehydrated device.
    #[serde(rename = "dehydration", default)]
    pub dehydration: bool,
    /// Twitch only: whether this account holds a twitch.tv website session for
    /// playing video as the person (their Turbo, their subscriptions). Said as
    /// a yes or no and never the session itself.
    #[serde(rename = "webSession", default, skip_serializing_if = "std::ops::Not::not")]
    pub web_session: bool,
    /// Twitch only: whether this account was signed in with the rights to
    /// moderate, whisper and change its colour.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moderation: bool,
    /// IRC only: whether this connection carries reactions - the server relays
    /// client tags and does not refuse `+draft/react`. Read off the live
    /// connection, so false while it is down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reactions: bool,
    /// XMPP only: why an account that stopped did (`password`, `certificate`, `certificate-changed`, `setup`), so the card can
    /// say it in a word and offer the one thing that helps.
    #[serde(rename = "stopReason", default, skip_serializing_if = "String::is_empty")]
    pub stop_reason: String,
}

/// One room in a Sneedchat account's currently-enabled list, as exposed on
/// `Account.sneedchatRooms` - see accounts.rs's own SneedChatRoom (the
/// persisted config shape this mirrors).
#[derive(Serialize, Clone, Debug)]
pub struct SneedChatRoomInfo {
    pub id: String,
    pub name: String,
}

/// Matches Buffer JSON (daemon/nobilis/model.c's nobilis_buffer_json).
/// `id` = "<accountId>|<name>"; `kind` is "channel"|"dm"|"server".
/// Whether a URL some other party supplied points at the web.
///
/// The test for anything a remote sender controls that will be drawn or
/// fetched - an avatar, a picture link. Local paths are only ever ones the
/// daemon wrote itself (#247), so a sender's `file://`, a bare path or any
/// other scheme is not a URL to pass on.
pub fn is_web_url(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")) && !url.chars().any(char::is_control)
}

/// On-demand chat connection state for a Kick or Twitch channel.
///
/// Channels on these services do not connect on startup unless autojoin is
/// enabled: they stay idle (keeping their stored history and live dot) until a
/// window shows them or somebody sends into them, then stay connected for one
/// hour after the last viewer leaves.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChannelState {
    Idle,
    Connecting,
    Connected,
    Failed,
}

/// Where stored chat ended right before an idle channel began connecting.
///
/// Anchored to the last stored message id and its timestamp so that even if
/// recent messages are backfilled into the gap, frontends draw the marker
/// where the earlier chat actually ended without duplicating it into scrollback.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PriorChatEnd {
    #[serde(rename = "messageId")]
    pub message_id: String,
    pub ts: i64,
}

/// Whether a buffer uses on-demand channel connections (Kick and Twitch channels).
pub fn is_on_demand_channel(account_id: &str, kind: &str) -> bool {
    kind == "channel" && (account_id.starts_with("kick:") || account_id.starts_with("twitch:"))
}

/// Why a buffer is not receiving, when the account itself is fine.
///
/// A Sneedchat room has its own connection, an IRC channel can refuse the
/// join, a Kick channel can be waiting on Kick - so "the account is connected"
/// does not mean every conversation under it is. Absent when the buffer is
/// live; the account's own state covers the case where nothing is.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BufferLink {
    /// "connecting" while it is being joined or retried, "down" when the
    /// service has said no, or something between here and it has.
    pub state: String,
    /// What a person reads: "The chat is down - the forum is up".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Which part failed, for a client that draws them differently:
    /// "tor", "network", "site", "chat", "refused".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

impl BufferLink {
    pub fn connecting() -> Self {
        Self { state: "connecting".to_string(), detail: None, cause: None }
    }

    pub fn down(cause: &str, detail: impl Into<String>) -> Self {
        Self { state: "down".to_string(), detail: Some(detail.into()), cause: Some(cause.to_string()) }
    }
}

/// A warning the service has put on a conversation, drawn above it until the
/// person has seen it. Steam's "this person may not be who they appear to be".
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BufferNotice {
    /// Which warning it is, for a client that draws them differently:
    /// "suspicious".
    pub kind: String,
    /// What a person reads.
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Buffer {
    pub id: String,
    #[serde(rename = "accountId")]
    pub account_id: String,
    pub kind: String,
    pub name: String,
    /// Unix timestamp of the buffer's most recent message (0 if none yet) -
    /// seeded from persisted scrollback when the buffer is (re)created, then
    /// bumped live on every new message so the frontend can sort buffers by
    /// recent activity without querying history itself.
    #[serde(rename = "lastActivityTs", default)]
    pub last_activity_ts: i64,
    /// The buffer's own picture: a room's avatar for Matrix (a resolved local
    /// file:// path, same reasoning as Message::avatar_url), or for a direct
    /// message the other person's. Absent for channels, which have no
    /// per-channel avatar concept outside Matrix. See Runtime::
    /// set_buffer_avatar.
    #[serde(rename = "avatarUrl", skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// The heading this buffer sits under, where the service has such a thing -
    /// a Discord category. Absent for everything else, and for channels the
    /// server left uncategorised, which belong above the first heading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Where the service puts this buffer in its own ordering.
    ///
    /// One number rather than a category rank and a channel rank, because a
    /// client only ever needs to sort by it: it is the category's position and
    /// the channel's position folded together, so channels sort within their
    /// heading and headings sort against each other.
    #[serde(default)]
    pub position: i64,
    /// Set while this buffer exists but the service has not yet told us what
    /// is in it - a Matrix room between joining it and its first sync.
    ///
    /// Carried so a room can appear the moment somebody joins rather than
    /// whenever the server gets round to mentioning it, which on a large room
    /// is many seconds later and reads as the join having done nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub syncing: bool,
    /// Set while this buffer's own connection is not up - see BufferLink.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<BufferLink>,
    /// A warning on this conversation, until it is dismissed - see BufferNotice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<BufferNotice>,
    /// Whether this room is end-to-end encrypted (Matrix only - absent,
    /// not `false`, for every other protocol, since "encrypted" isn't a
    /// meaningful concept for them at all). Drives the lock/unlock
    /// indicator in the message input - see Runtime::
    /// mark_matrix_room_encrypted.
    #[serde(rename = "encrypted", skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    /// The channel's own modes, as the letters the server writes them with -
    /// "+mnt". IRC only, and absent until the server has said, which it does
    /// on join and whenever they change.
    ///
    /// Carried so a client can say why a message will not send. A moderated
    /// channel refuses one with an error that names a numeric, and "you cannot
    /// speak here" is a better thing to have known beforehand.
    #[serde(rename = "channelModes", skip_serializing_if = "Option::is_none")]
    pub channel_modes: Option<String>,
    /// Which BufferGroup this buffer belongs to - a Discord guild, a Matrix
    /// space, or the account itself for protocols with no such concept.
    /// Absent only while a backend has not yet placed it.
    #[serde(rename = "groupId", skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// The service's own identifier for this buffer - a Discord channel id.
    ///
    /// Every other field here is named the way a person would say it, which is
    /// deliberate; this one is the exception because message bodies are not. A
    /// Discord message linking a channel carries the raw `<#id>` token and
    /// nothing else, so a frontend that wants to draw that as a channel name -
    /// and open it when clicked - needs the id to match against. Kept as a
    /// field rather than resolved on the way in so that scrollback stored
    /// before the channel was ever seen still reads correctly once it is.
    #[serde(rename = "remoteId", skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    /// What this conversation was set to: every message, only what mentions
    /// you, nothing - or left alone, which says nothing at all.
    ///
    /// Kept on the account where the service has a setting for it (Matrix push
    /// rules, a Discord channel override), so one made on a phone arrives here
    /// and one made here arrives there; kept by the daemon everywhere else.
    /// A frontend draws and offers it the same either way - see notify.rs. It
    /// is the level as set on *this* conversation: what a server's own default
    /// makes of it is the daemon's to apply, not a frontend's to work out.
    #[serde(default, skip_serializing_if = "crate::notify::NotifyLevel::is_default")]
    pub notify: crate::notify::NotifyLevel,
    /// What actually applies, where that is not what was set here: a channel
    /// left on its default inside a server somebody muted is silent, and a row
    /// that drew itself as an ordinary channel would be a lie about the sound.
    /// Absent when the two agree, which is nearly always.
    #[serde(rename = "notifyApplied", default, skip_serializing_if = "Option::is_none")]
    pub notify_applied: Option<crate::notify::NotifyLevel>,
    /// Starred on the account itself: Matrix's `m.favourite` tag today.
    ///
    /// The account's own filing rather than this window's, and the reason it
    /// is carried separately from the local pin: a pin is a thing somebody
    /// did here, while this was very likely done in another client and is
    /// what they expect to find when they open this one. Both raise a
    /// conversation to the top of the list.
    #[serde(rename = "favourite", default, skip_serializing_if = "std::ops::Not::not")]
    pub favourite: bool,
    /// The other end of the same idea: `m.lowpriority`, a room the account
    /// has pushed to the bottom of its list. Not muted - it still says when
    /// somebody speaks, it simply stops competing for the top of the rail.
    #[serde(rename = "lowPriority", default, skip_serializing_if = "std::ops::Not::not")]
    pub low_priority: bool,
    /// This conversation is the service itself talking to the account.
    ///
    /// Matrix's server notices room, which a homeserver uses to say something
    /// it needs a person to see - a terms-of-service change, a quota, an
    /// account restriction. Worth marking because it looks exactly like an
    /// ordinary room from a stranger otherwise, and because it cannot be
    /// left: the server refuses, so a client offering to leave it is offering
    /// something that fails.
    ///
    /// Not Matrix-only as an idea - Discord's system messages are the same
    /// thing - so it is named for what it is rather than after the tag.
    #[serde(rename = "serviceRoom", default, skip_serializing_if = "std::ops::Not::not")]
    pub service_room: bool,
    /// A small glyph drawn in front of the name in the list, for what kind of conversation it is where the service
    /// has kinds a person looks for: Telegram's broadcast channels ("campaign", a horn) and bots ("smart_toy").
    #[serde(rename = "nameIcon", default, skip_serializing_if = "Option::is_none")]
    pub name_icon: Option<String>,
    /// What the conversation says it is for: an IRC channel's topic, a Matrix
    /// room's, a Discord channel's. Absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Why nothing can be said here, when that is so: a channel this account may
    /// read but not write in, or Discord's own notices. Absent where it can.
    #[serde(rename = "readOnly", default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
    /// Seconds between messages when slow mode is enabled and applies to this account.
    #[serde(rename = "slowmodeSecs", default, skip_serializing_if = "is_zero_u64")]
    pub slowmode_secs: u64,
    /// A Discord forum (or media channel): not a conversation but a list of
    /// posts, each of which is a thread. Opened as a pane of its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forum: bool,
    /// Marked by the service as for adults only (a Fluxer or Discord channel's age restriction), so it is marked here.
    #[serde(rename = "ageRestricted", default, skip_serializing_if = "std::ops::Not::not")]
    pub age_restricted: bool,
    /// How many messages the service itself counts as unread here, where it keeps a count a client could not work
    /// out from the messages it has: a Telegram topic of a group that was never opened here. A starting point for
    /// the window's own count, which then follows live messages; absent when there is none.
    #[serde(rename = "unreadSeed", default, skip_serializing_if = "is_zero")]
    pub unread_seed: u32,
    /// How many of those mention this account.
    #[serde(rename = "mentionsSeed", default, skip_serializing_if = "is_zero")]
    pub mentions_seed: u32,
    /// Kick and Twitch channels only: on-demand connection state
    /// (`"idle"` | `"connecting"` | `"connected"` | `"failed"`). Absent for
    /// services that do not connect channels on demand.
    #[serde(rename = "channelState", default, skip_serializing_if = "Option::is_none")]
    pub channel_state: Option<ChannelState>,
    /// Why an on-demand channel failed to connect, when `channel_state` is `Failed`.
    #[serde(rename = "channelStateError", default, skip_serializing_if = "Option::is_none")]
    pub channel_state_error: Option<String>,
    /// Where stored chat ended before the current connection began, so windows
    /// can draw an ephemeral divider without saving markers into scrollback.
    #[serde(rename = "priorChatEnd", default, skip_serializing_if = "Option::is_none")]
    pub prior_chat_end: Option<PriorChatEnd>,
    /// Kick and Twitch channels only: whether this channel connects automatically
    /// on startup and stays connected when no window is showing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autojoin: bool,
    /// Kick and Twitch channels only: whether to emit a notification when this
    /// channel goes live.
    #[serde(rename = "notifyLive", default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_live: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// The rail entry a buffer belongs to when its protocol has no grouping of
/// its own - IRC and Sneedchat today, Matrix until spaces are read. Backends
/// that do have grouping (Discord guilds) override it per buffer, so this is
/// the default rather than a special case.
pub fn account_group_id(account_id: &str) -> String {
    format!("account:{account_id}")
}

/// One entry in a frontend's server rail: a Discord guild, a Matrix space, an
/// account's direct messages, or - for IRC and Sneedchat, which have no such
/// concept - the account itself.
///
/// Deliberately one generic shape rather than per-protocol fields. What a
/// frontend needs to draw a rail is the same regardless of where the grouping
/// came from, and a protocol that gains grouping later (Matrix spaces) becomes
/// a backend change with no wire change and no frontend change.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BufferGroup {
    /// Stable across restarts and unique across accounts, so a frontend can
    /// persist which entry was selected.
    pub id: String,
    #[serde(rename = "accountId")]
    pub account_id: String,
    /// "irc" | "discord" | "sneedchat" | "matrix" - what brand mark to fall
    /// back to when there is no icon.
    pub service: String,
    /// "guild" | "space" | "dms" | "account".
    pub kind: String,
    pub name: String,
    /// A local `file://` path once fetched, absent when the group has no icon
    /// of its own. Remote URLs are never handed out: a Discord guild icon is
    /// on a CDN the client can reach, but a Matrix space avatar is behind an
    /// access token and a Sneedchat one is only reachable over Tor, so
    /// resolving them here is what keeps every frontend uniform.
    #[serde(rename = "iconUrl", skip_serializing_if = "Option::is_none")]
    pub icon_url: Option<String>,
    /// Rail ordering. Ties break on name, so the order is stable rather than
    /// whatever the gateway happened to send.
    #[serde(default)]
    pub position: i64,
    /// Set while this account has joined but cannot yet speak - Discord's
    /// membership screening, where a server makes you agree to its rules
    /// first. Carried on the group rather than fetched per guild because a
    /// client needs it to say why the box is refusing, and the group is
    /// already the thing it has in hand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

/// A cached snapshot of the message being replied to, taken at receive
/// time - not a live reference. Discord hands us the referenced message's
/// author/content inline with the reply itself (`referenced_message`), so
/// there's no need to look anything up, and the preview still means
/// something even if the original later scrolls out of local history or
/// gets deleted. `id` is what the frontend's "jump to" click targets if
/// the original happens to already be loaded.
#[derive(Serialize, Clone, Debug, Default)]
pub struct ReplyPreview {
    pub id: String,
    pub from: String,
    pub body: String,
    /// Whether `id` is a thread rather than a single message being answered.
    ///
    /// The two are the same field because they are the same fact from the
    /// protocol's side - Matrix says both with `m.relates_to`, and a threaded
    /// message names its thread where a reply names its target. What differs
    /// is what a client should do with it: a reply points somewhere, a thread
    /// is somewhere, and only the second can be opened and continued.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thread: bool,
    /// Whether this names a message brought here rather than one answered.
    ///
    /// Discord says a reply and a forward the same way - a reference to
    /// another message - and only the reference's own type tells them apart.
    /// Read as a reply, a forward drew the arrow a reply gets with nothing
    /// beside it, which is how a forwarded message announced itself as
    /// something else entirely.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forwarded: bool,
    /// The message a whole chain of replies grew from, where the service
    /// groups them into one conversation.
    ///
    /// Kick does: every reply carries the id of the message at the top of its
    /// chain, however deep it is, while `id` stays the message it answered. A
    /// reply therefore points two ways - back at what it quoted, and up at the
    /// thread it belongs to - and a client wants both: the first for the quote
    /// above it, the second for a thread to open.
    #[serde(rename = "threadRoot", default, skip_serializing_if = "Option::is_none")]
    pub thread_root: Option<String>,
    /// The conversation the message answered lives in, when it is not this one.
    ///
    /// Telegram can answer a post in another channel; the quote then names where it came from, and a client can
    /// take the reader there. A buffer id, present only when that conversation is one the account has open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<String>,
}

/// Why a message the service took down is gone, kept with the message.
///
/// Kick tells everyone in a channel when a message is removed, and says by
/// whom only as far as "a machine did it, and for breaking these rules". The
/// text stays here rather than leaving the log, so that what it said is still
/// readable - how it is drawn is up to the client.
#[derive(Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Moderated {
    /// Whether Kick's automatic moderation did it, rather than a person.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ai: bool,
    /// The rules it was said to break: `hate`, `harassment`, and so on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
}

/// How a service says a sender should look.
///
/// One value rather than two more parameters on `record_message_at`, which was
/// already carrying seventeen: colour and badges always travel together,
/// always come from the same place, and are always absent together for the
/// protocols that have no such idea.
#[derive(Clone, Debug, Default)]
pub struct SenderStyle {
    pub color: Option<String>,
    pub badges: Vec<crate::backend::kick::api::Badge>,
}

/// One emoji's reaction tally on a message. `me` is whether *this*
/// account is among the reactors - Discord's REACTION_ADD/REMOVE events
/// are per-user, so this is accumulated incrementally rather than
/// snapshotted (see backend/discord/messages.rs's reaction handling).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Reaction {
    pub emoji: String,
    pub count: i64,
    pub me: bool,
    /// Only meaningful for a custom Discord emoji (see backend/discord/messages.rs's
    /// extract_reactions) - whether the frontend should build its CDN
    /// image URL with a `.gif` extension instead of `.png`. Always false
    /// for a plain Unicode emoji, which the frontend renders as text and
    /// never looks at this for.
    #[serde(default)]
    pub animated: bool,
}

/// A Discord rich embed (title/description/color/timestamp box - a
/// webhook's or bot's own formatted content, distinct from the plain
/// `body` text) - see backend/discord/messages.rs's extract_embeds. `color` is
/// Discord's own decimal RGB value (e.g. 15844367); the frontend renders
/// it as a colored accent bar down the embed's left edge, same as
/// Discord's own client does, and re-renders it live if a later edit
/// changes it (a webhook can restyle an existing embed - status-bridge
/// bots commonly do this to signal connected/degraded/down).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Embed {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The picture on the card, as a local path.
    ///
    /// A link preview is mostly its picture, and the one a homeserver hands
    /// back is an mxc URI needing a token no frontend holds - so it is
    /// fetched and cached like every other piece of Matrix media, and what
    /// travels is the file. Discord embeds carry none of these today; the
    /// field is on the shared shape because a card with a picture is what an
    /// unfurled link is, whoever unfurled it.
    #[serde(rename = "imageUrl", skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    /// Who serves what the card is about - "YouTube" - drawn small above the
    /// rest, as Discord does. Discord's embeds carry it; an unfurled link
    /// gets it from whoever described it (see unfurl.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Who made it: a video's channel, an article's byline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// The colour the service draws that name in, as `#rrggbb` - Kick lets
    /// everybody pick one, and a gift card in somebody's own colour is theirs.
    #[serde(default, rename = "authorColor", skip_serializing_if = "Option::is_none")]
    pub author_color: Option<String>,
    /// The labelled lines a bot puts under the description: "Status - Open".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<EmbedField>,
    /// The small line along the bottom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    /// A button along the bottom of the card, where the service puts one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cta: Option<EmbedLink>,
    /// "notice" for the platform's own notices to an account, which are drawn as
    /// what they are rather than as a bot's card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// A glyph for the card's heading: "warning" for the ones that act on an account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Where the moving picture itself is, for `kind` "gif": a video or an image
    /// a window can play as it stands, which is not the page the link led to.
    #[serde(rename = "mediaUrl", default, skip_serializing_if = "Option::is_none")]
    pub media_url: Option<String>,
    /// "video" or "image": which of the two `media_url` is, said outright because
    /// the address often cannot say - a proxied one ends in whatever the original
    /// did, and a guess from the ending is wrong for the ones that have none.
    #[serde(rename = "mediaKind", default, skip_serializing_if = "Option::is_none")]
    pub media_kind: Option<String>,
    /// Its size, so the row can be laid out before a byte of it has arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// What the card is about, for the kinds that are about one thing: an invite's server (its id), so a window can say
    /// whether the person is in it already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// A link with its words.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct EmbedLink {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// One of an embed's labelled lines.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct EmbedField {
    pub name: String,
    pub value: String,
}

/// Something on a message that can be pressed.
///
/// Discord's own name for these is components, and a great many servers now
/// work through them: a bot posts a message and the thing it is for is the
/// button underneath, not the words. A client that draws only the words shows
/// half of what was sent - a role picker with no roles, a ticket panel with no
/// way to open a ticket.
///
/// Deliberately not modelled after Discord's wire shape. Their type numbers
/// (2 is a button, 3 is a select) mean nothing to a frontend and would leak an
/// integer nobody can read into every other protocol that grows the same idea.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Component {
    /// "button" or "select".
    pub kind: String,
    /// What the service calls this control, sent back when it is used. A link
    /// button has none: pressing it opens a page rather than telling anybody.
    #[serde(rename = "customId", skip_serializing_if = "Option::is_none")]
    pub custom_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// primary, secondary, success, danger or link - which is what the colour
    /// means, rather than the number the service sends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    /// Where a link button goes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    /// The emoji on the button, as this client writes emoji elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji: Option<String>,
    /// What a select offers. Empty for a button.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ComponentOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Which row it was on, so a client can draw them as they were laid out.
    #[serde(default)]
    pub row: i64,
}

/// One choice in a select menu.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ComponentOption {
    pub value: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A file attached to a message, described rather than inlined.
///
/// Modelled on how Matrix itself carries media and how matrix-rust-sdk hands
/// it to a client: the metadata travels beside the message, and the bytes are
/// resolved separately into a local cache file whose path is reported here.
/// The message body keeps whatever text the protocol actually sent (for Matrix
/// media that is the filename), so a frontend never has to reverse-engineer an
/// attachment back out of prose.
///
/// Every protocol that has attachments already describes them this way -
/// Matrix in `content.info`, Discord in its `attachments` array - so this is
/// mostly a matter of not throwing that structure away.
///
/// `path`/`thumbnail_path` are local `file://` URLs, present once the daemon
/// has fetched the bytes. They are the only route a frontend has to media
/// behind Tor, a Matrix access token, or E2EE decryption - the same reason
/// matrix-rust-sdk returns a temp-file handle rather than a URL.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Attachment {
    /// "image" | "video" | "audio" | "file" - the broad shape, so a frontend
    /// can choose a renderer without parsing mimetypes itself.
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mimetype: Option<String>,
    /// The original filename, where the protocol supplies one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Intrinsic pixel dimensions, when known. A frontend can reserve layout
    /// space with these before any bytes arrive, which is what stops a message
    /// list reflowing as images load.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// A compact placeholder to paint while the real image loads (Matrix's
    /// blurhash, where the sender provided one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blurhash: Option<String>,
    /// How long the recording runs, where the service says.
    ///
    /// Carried for voice messages, which are ordinary traffic in Discord DMs
    /// and arrived here as an audio file with nothing to say what it was.
    /// Knowing the length before a byte is fetched is most of what makes one
    /// readable: a voice message is a thing people decide whether to listen to.
    #[serde(rename = "durationSecs", skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// The picture of the sound, as the sender's client drew it.
    ///
    /// Discord sends up to 256 bytes, base64'd, each one an amplitude sample.
    /// Kept encoded rather than expanded into numbers: it is drawn once and
    /// this is four times smaller on the wire and in the scrollback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waveform: Option<String>,
    /// Somebody spoke this rather than attaching a file of it.
    ///
    /// The service's own flag, not a guess from the mimetype: an .ogg someone
    /// uploaded deliberately is an audio file and should be offered as one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub voice: bool,
    /// The service is still converting this file: there is nothing to show yet,
    /// but there will be, so the row keeps its place (`width` and `height`, as
    /// the service will draw it) and says so. Replaced by the real attachment
    /// when it is ready.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub processing: bool,
    /// Locally cached full-size media.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Locally cached thumbnail, when the protocol offers one. Preferring this
    /// for previews avoids pulling a full-size original over Tor or off a
    /// homeserver just to draw a small image.
    #[serde(rename = "thumbnailPath", skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<String>,
    /// The remote URL, for "open the original" and for re-fetching after a
    /// cache sweep. Not directly loadable by a frontend for Sneedchat (Tor)
    /// or Matrix (auth), which is what `path` is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Matches Message JSON (daemon/nobilis/uiops_conv.c + store.c's row shape).
#[derive(Serialize, Clone, Debug)]
pub struct Message {
    pub id: String,
    #[serde(rename = "bufferId")]
    pub buffer_id: String,
    pub from: String,
    pub body: String,
    pub ts: i64,
    #[serde(rename = "isAction")]
    pub is_action: bool,
    #[serde(rename = "isHighlight")]
    pub is_highlight: bool,
    pub kind: String,
    #[serde(rename = "replyTo", skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<ReplyPreview>,
    #[serde(default)]
    pub edited: bool,
    /// When it was edited, in Unix seconds, where this client saw the edit
    /// happen. Absent for an edit that was already there when the message was
    /// first read, and for what was never edited.
    #[serde(rename = "editedTs", default, skip_serializing_if = "Option::is_none")]
    pub edited_ts: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    /// Whether the account viewing this sent it - the same identity check
    /// already used for highlight detection, just also exposed so the
    /// frontend can gate Edit/Delete without fragile name-matching of its
    /// own (a local display-name override shouldn't break that check).
    #[serde(rename = "isOwn", default)]
    pub is_own: bool,
    /// The sender's real avatar image URL (Discord only - see backend/
    /// discord/messages.rs's author_avatar_url; IRC/XMPP have no such concept).
    /// Covers the account's own messages too, same mechanism, no special
    /// casing - Discord's gateway echo of a self-sent message carries the
    /// full `author` object same as anyone else's.
    #[serde(rename = "avatarUrl", skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// Structured rich embeds attached to this message (Discord only) -
    /// see the Embed doc comment. Replaces the old behavior of just
    /// dumping an embed's title/description into `body` as plain text.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub embeds: Vec<Embed>,
    /// Files attached to this message, described rather than inlined into
    /// `body` - see Attachment.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The sender's real protocol-level id (Matrix only - a full MXID like
    /// `@user:server`, as opposed to `from`'s display name, which can
    /// collide between users or be a locally-set nickname unrelated to
    /// their real identity). Needed to target moderation actions (redact-
    /// others/kick/ban/mute - see backend/matrix/moderation.rs) at the
    /// right user regardless of what display name they're currently
    /// showing.
    #[serde(rename = "senderId", skip_serializing_if = "Option::is_none")]
    pub sender_id: Option<String>,
    /// The colour this service says the sender's name should be.
    ///
    /// Kick gives everybody one and it is half of how a busy chat is read.
    /// A client that has none falls back to colouring the nick itself, which
    /// is what IRC has always needed - so this overrides that rather than
    /// replacing it.
    #[serde(rename = "senderColor", skip_serializing_if = "Option::is_none")]
    pub sender_color: Option<String>,
    /// What the sender has earned in this channel: moderator, subscriber,
    /// verified, and so on. Empty for services that have no such idea.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub badges: Vec<crate::backend::kick::api::Badge>,
    /// The sender's own formatted version of `body`, where the protocol
    /// carries one (Matrix's `formatted_body`). Restricted HTML, and still
    /// untrusted - a frontend must put it through the same sanitiser it
    /// uses for everything else rather than treating it as safe because it
    /// arrived structured. `body` stays the plain-text fallback, and is
    /// what search reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    /// Buttons and menus on the message, where the service has them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<Component>,
    /// Set once the service has taken this message down: it is still here, and
    /// this says it should be drawn as removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moderated: Option<Moderated>,
    /// How far one of the account's own messages has got, where the service says: "sent", "delivered" or "read".
    /// Only ever moves forward (see `Store::set_delivery`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

/// The order a message's delivery moves through; anything else is not a delivery state.
pub fn delivery_rank(state: &str) -> Option<u8> {
    match state {
        "sent" => Some(1),
        "delivered" => Some(2),
        "read" => Some(3),
        _ => None,
    }
}

pub fn buffer_id(account_id: &str, name: &str) -> String {
    format!("{account_id}|{name}")
}

/// A fresh, process-unique message id (daemon/nobilis/model.c's
/// nobilis_next_message_id: "<unix-ts>.<seq>").
pub fn next_message_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{ts}.{seq}")
}

/// "~"/"@"/"%"/"+"/"" by descending rank (daemon/nobilis/model.c's
/// nobilis_member_prefix).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemberRank {
    #[default]
    None,
    Voice,
    HalfOp,
    Op,
    Founder,
}

/// Whether this kind of line is the room reporting itself rather than
/// somebody speaking.
///
/// Somebody arrived, somebody left, the topic changed, a nick changed. Nobody
/// typed these and nobody can be addressed in one - which matters because
/// they are written *about* people and therefore contain their names. A quit
/// line says "Salastil has quit", and a client looking for your name in every
/// line will find it there.
///
/// Found the hard way: closing the client sends a QUIT, the server reports it
/// back in every channel, and every one of those became a notification and an
/// entry in the mentions inbox - a farewell from yourself, once per channel,
/// every time you shut the thing down.
///
/// A list of what to exclude rather than of what to include, deliberately:
/// the kinds that are neither speech nor membership - a subscription, a raid,
/// a moderator's action - are somebody doing something to somebody, and
/// whether those should carry a mention is a separate question from this one.
/// Left as they were.
pub fn is_room_event(kind: &str) -> bool {
    matches!(
        kind,
        "join"
            | "part"
            | "quit"
            | "nick"
            | "mode"
            | "topic"
            | "system"
            | "matrixJoin"
            | "matrixInvite"
            | "matrixKick"
            | "matrixQuit"
    )
}

/// Which service an account id belongs to.
///
/// Account ids are prefixed by their service - "matrix:@a:b", "kick:name" -
/// except IRC, whose ids are "nick@host" and predate the convention. That
/// exception is why this exists rather than each caller splitting on a colon.
pub fn service_of(account_id: &str) -> &'static str {
    match account_id.split_once(':').map(|(prefix, _)| prefix) {
        Some("matrix") => "matrix",
        Some("discord") => "discord",
        Some("kick") => "kick",
        Some("sneedchat") => "sneedchat",
        Some("steam") => "steam",
        Some("twitch") => "twitch",
        Some("telegram") => "telegram",
        Some("stoat") => "stoat",
        Some("fluxer") => "fluxer",
        Some("mattermost") => "mattermost",
        Some("googlechat") => "googlechat",
        Some("signal") => "signal",
        Some("xmpp") => "xmpp",
        Some("jabber") => "jabber",
        Some("slack") => "slack",
        _ => "irc",
    }
}

#[cfg(test)]
mod service_tests {
    use super::service_of;

    #[test]
    fn an_account_id_names_its_service() {
        assert_eq!(service_of("matrix:@a:example.org"), "matrix");
        assert_eq!(service_of("discord:167790743988076545"), "discord");
        assert_eq!(service_of("kick:someone"), "kick");
        assert_eq!(service_of("sneedchat:Ancient Pioneer"), "sneedchat");
        assert_eq!(service_of("steam:someone"), "steam");
        assert_eq!(service_of("telegram:1234567890"), "telegram", "it was read as IRC, the service with no prefix");
        // IRC is the one without a prefix, and a host with a port in it must
        // not be read as one.
        assert_eq!(service_of("Salastil@irc.libera.chat"), "irc");
        assert_eq!(service_of("Salastil@irc.example.net:6697"), "irc");
    }
}

impl MemberRank {
    pub fn prefix(self) -> &'static str {
        match self {
            MemberRank::Founder => "~",
            MemberRank::Op => "@",
            MemberRank::HalfOp => "%",
            MemberRank::Voice => "+",
            MemberRank::None => "",
        }
    }

    /// What the rank is called, for somewhere there is room to say it. None
    /// for an ordinary member, who has no rank to name.
    pub fn title(self) -> Option<&'static str> {
        match self {
            MemberRank::Founder => Some("Founder"),
            MemberRank::Op => Some("Operator"),
            MemberRank::HalfOp => Some("Half-operator"),
            MemberRank::Voice => Some("Voiced"),
            MemberRank::None => None,
        }
    }

    /// Whether this rank can act on other people. Voice is the right to
    /// speak in a moderated channel, not the right to moderate one.
    pub fn can_moderate(self) -> bool {
        matches!(self, MemberRank::Founder | MemberRank::Op | MemberRank::HalfOp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire contract is camelCase throughout, and a frontend reading the
    /// wrong key sees nothing rather than an error - a mismatch here is silent
    /// on both sides, so it gets a test rather than trust.
    #[test]
    fn attachment_serializes_with_camelcase_wire_names() {
        let a = Attachment {
            kind: "image".into(),
            mimetype: Some("image/png".into()),
            filename: Some("x.png".into()),
            size: Some(1),
            width: Some(2),
            height: Some(3),
            blurhash: Some("b".into()),
            path: Some("file:///x".into()),
            thumbnail_path: Some("file:///t".into()),
            url: Some("https://x".into()),
            duration_secs: Some(12.4),
            waveform: Some("AAAI".into()),
            voice: true,
            processing: false,
        };
        let v = serde_json::to_value(&a).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(keys.contains(&"thumbnailPath"), "got {keys:?}");
        // The voice-message pair, which is two words in Rust and one on the
        // wire - exactly the shape this test exists to catch.
        assert!(keys.contains(&"durationSecs"), "got {keys:?}");
        assert!(keys.contains(&"waveform"), "got {keys:?}");
        assert!(keys.contains(&"voice"), "got {keys:?}");
        assert!(!keys.iter().any(|k| k.contains('_')), "snake_case leaked: {keys:?}");
    }

    /// Absent fields are omitted rather than sent as null, so a frontend can
    /// treat presence as meaning "known".
    #[test]
    fn empty_attachment_fields_are_omitted() {
        let a = Attachment { kind: "file".into(), ..Default::default() };
        let v = serde_json::to_value(&a).unwrap();
        // `voice` included: false is the ordinary case for every attachment
        // there has ever been, and sending it on all of them would be a flag
        // on the wire that means nothing.
        assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["kind"]);
    }

    fn a_buffer() -> Buffer {
        Buffer {
            id: "acct|Guild/#general".into(),
            account_id: "acct".into(),
            kind: "channel".into(),
            name: "Guild/#general".into(),
            last_activity_ts: 0,
            avatar_url: None,
            category: None,
            position: 0,
            syncing: false,
            link: None,
            notice: None,
            encrypted: None,
            channel_modes: None,
            group_id: None,
            remote_id: None,
            notify: crate::notify::NotifyLevel::Default,
            notify_applied: None,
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
            channel_state: None,
            channel_state_error: None,
            prior_chat_end: None,
            autojoin: false,
            notify_live: false,
        }
    }

    /// The channel id a frontend matches `<#id>` against. Under the wrong key
    /// every channel link in every message silently renders as unknown, which
    /// is precisely the symptom this field exists to fix.
    #[test]
    fn a_buffers_channel_id_goes_out_as_remote_id() {
        let b = Buffer { remote_id: Some("1393001234568164748".into()), ..a_buffer() };
        let v = serde_json::to_value(&b).unwrap();
        assert_eq!(v["remoteId"], "1393001234568164748");
    }

    /// Only Discord channels have one. An IRC channel sending `remoteId: null`
    /// would have a frontend indexing null as a channel id.
    #[test]
    fn a_buffer_with_no_channel_id_omits_the_key() {
        let v = serde_json::to_value(a_buffer()).unwrap();
        assert!(!v.as_object().unwrap().contains_key("remoteId"));
    }
}

/// Whether a service has anything to make of a status.
///
/// Offered by what each can actually express, and not by what could be faked
/// out of something nearby: Discord has all four; Steam has online, away
/// (idle) and invisible; IRC has away and back, which
/// are idle and online; Matrix has
/// online and offline presence, so invisible is real and idle is not; Kick and
/// Sneedchat have no presence at all.
///
/// Do-not-disturb is online with moho's own desktop notifications silenced,
/// which every service can have, so it is offered everywhere. Only Discord has
/// a real state for it - which also keeps its phone notifications from being
/// pushed - and is sent it; for everything else the account stays online.
pub fn status_supported(account_id: &str, status: &str) -> bool {
    match status {
        "online" | "dnd" => true,
        "idle" => account_id.starts_with("discord:") || !(account_id.starts_with("matrix:") || account_id.starts_with("kick:") || account_id.starts_with("sneedchat:")),
        "invisible" => account_id.starts_with("discord:") || account_id.starts_with("matrix:") || account_id.starts_with("steam:") || account_id.starts_with("stoat:") || account_id.starts_with("fluxer:") || account_id.starts_with("mattermost:") || account_id.starts_with("telegram:") || account_id.starts_with("googlechat:"),
        // Stoat's own: only mentions reach the account.
        "focus" => account_id.starts_with("stoat:"),
        _ => false,
    }
}

#[cfg(test)]
mod status_tests {
    use super::status_supported;

    #[test]
    fn discord_has_all_of_them() {
        for s in ["online", "idle", "dnd", "invisible"] {
            assert!(status_supported("discord:1", s), "{s}");
        }
    }

    #[test]
    fn irc_has_away_and_back_and_no_invisible() {
        assert!(status_supported("me@irc.libera.chat", "idle"));
        assert!(status_supported("me@irc.libera.chat", "dnd"));
        assert!(!status_supported("me@irc.libera.chat", "invisible"));
    }

    #[test]
    fn matrix_has_offline_presence_and_no_idle() {
        assert!(status_supported("matrix:@me:poa.st", "invisible"));
        assert!(!status_supported("matrix:@me:poa.st", "idle"));
    }

    #[test]
    fn steam_has_online_idle_and_invisible() {
        assert!(status_supported("stoat:01ABC", "focus"));
        assert!(!status_supported("discord:1", "focus") && !status_supported("matrix:@me:poa.st", "focus"));
        for s in ["online", "idle", "invisible", "dnd"] {
            assert!(status_supported("steam:someone", s), "{s}");
        }
        assert!(!status_supported("steam:someone", "nonsense"));
    }

    #[test]
    fn kick_and_sneedchat_have_nothing_but_do_not_disturb_is_still_a_switch() {
        for account in ["kick:me", "sneedchat:me"] {
            assert!(status_supported(account, "online") && status_supported(account, "dnd"), "{account}");
            assert!(!status_supported(account, "idle") && !status_supported(account, "invisible"), "{account}");
        }
    }
}
