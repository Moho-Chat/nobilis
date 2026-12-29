use crate::model::Account;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// IRC account shape - mirrors daemon/nobilis/actions.h's ChatdAccountOptions
/// field-for-field (minus a couple of fields, like `autodetect_utf8`, that
/// have no meaningful Rust-side equivalent since this stack is UTF-8 only).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct IrcAccountConfig {
    pub nick: String,
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default = "default_true")]
    pub ssl: bool,
    #[serde(default)]
    pub sasl: bool,
    #[serde(default)]
    pub sasl_user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub realname: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub quit_message: Option<String>,
    /// Which SASL mechanism to use: `external`, `scram-sha-256` or `plain`.
    ///
    /// Absent means "the strongest this account is equipped for" - EXTERNAL if
    /// a certificate is configured, then SCRAM-SHA-256, then PLAIN. Naming one
    /// pins it, which is what somebody wants when a network advertises a
    /// mechanism it does not actually accept.
    #[serde(default)]
    pub sasl_mechanism: Option<String>,
    /// A TLS client certificate, for SASL EXTERNAL.
    ///
    /// The point of EXTERNAL is that no password is sent at all: the
    /// certificate already proving the connection also proves the account.
    #[serde(default)]
    pub sasl_cert_path: Option<String>,
    #[serde(default)]
    pub sasl_cert_pass: Option<String>,
    #[serde(default)]
    pub allow_plaintext_sasl: bool,
    /// Whether to reconnect when SASL returns mid-connection and the server
    /// will not take a login on the live connection. Off by default: it drops
    /// every channel for a moment, and most servers take the live login.
    #[serde(default)]
    pub reconnect_for_sasl: bool,
    #[serde(default)]
    pub autojoin: String,
    /// Nicks to watch for, comma-separated, in the order they were added.
    ///
    /// A property of the connection rather than of this window: which people
    /// you want to be told about is the same answer on every machine the
    /// account is used from, and the server is what is asked.
    #[serde(default)]
    pub notify: String,
    #[serde(default)]
    pub nickserv_password: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    /// Tunnel this connection through a SOCKS5 proxy - disabled by default.
    /// Unlike Sneedchat's embedded-Arti transport, the `irc` crate's proxy
    /// support only knows how to dial an *external* SOCKS5 proxy (see
    /// backend/irc/connect.rs's setup and net/tor.rs's doc comment on
    /// why an in-process Arti client can't be handed to it directly) - so
    /// this requires a real Tor daemon or Tor Browser already running and
    /// listening at `tor_proxy` (defaults to the standard system Tor port).
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: on top of `use_tor`, everything the window loads for
    /// this account's conversations goes through the route too - see
    /// Account::route_level.
    #[serde(default)]
    pub strict_route: bool,
    #[serde(default)]
    pub tor_proxy: Option<String>,
}

fn default_true() -> bool {
    true
}

impl IrcAccountConfig {
    pub fn account_id(&self) -> String {
        format!("{}@{}", self.nick, self.host)
    }
}

/// Discord account shape - unlike IRC/XMPP this has no user-chosen
/// identifier at creation time (see backend/discord/login.rs's QR remote-auth
/// flow): `user_id`/`username` are learned from Discord's own API only
/// after a successful login, and `token` is the raw user token that flow
/// produces (used as-is in the `Authorization` header - Discord user
/// tokens, unlike bot tokens, take no prefix).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DiscordAccountConfig {
    pub user_id: String,
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub token: String,
    /// Captured once at login from /users/@me's `avatar` hash (see
    /// backend/discord/login.rs's run_qr_login) - not refreshed on later
    /// reconnects, same precedent as `username` above.
    #[serde(default)]
    pub avatar_url: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5
    /// proxy set in the network settings. Off by default.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: on top of `use_tor`, everything the window loads for
    /// this account's conversations goes through the route too - see
    /// Account::route_level.
    #[serde(default)]
    pub strict_route: bool,
}

impl DiscordAccountConfig {
    pub fn account_id(&self) -> String {
        format!("discord:{}", self.user_id)
    }
}

/// One room an account stays in.
///
/// `id` is the room's uuid on Ephyra Chat (`chat_room_uuid`) and `name` its
/// slug ("fishtank"), which is what the room's buffer is called. Accounts made
/// for the old chat saved a small number as the id; it still reads, as text,
/// and is swapped for the uuid of the room with the same name the first time
/// the account connects (see backend/sneedchat/rooms.rs `adopt_uuids`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SneedChatRoom {
    #[serde(deserialize_with = "room_id_from_either")]
    pub id: String,
    pub name: String,
}

/// A room id as text, whether it was saved as text (a uuid) or as a number
/// (the old chat's room numbers).
fn room_id_from_either<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!("a room id is text or a number, not {other}"))),
    }
}

/// Sneedchat (SneedChat) account shape. Unlike Discord's token, the daemon
/// needs the raw username/password on hand indefinitely (not just an opaque
/// session token) because the XenForo session cookie this backend logs in
/// with can expire and has to be re-derived by logging in again - see
/// backend/sneedchat/auth.rs's `Session::refresh`.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SneedChatAccountConfig {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub totp_secret: Option<String>,
    #[serde(default = "default_sneedchat_host")]
    pub host: String,
    #[serde(default = "default_tor_mode")]
    pub tor_mode: String,
    /// Whether this account reaches the forum through Tor, at the onion
    /// address. Off by default: the forum is on the open internet at
    /// kiwifarms.st, and Tor is started only for an account that asks for
    /// it - an account that never does never costs a Tor bootstrap.
    ///
    /// Absent in accounts saved before this was a choice, which were all
    /// Tor; they read as off, and move to the open internet, like any new
    /// account does.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: on top of `use_tor`, everything the window loads for
    /// this account's conversations goes through the route too - see
    /// Account::route_level.
    #[serde(default)]
    pub strict_route: bool,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub rooms: Vec<SneedChatRoom>,
    /// Whether the room list is somebody's choice yet. Until it is, the
    /// account's first connection opens one room as a courtesy (see
    /// `open_first_room`); after it, an empty list means no rooms open.
    #[serde(default)]
    pub rooms_chosen: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub user_id: Option<u32>,
    /// A session obtained by signing in somewhere else - a browser window,
    /// where a person answered the site's CAPTCHA themselves.
    ///
    /// Kept because the forum's login form now carries a verification widget
    /// that a headless client cannot answer, so the password below no longer
    /// gets anybody in on its own. These cookies are what the daemon presents
    /// instead; they are exactly as sensitive as the password and live in the
    /// same file for the same reason.
    #[serde(default)]
    pub cookies: std::collections::BTreeMap<String, String>,
}

fn default_sneedchat_host() -> String {
    crate::backend::sneedchat::DEFAULT_ONION.to_string()
}

fn default_tor_mode() -> String {
    "embedded".to_string()
}

impl SneedChatAccountConfig {
    /// The forum's address as this account reaches it: the onion address
    /// through Tor, and kiwifarms.st without it.
    ///
    /// `host` is what was stored, which for every account made so far is the
    /// onion address - so without Tor an onion host means its counterpart on
    /// the open internet, and anything else is used as it is.
    pub fn site_host(&self) -> String {
        let onion = self.host.ends_with(".onion");
        match (self.use_tor, onion) {
            (false, true) => crate::backend::sneedchat::KIWIFARMS_CLEARNET_HOST.to_string(),
            (true, false) if self.host == crate::backend::sneedchat::KIWIFARMS_CLEARNET_HOST => crate::backend::sneedchat::DEFAULT_ONION.to_string(),
            _ => self.host.clone(),
        }
    }

    pub fn account_id(&self) -> String {
        format!("sneedchat:{}", self.username)
    }
}

/// Matrix account shape. Unlike Discord's token (opaque, never expires
/// until revoked) the daemon keeps the raw password on hand too, for
/// unattended re-login if `access_token` is ever rejected (expired session,
/// or a fresh daemon that never got to call /login yet). `device_id` MUST
/// be threaded back through every re-login - see backend/matrix/auth.rs's
/// module doc for why a fresh one silently orphans all E2EE state.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MatrixAccountConfig {
    pub homeserver_url: String,
    pub user_id: String,
    pub password: String,
    pub access_token: String,
    pub device_id: String,
    /// What to get a fresh access token with, for an account signed in
    /// through an OAuth provider rather than with a password.
    ///
    /// Those access tokens expire - in minutes, on matrix.org - and there is
    /// no password here to sign in again with, so without this an account
    /// signed in by code works until its first expiry and then never again.
    #[serde(default)]
    pub oauth_refresh_token: String,
    /// Which client the refresh token was issued to. A refresh is bound to
    /// it, so a freshly registered client id will not do.
    #[serde(default)]
    pub oauth_client_id: String,
    /// Last successful `/sync` cursor - throttled-persisted (see
    /// Runtime::maybe_persist_matrix_next_batch) rather than on every
    /// sync response, since resuming from a slightly stale cursor after an
    /// unclean restart just replays a few already-seen events (harmless -
    /// the same class of tolerance message-id dedup already needs), while
    /// persisting on every sync would mean a full accounts.toml rewrite
    /// every few seconds on a busy account.
    #[serde(default)]
    pub next_batch: Option<String>,
    /// Which sync the stored `next_batch` belongs to.
    ///
    /// The two are different streams with differently shaped tokens, so a
    /// homeserver that has switched since last time must not be handed the
    /// other kind's token - it would be rejected, and the reconnect loop would
    /// spend its life being rejected. Remembered rather than inferred because
    /// nothing about a token says which stream it came from.
    #[serde(default)]
    pub used_sliding_sync: bool,
    /// Whether to use sliding sync where the homeserver offers it.
    ///
    /// Off by default, and deliberately. Sliding sync replaces the whole of
    /// how this account talks to its server, and it is a change that cannot be
    /// half-made: if the translation in sliding.rs is wrong about something,
    /// the account does not sync at all. Defaulting it on would have switched
    /// every account on a homeserver that advertises the flag - matrix.org
    /// among them - on the strength of unit tests against a response this
    /// daemon wrote itself.
    ///
    /// So it is a switch somebody turns on, having been told what it does,
    /// and turns off again if their account goes quiet.
    #[serde(default)]
    pub prefer_sliding_sync: bool,
    /// Whether this account keeps a dehydrated device - see
    /// backend/matrix/dehydration.rs.
    ///
    /// Only the flag. The key that opens it lives in the account's secret
    /// storage on the server and is cached by the crypto store, never here:
    /// writing the recovery code into a config file would put the key to the
    /// whole safe on disk to save typing it once.
    #[serde(default)]
    pub dehydration_enabled: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    /// A media server to hold calls on, where the homeserver names none.
    ///
    /// A Matrix room call runs either between the people in it or through an
    /// SFU, and which one is a property of the homeserver: a server set up for
    /// calls publishes `org.matrix.msc4143.rtc_foci` in its `.well-known`.
    /// Plenty do not, so this is the same manual fallback Element carries -
    /// name a LiveKit JWT service here and calls go through it.
    #[serde(default)]
    pub rtc_focus_url: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5
    /// proxy set in the network settings. Off by default.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: on top of `use_tor`, everything the window loads for
    /// this account's conversations goes through the route too - see
    /// Account::route_level.
    #[serde(default)]
    pub strict_route: bool,
}

impl MatrixAccountConfig {
    pub fn account_id(&self) -> String {
        format!("matrix:{}", self.user_id)
    }
}

/// Kick account shape.
///
/// The token is optional, which is the unusual part and is deliberate: Kick's
/// chat is public, so an account with no credential is a working reader of
/// every channel it is pointed at. Signing in adds sending and the
/// subscription check, and nothing else - see backend/kick's module doc.
///
/// `channels` holds handles (the part after kick.com/), not ids. A streamer's
/// numeric ids are Kick's business and are looked up fresh on every connect;
/// the handle is what somebody typed and what they would recognise if they
/// ever opened this file.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct KickAccountConfig {
    /// Who this is on Kick, or a placeholder for a signed-out reader.
    pub username: String,
    /// What to call this account here. Local: Kick is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub channels: Vec<String>,
    /// Channels this account connects to on startup and keeps connected even
    /// when no window is showing them. Empty by default so existing profiles
    /// come up with autojoin off for every channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub autojoin_channels: Vec<String>,
    /// Channels this account notifies about when they transition from off to live.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_live_channels: Vec<String>,
    /// Whether this account's follows have been read into `channels` yet.
    ///
    /// Once, not on every connect, and that is the whole point of the flag: a
    /// follow list seeded repeatedly would undo closing a channel, which is
    /// the one thing closing it is supposed to mean. After the first sync the
    /// list belongs to whoever is using it.
    #[serde(default)]
    pub followed_synced: bool,
    /// Whether this account's connections go through Tor or the SOCKS5
    /// proxy set in the network settings. Off by default.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: on top of `use_tor`, everything the window loads for
    /// this account's conversations goes through the route too - see
    /// Account::route_level.
    #[serde(default)]
    pub strict_route: bool,
}

impl KickAccountConfig {
    pub fn account_id(&self) -> String {
        format!("kick:{}", self.username)
    }
}

/// A Steam account.
///
/// What is kept is a **refresh token**, never the password: the password is
/// held for the length of the sign-in (see backend/steam/auth.rs) and then
/// forgotten, and the token is what signs this account in from then on. It is
/// revoked from Steam's own list of signed-in devices, and signing in again
/// replaces it.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SteamAccountConfig {
    /// The name the account signs in with. Lower-case: Steam does not tell
    /// "Someone" and "someone" apart, and neither can the id built from it.
    pub username: String,
    /// The 64-bit id Steam gave the account on sign-in.
    #[serde(default)]
    pub steamid: u64,
    /// What to call this account here. Local: Steam is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub refresh_token: String,
    /// Steam's note that this machine was approved, sent with the next
    /// sign-in so Steam Guard does not ask for a code every time.
    #[serde(default)]
    pub guard_data: Option<String>,
    /// Which kind of session this account signed in as. Unused now: moho signs in as a desktop client of its own
    /// (see backend/steam/auth.rs); kept so files written when it was chosen read the same.
    #[serde(default)]
    pub session: String,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy
    /// set in the network settings. Off by default.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's
    /// conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

impl SteamAccountConfig {
    pub fn account_id(&self) -> String {
        format!("steam:{}", self.username)
    }
}

/// A Twitch account: a signed-in person, or an anonymous reader.
///
/// What is kept is the pair of tokens the device flow handed back (see
/// backend/twitch/auth.rs), never a password - Twitch's sign-in happens on
/// twitch.tv, in the person's own browser, and moho only ever sees the result.
/// The access token lasts four hours and is renewed with the refresh token,
/// which Twitch lets go of after thirty days unused.
///
/// An anonymous reader has neither and reads every channel, as a signed-out
/// Kick account does; sending needs the sign-in.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TwitchAccountConfig {
    /// The login, lower-case: Twitch does not tell "Someone" and "someone"
    /// apart, and neither can the id built from it. Empty when anonymous.
    #[serde(default)]
    pub login: String,
    /// Twitch's own number for the account, which is what its API is keyed by
    /// and which survives the login being renamed.
    #[serde(default)]
    pub user_id: String,
    /// What to call this account here. Local: Twitch is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// When the access token stops working, in Unix seconds.
    #[serde(default)]
    pub expires_at: i64,
    /// What the person agreed to when they signed in.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The channels this account has open, by login, so they come back.
    #[serde(default)]
    pub channels: Vec<String>,
    /// Channels this account connects to on startup and keeps connected even
    /// when no window is showing them. Empty by default so existing profiles
    /// come up with autojoin off for every channel.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub autojoin_channels: Vec<String>,
    /// Channels this account notifies about when they transition from off to live.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_live_channels: Vec<String>,
    /// The `auth-token` of a twitch.tv session this person signed in to for
    /// video, if they did. A credential of the same standing as the tokens
    /// above and kept the same way; it is what makes their Turbo or their
    /// subscriptions count when a stream is played (see backend/twitch/playback.rs).
    #[serde(default)]
    pub web_token: String,
    /// Whether the channels this account follows have been opened already. Once, at first connection: a list
    /// read again every time would put back every channel the person had closed.
    #[serde(default)]
    pub followed_synced: bool,
    /// An account with no sign-in, which reads and does not send.
    #[serde(default)]
    pub anonymous: bool,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy
    /// set in the network settings. Off by default.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's
    /// conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

/// The id of the one anonymous Twitch account. A `~` cannot be in a Twitch
/// login, so no signed-in account can ever have it.
pub const TWITCH_ANONYMOUS_ID: &str = "twitch:~anonymous";

impl TwitchAccountConfig {
    pub fn account_id(&self) -> String {
        if self.anonymous {
            TWITCH_ANONYMOUS_ID.to_string()
        } else {
            format!("twitch:{}", self.login)
        }
    }

    /// Whether there is a sign-in behind this account: what "signed in" means
    /// for one that never keeps a password.
    pub fn is_signed_in(&self) -> bool {
        !self.anonymous && !self.access_token.is_empty()
    }
}

/// A Telegram account: a phone number's, signed in over MTProto (see backend/telegram).
///
/// Telegram gives the owner of a phone number one `api_id` and `api_hash`, and a client sends them with every
/// connection. Moho carries none of its own: the ones the person typed into the sign-in form are kept here, with
/// the account, and are as private as the session is. The session itself (the authorization key Telegram issued,
/// and what a client caches to catch up on updates) is large and changes often, so it is a file of its own in the
/// daemon's data directory (see backend/telegram/session.rs), not a field of this one.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TelegramAccountConfig {
    #[serde(default)]
    pub api_id: i32,
    #[serde(default)]
    pub api_hash: String,
    /// The number the account was signed in with, in international form (`+15551234567`).
    #[serde(default)]
    pub phone: String,
    /// Telegram's number for the account, which survives the number or the name being changed. The account's id here
    /// is built from it.
    #[serde(default)]
    pub user_id: i64,
    /// The `@name`, if the account has one. Telegram's, not ours.
    #[serde(default)]
    pub username: Option<String>,
    /// The account's own name in Telegram (first and last), for the sidebar.
    #[serde(default)]
    pub name: String,
    /// What to call this account here. Local: Telegram is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

impl TelegramAccountConfig {
    pub fn account_id(&self) -> String {
        format!("telegram:{}", self.user_id)
    }

    /// Whether there is a sign-in behind this account: one that has been through is what has an id.
    pub fn is_signed_in(&self) -> bool {
        self.user_id != 0 && self.api_id != 0 && !self.api_hash.is_empty()
    }
}

/// A Stoat account (formerly Revolt): a chat service shaped like Discord, signed in with an email and password (and a
/// second factor if the account has one) or a pasted session token. Stoat can be hosted by anyone, so the account names
/// its instance as a Matrix account names its homeserver; the default is the official one (see backend/stoat).
///
/// The session token is what the account is, and is as private as a Discord token is: it is kept here, never logged and
/// never put in an address.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct StoatAccountConfig {
    /// The instance's API address, without a trailing slash (`https://api.stoat.chat`).
    #[serde(default)]
    pub instance: String,
    /// Stoat's id for the account, which survives a change of name. The account's id here is built from it.
    #[serde(default)]
    pub user_id: String,
    /// The `username` (with its `#0000` discriminator where it has one), for the sidebar.
    #[serde(default)]
    pub username: String,
    /// The session token, sent as `X-Session-Token`.
    #[serde(default)]
    pub token: String,
    /// The session's own id, so it can be ended at Stoat when the account is removed. Empty for a pasted token.
    #[serde(default)]
    pub session_id: String,
    /// What to call this account here. Local: Stoat is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

impl StoatAccountConfig {
    pub fn account_id(&self) -> String {
        format!("stoat:{}", self.user_id)
    }

    /// Whether there is a sign-in behind this account.
    pub fn is_signed_in(&self) -> bool {
        !self.user_id.is_empty() && !self.token.is_empty()
    }
}

/// A Fluxer account: a chat service shaped like Discord, open source and self-hostable (see backend/fluxer and issue #57).
/// The account names its instance by its origin, and every address is read from the instance's own
/// `/.well-known/fluxer`, as Fluxer asks of a client; the default is the official one.
///
/// The session token is what the account is, and is as private as a Discord token: kept here, never logged and never
/// put in an address.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct FluxerAccountConfig {
    /// The instance's origin, without a trailing slash (`https://fluxer.com`).
    #[serde(default)]
    pub instance: String,
    /// Fluxer's id for the account (a snowflake), which survives a change of name. The account's id here is built from it.
    #[serde(default)]
    pub user_id: String,
    /// The `username` (with its `#0000` discriminator where it has one), for the sidebar.
    #[serde(default)]
    pub username: String,
    /// The session token, sent as `Authorization`.
    #[serde(default)]
    pub token: String,
    /// Whether moho made this session (a password or a code from another app), so it is ended at Fluxer when the
    /// account is removed. A pasted token belongs to another of the person's apps, which ending it would sign out.
    #[serde(default)]
    pub made_here: bool,
    /// What to call this account here. Local: Fluxer is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

impl FluxerAccountConfig {
    pub fn account_id(&self) -> String {
        format!("fluxer:{}", self.user_id)
    }

    /// Whether there is a sign-in behind this account.
    pub fn is_signed_in(&self) -> bool {
        !self.user_id.is_empty() && !self.token.is_empty()
    }
}

/// A Mattermost account: a person on a team chat server anybody can host (see backend/mattermost and issue #25). The
/// account names its server by its address; one server holds many teams, and they are all this one account.
///
/// The token is what the account is - a session the server issued to a password or a single sign-on here, or a personal
/// access token the person pasted - and is as private as a Discord token: kept here, never logged and never put in an
/// address.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct MattermostAccountConfig {
    /// The server's address, without a trailing slash (`https://chat.example.org`).
    #[serde(default)]
    pub server: String,
    /// The server's id for the person, which survives a change of name. The account's id here is built from it.
    #[serde(default)]
    pub user_id: String,
    /// The `username`, for the sidebar.
    #[serde(default)]
    pub username: String,
    /// The session or access token, sent as `Authorization: Bearer`.
    #[serde(default)]
    pub token: String,
    /// Whether moho made this session (a password, or the sign-in page), so it is ended at the server when the account
    /// is removed. A personal access token belongs to the person's other uses of it and is left alone.
    #[serde(default)]
    pub made_here: bool,
    /// How the account signed in: `password`, `token` or `sso`.
    #[serde(default)]
    pub method: String,
    /// The id of the session moho made (a password or the sign-in page), by which it is known in the account's list.
    #[serde(default)]
    pub session_id: String,
    /// What to call this account here. Local: the server is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

impl MattermostAccountConfig {
    pub fn account_id(&self) -> String {
        crate::backend::mattermost::account_id(&self.server, &self.user_id)
    }

    /// Whether there is a sign-in behind this account.
    pub fn is_signed_in(&self) -> bool {
        !self.user_id.is_empty() && !self.token.is_empty()
    }
}

/// A Rocket.Chat account: self-hostable team chat speaking REST API v1 + Meteor DDP WebSocket
/// with optional pure-Rust E2EE (issue #31).
/// Account ID format: `rocketchat:<server_host>:<user_id>`.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RocketChatAccountConfig {
    /// Normalized server origin without trailing slash (e.g. `https://open.rocket.chat`).
    #[serde(default)]
    pub server_url: String,
    /// Lowercase `host[:port]` extracted from `server_url`, used in `account_id()`.
    #[serde(default)]
    pub server_host: String,
    /// Rocket.Chat user `_id`.
    #[serde(default)]
    pub user_id: String,
    /// Rocket.Chat `username`.
    #[serde(default)]
    pub username: String,
    /// `X-Auth-Token` stored in `0600` `accounts.toml`. Never logged.
    #[serde(default)]
    pub auth_token: String,
    /// Optional E2EE passphrase stored locally in `0600` `accounts.toml` for auto-unlock. Never logged.
    #[serde(default)]
    pub e2ee_passphrase: Option<String>,
    /// Whether moho created this session (so `POST /api/v1/logout` is called on remove).
    #[serde(default)]
    pub made_here: bool,
    /// Local display name override.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Default presence status applied on connect (`online`, `away`, `busy`, `offline`).
    #[serde(default)]
    pub default_status: Option<String>,
    /// Optional Omnichannel / Livechat toggle for `livechat-agent` accounts.
    #[serde(default)]
    pub omnichannel_enabled: bool,
    /// Route traffic through Tor or configured SOCKS5 proxy.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing for all media/links in this account's conversations.
    #[serde(default)]
    pub strict_route: bool,
}

impl RocketChatAccountConfig {
    pub fn account_id(&self) -> String {
        let host = if self.server_host.is_empty() {
            crate::backend::rocketchat::server_host(&self.server_url).unwrap_or_else(|_| "unknown".to_string())
        } else {
            self.server_host.clone()
        };
        format!("rocketchat:{host}:{}", self.user_id)
    }

    pub fn is_signed_in(&self) -> bool {
        !self.user_id.is_empty() && !self.auth_token.is_empty()
    }
}

/// A Google Chat account: a consumer Gmail or Google Workspace sign-in, made in a browser window on Google's own pages
/// (see backend/googlechat and Gitea issue #30). Google offers third-party clients no OAuth for Chat, so the account
/// is the session that sign-in left - its cookies, which are as private as a password and a second factor together:
/// kept here, never logged, never put in an address.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct GoogleChatAccountConfig {
    /// Google's numeric id for the person (the "gaia" id). The account's id here is built from it.
    #[serde(default)]
    pub user_id: String,
    /// The account's email address, for the sidebar.
    #[serde(default)]
    pub email: String,
    /// The person's name as Google has it.
    #[serde(default)]
    pub name: String,
    /// The session: every cookie Google set for chat.google.com, by name. Rotated values are saved as they come.
    #[serde(default)]
    pub cookies: std::collections::BTreeMap<String, String>,
    /// The sign-in window's user agent, which the daemon's requests carry so the session sees one browser.
    #[serde(default)]
    pub user_agent: String,
    /// What to call this account here. Local: Google is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
}

impl GoogleChatAccountConfig {
    pub fn account_id(&self) -> String {
        crate::backend::googlechat::account_id(&self.user_id)
    }

    pub fn is_signed_in(&self) -> bool {
        !self.user_id.is_empty() && self.cookies.contains_key("SID")
    }
}

/// A Slack account: a person in one workspace (see backend/slack and Gitea issue #24). The account is a session: either
/// the one Slack's own sign-in page gave a browser window here (an `xoxc-` token, good only beside the browser's `d`
/// cookie), or a user token (`xoxp-`) the person made for an app of their own and pasted. Both are as private as a
/// password: kept here (this file is the owner's only), never logged, never put in an address. The debug print of this
/// record leaves them out.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct SlackAccountConfig {
    /// The workspace's id (`T...`). With the user's, the account's id here.
    #[serde(default)]
    pub team_id: String,
    /// The person's id in the workspace (`U...` or `W...`).
    #[serde(default)]
    pub user_id: String,
    /// The workspace's address (`https://acme.slack.com`), where its Web API is asked.
    #[serde(default)]
    pub url: String,
    /// The workspace's name, for the sidebar.
    #[serde(default)]
    pub team_name: String,
    /// The Enterprise Grid organisation the workspace belongs to, where it does.
    #[serde(default)]
    pub enterprise_id: String,
    /// The person's handle in the workspace.
    #[serde(default)]
    pub username: String,
    /// The session's token: `xoxc-` (a browser's) or `xoxp-` (a user token).
    #[serde(default)]
    pub token: String,
    /// The browser's `d` cookie (and `d-s`), which an `xoxc-` token needs beside it. Empty for a user token.
    #[serde(default)]
    pub cookie: String,
    /// The Slack app's own token (`xapp-`), which a user token needs beside it: Slack gives the live connection of an
    /// app made today to the app (Socket Mode), not to the person. Empty for a browser session.
    #[serde(default)]
    pub app_token: String,
    /// The sign-in's other cookies, by which Slack knows the email confirmed there and lists its workspaces
    /// (backend/slack/workspaces.rs). As private as the session.
    #[serde(default)]
    pub jar: String,
    /// Slack has listed this workspace among its person's, so its absence means something.
    #[serde(default)]
    pub listed: bool,
    /// Workspaces of the same sign-in the person removed here.
    #[serde(default)]
    pub left_out: Vec<String>,
    /// How the account signed in: `browser` or `token`. A browser session was made here and is signed out at Slack when
    /// the person asks; a pasted token belongs to their app and is left alone.
    #[serde(default)]
    pub method: String,
    /// What to call this account here. Local: Slack is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
    /// Whether a message sent with a link asks Slack to show the link's preview (Slack's own default is to).
    #[serde(default = "default_true")]
    pub unfurl: bool,
    /// How long moho's Do not disturb pauses Slack's notifications for, in minutes (0: a day).
    #[serde(default)]
    pub dnd_minutes: i64,
}

impl std::fmt::Debug for SlackAccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackAccountConfig")
            .field("team_id", &self.team_id)
            .field("user_id", &self.user_id)
            .field("url", &self.url)
            .field("method", &self.method)
            .field("token", &crate::backend::slack::api::redact(&self.token))
            .field("cookie", &if self.cookie.is_empty() { "none" } else { "[redacted]" })
            .field("app_token", &if self.app_token.is_empty() { "none" } else { "[redacted]" })
            .field("use_tor", &self.use_tor)
            .finish()
    }
}

impl SlackAccountConfig {
    pub fn account_id(&self) -> String {
        crate::backend::slack::account_id(&self.team_id, &self.user_id)
    }

    /// Whether there is a sign-in behind this account.
    pub fn is_signed_in(&self) -> bool {
        !self.user_id.is_empty() && !self.token.is_empty()
    }

    /// The session's secrets, for the Web API client.
    pub fn session(&self) -> crate::backend::slack::api::Session {
        crate::backend::slack::api::Session { token: self.token.clone(), cookie: self.cookie.clone() }
    }
}

/// An XMPP account: a JID on a server the account names (XMPP has no operator, so every account is "self-hosted" in
/// the way a Matrix account is), signed in with a password. The password is as private as a Discord token is: kept
/// here, never logged, never put in an address. See backend/xmpp and Gitea issue #23.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct XmppAccountConfig {
    /// The bare JID (`user@domain`), in the normalised form the rest of the daemon uses (lower case, no resource).
    #[serde(default)]
    pub jid: String,
    #[serde(default)]
    pub password: String,
    /// The resource this client binds, made once and kept: a new one on every start would leave a ghost in every
    /// contact's list and a pile of dead OMEMO devices.
    #[serde(default)]
    pub resource: String,
    /// Where to connect when the domain's DNS does not say (an empty host means: ask DNS, as RFC 6120 does).
    #[serde(default)]
    pub host: String,
    /// 0 means the port DNS or the mode names (5222 for STARTTLS, 5223 for direct TLS).
    #[serde(default)]
    pub port: u16,
    /// `starttls` (the default, and what every server speaks) or `direct` (XEP-0368: TLS from the first byte).
    #[serde(default)]
    pub security: String,
    /// Certificates (PEM) this account trusts beside the system's: the private CA of a server that has one.
    #[serde(default)]
    pub ca_pem: String,
    /// The SHA-256 of one certificate (hex) this account trusts whatever signed it: a server with a self-signed
    /// certificate, accepted once by the person after being shown it.
    #[serde(default)]
    pub pin_sha256: String,
    /// What to call this account here. Local: the server is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub use_tor: bool,
    #[serde(default)]
    pub strict_route: bool,
    /// The id this client gives the server for itself when signing in (XEP-0388's user agent): a random UUID, made once and
    /// kept, so the server can give the same device the same resource and tie a sign-in token (FAST) to it.
    #[serde(default)]
    pub user_agent_id: String,
    /// A sign-in token the server gave (FAST, XEP-0484), the mechanism it is for, and when it expires (as the server wrote
    /// it). As secret as the password; dropped when the password changes or the server refuses it.
    #[serde(default)]
    pub fast_token: String,
    #[serde(default)]
    pub fast_mechanism: String,
    #[serde(default)]
    pub fast_expiry: String,
    /// The strongest kind of sign-in this account has had (`scram`, or empty): a server that later offers only PLAIN is
    /// refused rather than sent the password. Cleared with a new password.
    #[serde(default)]
    pub sasl_floor: String,
    /// When the account last signed in (RFC 3339), for the account's card.
    #[serde(default)]
    pub last_connected: String,
    /// How it last signed in, in words for the card (`SCRAM-SHA-512-PLUS over SASL2, with a FAST token`).
    #[serde(default)]
    pub last_mechanism: String,
    /// What the pinned certificate was (subject, issuer, validity, names), kept when it is pinned so that a certificate that
    /// later stops matching can be told apart from it in words.
    #[serde(default)]
    pub pin_info: String,
    /// A client certificate and its private key (PEM), for a server that signs people in by certificate (SASL EXTERNAL).
    #[serde(default)]
    pub client_cert_pem: String,
    /// No account at all: the server lets anybody in (SASL ANONYMOUS) and gives an address for the session. `jid` is the
    /// domain alone.
    #[serde(default)]
    pub anonymous: bool,
}

impl XmppAccountConfig {
    pub fn account_id(&self) -> String {
        format!("xmpp:{}", self.jid)
    }

    /// Whether there is a sign-in behind this account: a password, a client certificate, or none needed.
    pub fn is_signed_in(&self) -> bool {
        !self.jid.is_empty() && (!self.password.is_empty() || !self.client_cert_pem.trim().is_empty() || self.anonymous)
    }
}

/// A Signal account, linked to as a secondary device the way Signal Desktop is: the person scans a code shown here
/// with Signal on their phone. Moho never registers a number and never answers a captcha (see backend/signal).
///
/// What the account is - the identity keys, the sessions with every correspondent, the profile key - is large, secret
/// and changes with every message, so it is a file of its own in the daemon's data directory (backend/signal/store),
/// not a field of this record. What is here is what the sidebar and the connection need to find it.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SignalAccountConfig {
    /// Signal's id for the account (the ACI, a UUID). It never changes with the number, and the account's id here is
    /// built from it.
    #[serde(default)]
    pub aci: String,
    /// The id Signal keeps for the account's number (the PNI). Only kept so the account can be recognised.
    #[serde(default)]
    pub pni: String,
    /// The number the account was made with, in international form. Shown masked; this file is private to the owner.
    #[serde(default)]
    pub number: String,
    /// This device's number among the account's devices (the phone is 1).
    #[serde(default)]
    pub device_id: u32,
    /// The name the phone's list of linked devices shows for this one.
    #[serde(default)]
    pub device_name: String,
    /// What to call this account here. Local: Signal is never told about it.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Whether this account's connections go through Tor or the SOCKS5 proxy set in the network settings.
    #[serde(default)]
    pub use_tor: bool,
    /// Strict routing: everything the window loads for this account's conversations goes through the route too.
    #[serde(default)]
    pub strict_route: bool,
    /// When this device last held a connection to Signal (seconds since the epoch), `0` for never. Signal unlinks a
    /// device it has not heard from for about thirty days, which is worth saying when that is what happened.
    #[serde(default)]
    pub last_connected: i64,
}

impl SignalAccountConfig {
    pub fn account_id(&self) -> String {
        format!("signal:{}", self.aci)
    }

    /// Whether there is a link behind this account: one that has been through is what has an id.
    pub fn is_signed_in(&self) -> bool {
        !self.aci.is_empty() && self.device_id != 0
    }

    /// The number with all but its first three and last two digits hidden (`+15••••••67`), for the sidebar and the
    /// log: an account is recognised by it without it being read out.
    pub fn masked_number(&self) -> String {
        mask_number(&self.number)
    }
}

/// See `SignalAccountConfig::masked_number`. Anything too short to hide part of is hidden entirely.
pub fn mask_number(number: &str) -> String {
    let chars: Vec<char> = number.chars().collect();
    if chars.len() < 8 {
        return if chars.is_empty() { String::new() } else { "•".repeat(chars.len()) };
    }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}{}{tail}", "•".repeat(chars.len() - 5))
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct AccountsFile {
    #[serde(default, rename = "account")]
    irc: Vec<IrcAccountConfig>,
    #[serde(default, rename = "discord_account")]
    discord: Vec<DiscordAccountConfig>,
    // Accepts the old spelling as well, because it is written into every
    // existing accounts.toml. Sockchat was an implementation of this protocol
    // that this backend was written by studying; the chat itself is Sneedchat,
    // and calling it by the other name was a mistake that outlived its reason.
    #[serde(default, rename = "sneedchat_account", alias = "sockchat_account")]
    sneedchat: Vec<SneedChatAccountConfig>,
    #[serde(default, rename = "matrix_account")]
    matrix: Vec<MatrixAccountConfig>,
    #[serde(default, rename = "kick_account")]
    kick: Vec<KickAccountConfig>,
    #[serde(default, rename = "steam_account")]
    steam: Vec<SteamAccountConfig>,
    #[serde(default, rename = "twitch_account")]
    twitch: Vec<TwitchAccountConfig>,
    #[serde(default, rename = "telegram_account")]
    telegram: Vec<TelegramAccountConfig>,
    #[serde(default, rename = "stoat_account")]
    stoat: Vec<StoatAccountConfig>,
    #[serde(default, rename = "fluxer_account")]
    fluxer: Vec<FluxerAccountConfig>,
    #[serde(default, rename = "mattermost_account")]
    mattermost: Vec<MattermostAccountConfig>,
    #[serde(default, rename = "signal_account")]
    signal: Vec<SignalAccountConfig>,
    #[serde(default, rename = "xmpp_account")]
    xmpp: Vec<XmppAccountConfig>,
    #[serde(default, rename = "rocketchat_account")]
    rocketchat: Vec<RocketChatAccountConfig>,
    #[serde(default, rename = "googlechat_account")]
    googlechat: Vec<GoogleChatAccountConfig>,
    #[serde(default, rename = "slack_account")]
    slack: Vec<SlackAccountConfig>,
    /// Account ids the user explicitly disconnected, so they stay disconnected
    /// across restarts until reconnected.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    disconnected: Vec<String>,
    /// Whether every Kick channel connects automatically on startup instead of on demand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    kick_autojoin_all: bool,
    /// Whether every Twitch channel connects automatically on startup instead of on demand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    twitch_autojoin_all: bool,
}

/// Account/credential persistence at ~/.config/nobilis/accounts.toml,
/// replacing libpurple's accounts.xml. Each protocol gets its own variant
/// (see project plan) rather than a shared flat struct - IRC and Discord
/// so far.
pub struct AccountStore {
    path: PathBuf,
    irc: Mutex<HashMap<String, IrcAccountConfig>>,
    discord: Mutex<HashMap<String, DiscordAccountConfig>>,
    sneedchat: Mutex<HashMap<String, SneedChatAccountConfig>>,
    matrix: Mutex<HashMap<String, MatrixAccountConfig>>,
    kick: Mutex<HashMap<String, KickAccountConfig>>,
    /// Read by `persist` itself rather than handed to it, so the methods that
    /// predate Steam did not each need a sixth argument. Anything that
    /// changes this map must let go of its lock before it calls `persist`.
    steam: Mutex<HashMap<String, SteamAccountConfig>>,
    /// Read by `persist` the same way, for the same reason.
    twitch: Mutex<HashMap<String, TwitchAccountConfig>>,
    /// And this one.
    telegram: Mutex<HashMap<String, TelegramAccountConfig>>,
    /// And this one.
    signal: Mutex<HashMap<String, SignalAccountConfig>>,
    /// And this one.
    stoat: Mutex<HashMap<String, StoatAccountConfig>>,
    /// And this one.
    fluxer: Mutex<HashMap<String, FluxerAccountConfig>>,
    /// And this one.
    mattermost: Mutex<HashMap<String, MattermostAccountConfig>>,
    /// And this one.
    xmpp: Mutex<HashMap<String, XmppAccountConfig>>,
    /// And this one.
    rocketchat: Mutex<HashMap<String, RocketChatAccountConfig>>,
    /// And this one.
    googlechat: Mutex<HashMap<String, GoogleChatAccountConfig>>,
    /// And this one.
    slack: Mutex<HashMap<String, SlackAccountConfig>>,
    /// Account ids the user explicitly disconnected.
    disconnected: Mutex<std::collections::BTreeSet<String>>,
    /// Per-service autojoin-all flags for Kick and Twitch (both off by default).
    channel_prefs: Mutex<ChannelPrefs>,
}

/// Daemon-wide on-demand channel settings shared across every frontend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelPrefs {
    pub kick_autojoin_all: bool,
    pub twitch_autojoin_all: bool,
}

impl AccountStore {
    /// Where the file is, for a test that reads it back.
    #[cfg(test)]
    pub fn path_for_tests(&self) -> &std::path::Path {
        &self.path
    }

    pub fn open(path: PathBuf) -> Result<Self> {
        let (irc, discord, sneedchat, matrix, kick, steam, twitch, telegram, stoat, xmpp, signal, fluxer, mattermost, rocketchat, googlechat, slack, disconnected, channel_prefs) = if let Some(bytes) = crate::vault::read(&path, crate::vault::label::ACCOUNTS)? {
            // Sealed at rest (#357); a plaintext file from before is sealed as it is read.
            let bytes = zeroize::Zeroizing::new(bytes);
            let text = std::str::from_utf8(&bytes)
                .with_context(|| format!("reading {}", path.display()))?;
            let file: AccountsFile = toml::from_str(text)
                .with_context(|| format!("parsing {}", path.display()))?;
            let irc = file.irc.into_iter().map(|a| (a.account_id(), a)).collect();
            let discord = file.discord.into_iter().map(|a| (a.account_id(), a)).collect();
            let sneedchat = file.sneedchat.into_iter().map(|a| (a.account_id(), a)).collect();
            let matrix = file.matrix.into_iter().map(|a| (a.account_id(), a)).collect();
            let kick = file.kick.into_iter().map(|a| (a.account_id(), a)).collect();
            let steam = file.steam.into_iter().map(|a| (a.account_id(), a)).collect();
            let twitch = file.twitch.into_iter().map(|a| (a.account_id(), a)).collect();
            let telegram = file.telegram.into_iter().map(|a| (a.account_id(), a)).collect();
            let stoat = file.stoat.into_iter().map(|a| (a.account_id(), a)).collect();
            let xmpp = file.xmpp.into_iter().map(|a| (a.account_id(), a)).collect();
            let signal = file.signal.into_iter().map(|a| (a.account_id(), a)).collect();
            let fluxer = file.fluxer.into_iter().map(|a| (a.account_id(), a)).collect();
            let mattermost = file.mattermost.into_iter().map(|a| (a.account_id(), a)).collect();
            let rocketchat = file.rocketchat.into_iter().map(|a| (a.account_id(), a)).collect();
            let googlechat = file.googlechat.into_iter().map(|a| (a.account_id(), a)).collect();
            let slack = file.slack.into_iter().map(|a| (a.account_id(), a)).collect();
            let disconnected = file.disconnected.into_iter().collect();
            let channel_prefs = ChannelPrefs {
                kick_autojoin_all: file.kick_autojoin_all,
                twitch_autojoin_all: file.twitch_autojoin_all,
            };
            (irc, discord, sneedchat, matrix, kick, steam, twitch, telegram, stoat, xmpp, signal, fluxer, mattermost, rocketchat, googlechat, slack, disconnected, channel_prefs)
        } else {
            (HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), HashMap::new(), std::collections::BTreeSet::new(), ChannelPrefs::default())
        };
        Ok(Self {
            path,
            irc: Mutex::new(irc),
            discord: Mutex::new(discord),
            sneedchat: Mutex::new(sneedchat),
            matrix: Mutex::new(matrix),
            signal: Mutex::new(signal),
            kick: Mutex::new(kick),
            steam: Mutex::new(steam),
            twitch: Mutex::new(twitch),
            telegram: Mutex::new(telegram),
            stoat: Mutex::new(stoat),
            fluxer: Mutex::new(fluxer),
            mattermost: Mutex::new(mattermost),
            xmpp: Mutex::new(xmpp),
            rocketchat: Mutex::new(rocketchat),
            googlechat: Mutex::new(googlechat),
            slack: Mutex::new(slack),
            disconnected: Mutex::new(disconnected),
            channel_prefs: Mutex::new(channel_prefs),
        })
    }

    /// Callers already hold whichever map they just mutated - the others
    /// are locked fresh here (different Mutexes, so no deadlock) just to
    /// snapshot them for the combined write.
    fn persist(
        &self,
        irc: &HashMap<String, IrcAccountConfig>,
        discord: &HashMap<String, DiscordAccountConfig>,
        sneedchat: &HashMap<String, SneedChatAccountConfig>,
        matrix: &HashMap<String, MatrixAccountConfig>,
        kick: &HashMap<String, KickAccountConfig>,
    ) -> Result<()> {
        let channel_prefs = self.channel_prefs();
        let file = AccountsFile {
            irc: irc.values().cloned().collect(),
            discord: discord.values().cloned().collect(),
            sneedchat: sneedchat.values().cloned().collect(),
            signal: self.signal.lock().unwrap().values().cloned().collect(),
            matrix: matrix.values().cloned().collect(),
            kick: kick.values().cloned().collect(),
            steam: self.steam.lock().unwrap().values().cloned().collect(),
            twitch: self.twitch.lock().unwrap().values().cloned().collect(),
            telegram: self.telegram.lock().unwrap().values().cloned().collect(),
            stoat: self.stoat.lock().unwrap().values().cloned().collect(),
            fluxer: self.fluxer.lock().unwrap().values().cloned().collect(),
            mattermost: self.mattermost.lock().unwrap().values().cloned().collect(),
            xmpp: self.xmpp.lock().unwrap().values().cloned().collect(),
            rocketchat: self.rocketchat.lock().unwrap().values().cloned().collect(),
            googlechat: self.googlechat.lock().unwrap().values().cloned().collect(),
            slack: self.slack.lock().unwrap().values().cloned().collect(),
            disconnected: self.disconnected.lock().unwrap().iter().cloned().collect(),
            kick_autojoin_all: channel_prefs.kick_autojoin_all,
            twitch_autojoin_all: channel_prefs.twitch_autojoin_all,
        };
        let text = zeroize::Zeroizing::new(toml::to_string_pretty(&file)?);
        // Sealed (#357), through a private temporary file renamed over the
        // last - same spirit as libpurple's periodic accounts.xml flush: a
        // crash mid-write can't corrupt the file, and it is never readable by
        // anyone else, not even for the moment before its mode is set.
        crate::vault::write(&self.path, crate::vault::label::ACCOUNTS, text.as_bytes())?;
        Ok(())
    }

    pub fn get_irc(&self, account_id: &str) -> Option<IrcAccountConfig> {
        self.irc.lock().unwrap().get(account_id).cloned()
    }

    /// Whether an account with this id is configured, on any service.
    pub fn has_account(&self, account_id: &str) -> bool {
        self.get_irc(account_id).is_some()
            || self.get_discord(account_id).is_some()
            || self.get_sneedchat(account_id).is_some()
            || self.get_matrix(account_id).is_some()
            || self.get_kick(account_id).is_some()
            || self.get_steam(account_id).is_some()
            || self.get_twitch(account_id).is_some()
            || self.get_telegram(account_id).is_some()
            || self.get_stoat(account_id).is_some()
            || self.get_fluxer(account_id).is_some()
            || self.get_mattermost(account_id).is_some()
            || self.get_xmpp(account_id).is_some()
            || self.get_signal(account_id).is_some()
            || self.get_rocketchat(account_id).is_some()
            || self.get_googlechat(account_id).is_some()
            || self.get_slack(account_id).is_some()
    }

    pub fn all_irc(&self) -> Vec<IrcAccountConfig> {
        self.irc.lock().unwrap().values().cloned().collect()
    }

    /// Returns None if an account with this nick@host already exists
    /// (matches nobilis_account_create()'s dedup behavior).
    pub fn add_irc(&self, config: IrcAccountConfig) -> Result<Option<IrcAccountConfig>> {
        let id = config.account_id();
        let mut irc = self.irc.lock().unwrap();
        if irc.contains_key(&id) {
            return Ok(None);
        }
        irc.insert(id, config.clone());
        self.persist(&irc, &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(Some(config))
    }

    pub fn get_discord(&self, account_id: &str) -> Option<DiscordAccountConfig> {
        self.discord.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_discord(&self) -> Vec<DiscordAccountConfig> {
        self.discord.lock().unwrap().values().cloned().collect()
    }

    /// Unlike add_irc, this upserts rather than rejecting an existing
    /// user_id - re-running the QR login flow for an account you already
    /// added is a legitimate way to refresh a stale/revoked token, not a
    /// duplicate-creation mistake (there's no equivalent "did you mean to
    /// reconnect instead" ambiguity IRC's nick@host dedup guards against).
    pub fn add_discord(&self, mut config: DiscordAccountConfig) -> Result<DiscordAccountConfig> {
        let id = config.account_id();
        let mut discord = self.discord.lock().unwrap();
        // Signing in again keeps a route that was on: a re-login comes from
        // the account's own card, which does not ask, and must not quietly
        // send an account that was going through Tor out directly.
        // Strict routing survives a re-login too: dropping it silently would
        // send this account's media straight out again (#257).
        if discord.get(&id).is_some_and(|old| old.strict_route) {
            config.strict_route = true;
        }
        if discord.get(&id).is_some_and(|old| old.use_tor) {
            config.use_tor = true;
        }
        discord.insert(id, config.clone());
        self.persist(&self.irc.lock().unwrap(), &discord, &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    pub fn get_sneedchat(&self, account_id: &str) -> Option<SneedChatAccountConfig> {
        self.sneedchat.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_sneedchat(&self) -> Vec<SneedChatAccountConfig> {
        self.sneedchat.lock().unwrap().values().cloned().collect()
    }

    /// Upserts like add_discord - re-adding the same username is how a user
    /// updates a changed password/TOTP secret, not a duplicate mistake.
    pub fn add_sneedchat(&self, mut config: SneedChatAccountConfig) -> Result<SneedChatAccountConfig> {
        let id = config.account_id();
        let mut sneedchat = self.sneedchat.lock().unwrap();
        // Signing in again keeps a route that was on - see add_discord.
        if sneedchat.get(&id).is_some_and(|old| old.strict_route) {
            config.strict_route = true;
        }
        if sneedchat.get(&id).is_some_and(|old| old.use_tor) {
            config.use_tor = true;
        }
        sneedchat.insert(id, config.clone());
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    pub fn get_matrix(&self, account_id: &str) -> Option<MatrixAccountConfig> {
        self.matrix.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_matrix(&self) -> Vec<MatrixAccountConfig> {
        self.matrix.lock().unwrap().values().cloned().collect()
    }

    /// Upserts like add_discord/add_sneedchat - re-running addMatrixAccount
    /// for an already-added user_id is how a user refreshes a changed
    /// password, not a duplicate-creation mistake.
    pub fn add_matrix(&self, mut config: MatrixAccountConfig) -> Result<MatrixAccountConfig> {
        let id = config.account_id();
        let mut matrix = self.matrix.lock().unwrap();
        // Signing in again keeps a route that was on: a re-login comes from
        // the account's own card, which does not ask, and must not quietly
        // send an account that was going through Tor out directly.
        // Strict routing survives a re-login too: dropping it silently would
        // send this account's media straight out again (#257).
        if matrix.get(&id).is_some_and(|old| old.strict_route) {
            config.strict_route = true;
        }
        if matrix.get(&id).is_some_and(|old| old.use_tor) {
            config.use_tor = true;
        }
        matrix.insert(id, config.clone());
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
        Ok(config)
    }

    pub fn get_kick(&self, account_id: &str) -> Option<KickAccountConfig> {
        self.kick.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_kick(&self) -> Vec<KickAccountConfig> {
        self.kick.lock().unwrap().values().cloned().collect()
    }

    pub fn get_steam(&self, account_id: &str) -> Option<SteamAccountConfig> {
        self.steam.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_steam(&self) -> Vec<SteamAccountConfig> {
        self.steam.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again with the same name is how a token Steam has
    /// stopped accepting gets replaced. A route that was on stays on, as with
    /// the others - a sign-in from the account's own card does not ask.
    pub fn add_steam(&self, mut config: SteamAccountConfig) -> Result<SteamAccountConfig> {
        config.username = config.username.trim().to_lowercase();
        let id = config.account_id();
        {
            let mut steam = self.steam.lock().unwrap();
            if let Some(old) = steam.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            steam.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Steam account, and writes the file. `false` when there is
    /// no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_steam(&self, account_id: &str, change: impl FnOnce(&mut SteamAccountConfig)) -> Result<bool> {
        {
            let mut steam = self.steam.lock().unwrap();
            match steam.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_twitch(&self, account_id: &str) -> Option<TwitchAccountConfig> {
        self.twitch.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_twitch(&self) -> Vec<TwitchAccountConfig> {
        self.twitch.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again with the same login is how a token Twitch has
    /// stopped accepting gets replaced. What the person set up on the account
    /// - its route, its name here, the channels it had open - stays.
    pub fn add_twitch(&self, mut config: TwitchAccountConfig) -> Result<TwitchAccountConfig> {
        config.login = config.login.trim().to_lowercase();
        let id = config.account_id();
        {
            let mut twitch = self.twitch.lock().unwrap();
            if let Some(old) = twitch.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
                if config.channels.is_empty() {
                    config.channels = old.channels.clone();
                }
                if config.web_token.is_empty() {
                    config.web_token = old.web_token.clone();
                }
            }
            twitch.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Twitch account, and writes the file. `false` when there is
    /// no such account. The lock is let go before the write.
    pub fn mutate_twitch(&self, account_id: &str, change: impl FnOnce(&mut TwitchAccountConfig)) -> Result<bool> {
        {
            let mut twitch = self.twitch.lock().unwrap();
            match twitch.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_telegram(&self, account_id: &str) -> Option<TelegramAccountConfig> {
        self.telegram.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_telegram(&self) -> Vec<TelegramAccountConfig> {
        self.telegram.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again as the same account is how a session Telegram has ended gets replaced. What the
    /// person set up on the account - its route, its name here - stays.
    pub fn add_telegram(&self, mut config: TelegramAccountConfig) -> Result<TelegramAccountConfig> {
        let id = config.account_id();
        {
            let mut telegram = self.telegram.lock().unwrap();
            if let Some(old) = telegram.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            telegram.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Telegram account, and writes the file. `false` when there is no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_telegram(&self, account_id: &str, change: impl FnOnce(&mut TelegramAccountConfig)) -> Result<bool> {
        {
            let mut telegram = self.telegram.lock().unwrap();
            match telegram.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_stoat(&self, account_id: &str) -> Option<StoatAccountConfig> {
        self.stoat.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_stoat(&self) -> Vec<StoatAccountConfig> {
        self.stoat.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again as the same account is how a session Stoat has ended gets replaced. What the person
    /// set up on the account - its route, its name here - stays.
    pub fn add_stoat(&self, mut config: StoatAccountConfig) -> Result<StoatAccountConfig> {
        let id = config.account_id();
        {
            let mut stoat = self.stoat.lock().unwrap();
            if let Some(old) = stoat.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            stoat.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Stoat account, and writes the file. `false` when there is no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_stoat(&self, account_id: &str, change: impl FnOnce(&mut StoatAccountConfig)) -> Result<bool> {
        {
            let mut stoat = self.stoat.lock().unwrap();
            match stoat.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_fluxer(&self, account_id: &str) -> Option<FluxerAccountConfig> {
        self.fluxer.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_fluxer(&self) -> Vec<FluxerAccountConfig> {
        self.fluxer.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again as the same account is how a session Fluxer has ended gets replaced. What the person
    /// set up on the account - its route, its name here - stays.
    pub fn add_fluxer(&self, mut config: FluxerAccountConfig) -> Result<FluxerAccountConfig> {
        let id = config.account_id();
        {
            let mut fluxer = self.fluxer.lock().unwrap();
            if let Some(old) = fluxer.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            fluxer.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Fluxer account, and writes the file. `false` when there is no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_fluxer(&self, account_id: &str, change: impl FnOnce(&mut FluxerAccountConfig)) -> Result<bool> {
        {
            let mut fluxer = self.fluxer.lock().unwrap();
            match fluxer.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_mattermost(&self, account_id: &str) -> Option<MattermostAccountConfig> {
        self.mattermost.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_mattermost(&self) -> Vec<MattermostAccountConfig> {
        self.mattermost.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again as the same person on the same server is how a session the server has ended gets
    /// replaced. What the person set up on the account - its route, its name here - stays.
    pub fn add_mattermost(&self, mut config: MattermostAccountConfig) -> Result<MattermostAccountConfig> {
        let id = config.account_id();
        {
            let mut mattermost = self.mattermost.lock().unwrap();
            if let Some(old) = mattermost.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            mattermost.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Mattermost account, and writes the file. `false` when there is no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_mattermost(&self, account_id: &str, change: impl FnOnce(&mut MattermostAccountConfig)) -> Result<bool> {
        {
            let mut mattermost = self.mattermost.lock().unwrap();
            match mattermost.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_rocketchat(&self, account_id: &str) -> Option<RocketChatAccountConfig> {
        self.rocketchat.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_rocketchat(&self) -> Vec<RocketChatAccountConfig> {
        self.rocketchat.lock().unwrap().values().cloned().collect()
    }

    pub fn add_rocketchat(&self, mut config: RocketChatAccountConfig) -> Result<RocketChatAccountConfig> {
        let id = config.account_id();
        {
            let mut rc = self.rocketchat.lock().unwrap();
            if let Some(old) = rc.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
                if config.e2ee_passphrase.is_none() {
                    config.e2ee_passphrase = old.e2ee_passphrase.clone();
                }
                if config.default_status.is_none() {
                    config.default_status = old.default_status.clone();
                }
                config.omnichannel_enabled |= old.omnichannel_enabled;
            }
            rc.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    pub fn mutate_rocketchat(&self, account_id: &str, change: impl FnOnce(&mut RocketChatAccountConfig)) -> Result<bool> {
        {
            let mut rc = self.rocketchat.lock().unwrap();
            match rc.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_googlechat(&self, account_id: &str) -> Option<GoogleChatAccountConfig> {
        self.googlechat.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_googlechat(&self) -> Vec<GoogleChatAccountConfig> {
        self.googlechat.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again replaces the session and keeps what the person set up here.
    pub fn add_googlechat(&self, mut config: GoogleChatAccountConfig) -> Result<GoogleChatAccountConfig> {
        let id = config.account_id();
        {
            let mut gc = self.googlechat.lock().unwrap();
            if let Some(old) = gc.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            gc.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    pub fn mutate_googlechat(&self, account_id: &str, change: impl FnOnce(&mut GoogleChatAccountConfig)) -> Result<bool> {
        {
            let mut gc = self.googlechat.lock().unwrap();
            match gc.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_slack(&self, account_id: &str) -> Option<SlackAccountConfig> {
        self.slack.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_slack(&self) -> Vec<SlackAccountConfig> {
        self.slack.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: signing in again replaces the session and keeps what the person set up here.
    pub fn add_slack(&self, mut config: SlackAccountConfig) -> Result<SlackAccountConfig> {
        let id = config.account_id();
        {
            let mut slack = self.slack.lock().unwrap();
            if let Some(old) = slack.get(&id) {
                config.unfurl = old.unfurl;
                config.dnd_minutes = old.dnd_minutes;
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                config.listed |= old.listed;
                // Signing in to one workspace does not bring back another removed here.
                config.left_out.extend(old.left_out.iter().filter(|t| **t != config.team_id).cloned());
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            slack.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    pub fn mutate_slack(&self, account_id: &str, change: impl FnOnce(&mut SlackAccountConfig)) -> Result<bool> {
        {
            let mut slack = self.slack.lock().unwrap();
            match slack.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_xmpp(&self, account_id: &str) -> Option<XmppAccountConfig> {
        self.xmpp.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_xmpp(&self) -> Vec<XmppAccountConfig> {
        self.xmpp.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: adding the same JID again is how a changed password or server is entered. What the person set up on
    /// the account - its route, its name here - and the resource it has been using stay.
    pub fn add_xmpp(&self, mut config: XmppAccountConfig) -> Result<XmppAccountConfig> {
        let id = config.account_id();
        {
            let mut xmpp = self.xmpp.lock().unwrap();
            if let Some(old) = xmpp.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
                if config.resource.is_empty() {
                    config.resource = old.resource.clone();
                }
                if config.user_agent_id.is_empty() {
                    config.user_agent_id = old.user_agent_id.clone();
                }
                if config.last_connected.is_empty() {
                    config.last_connected = old.last_connected.clone();
                }
                // A password entered again starts the sign-in over: no token, no floor kept from the old one.
                if config.password == old.password {
                    if config.sasl_floor.is_empty() {
                        config.sasl_floor = old.sasl_floor.clone();
                    }
                    if config.fast_token.is_empty() {
                        (config.fast_token, config.fast_mechanism, config.fast_expiry) = (old.fast_token.clone(), old.fast_mechanism.clone(), old.fast_expiry.clone());
                    }
                }
            }
            xmpp.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one XMPP account, and writes the file. `false` when there is no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_xmpp(&self, account_id: &str, change: impl FnOnce(&mut XmppAccountConfig)) -> Result<bool> {
        {
            let mut xmpp = self.xmpp.lock().unwrap();
            match xmpp.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn get_signal(&self, account_id: &str) -> Option<SignalAccountConfig> {
        self.signal.lock().unwrap().get(account_id).cloned()
    }

    pub fn all_signal(&self) -> Vec<SignalAccountConfig> {
        self.signal.lock().unwrap().values().cloned().collect()
    }

    /// Upserts: linking the same account again is how a link Signal has ended gets replaced. What the person set up on
    /// the account - its route, its name here - stays.
    pub fn add_signal(&self, mut config: SignalAccountConfig) -> Result<SignalAccountConfig> {
        let id = config.account_id();
        {
            let mut signal = self.signal.lock().unwrap();
            if let Some(old) = signal.get(&id) {
                config.strict_route |= old.strict_route;
                config.use_tor |= old.use_tor;
                if config.display_name.is_none() {
                    config.display_name = old.display_name.clone();
                }
            }
            signal.insert(id, config.clone());
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(config)
    }

    /// Changes one Signal account, and writes the file. `false` when there is no such account.
    ///
    /// The lock is let go before the write: `persist` takes it again.
    pub fn mutate_signal(&self, account_id: &str, change: impl FnOnce(&mut SignalAccountConfig)) -> Result<bool> {
        {
            let mut signal = self.signal.lock().unwrap();
            match signal.get_mut(account_id) {
                None => return Ok(false),
                Some(account) => change(account),
            }
        }
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
        Ok(true)
    }

    /// Upserts, like the others: signing in to Kick again with the same
    /// username is how a rejected token gets replaced.
    pub fn add_kick(&self, mut config: KickAccountConfig) -> Result<KickAccountConfig> {
        let id = config.account_id();
        let mut kick = self.kick.lock().unwrap();
        // Signing in again keeps a route that was on: a re-login comes from
        // the account's own card, which does not ask, and must not quietly
        // send an account that was going through Tor out directly.
        // Strict routing survives a re-login too: dropping it silently would
        // send this account's media straight out again (#257).
        if kick.get(&id).is_some_and(|old| old.strict_route) {
            config.strict_route = true;
        }
        if kick.get(&id).is_some_and(|old| old.use_tor) {
            config.use_tor = true;
        }
        kick.insert(id, config.clone());
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &kick)?;
        Ok(config)
    }

    /// Records that this account's follows have been read in, so they are not
    /// read in again - see `KickAccountConfig::followed_synced`.
    pub fn mark_kick_follows_synced(&self, account_id: &str) -> Result<bool> {
        let mut kick = self.kick.lock().unwrap();
        let Some(config) = kick.get_mut(account_id) else { return Ok(false) };
        if config.followed_synced {
            return Ok(false);
        }
        config.followed_synced = true;
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &kick)?;
        Ok(true)
    }

    /// Remembers which streamers this account watches.
    ///
    /// Persisted rather than rebuilt from open buffers, for the same reason
    /// an IRC autojoin list is: a channel you went and found should still be
    /// there tomorrow, and nothing else in the daemon knows you wanted it.
    pub fn set_kick_channels(&self, account_id: &str, channels: Vec<String>) -> Result<bool> {
        let mut kick = self.kick.lock().unwrap();
        let Some(config) = kick.get_mut(account_id) else { return Ok(false) };
        if config.channels == channels {
            return Ok(false);
        }
        config.channels = channels;
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &kick)?;
        Ok(true)
    }

    pub fn channel_prefs(&self) -> ChannelPrefs {
        *self.channel_prefs.lock().unwrap()
    }

    pub fn set_channel_prefs(&self, kick_autojoin_all: Option<bool>, twitch_autojoin_all: Option<bool>) -> Result<ChannelPrefs> {
        let next = {
            let mut prefs = self.channel_prefs.lock().unwrap();
            if let Some(v) = kick_autojoin_all {
                prefs.kick_autojoin_all = v;
            }
            if let Some(v) = twitch_autojoin_all {
                prefs.twitch_autojoin_all = v;
            }
            *prefs
        };
        self.persist(
            &self.irc.lock().unwrap(),
            &self.discord.lock().unwrap(),
            &self.sneedchat.lock().unwrap(),
            &self.matrix.lock().unwrap(),
            &self.kick.lock().unwrap(),
        )?;
        Ok(next)
    }

    pub fn is_channel_autojoin(&self, account_id: &str, channel: &str) -> bool {
        let key = channel.trim().to_lowercase();
        if account_id.starts_with("kick:") {
            self.kick.lock().unwrap().get(account_id).is_some_and(|a| a.autojoin_channels.iter().any(|c| c.eq_ignore_ascii_case(&key)))
        } else if account_id.starts_with("twitch:") {
            self.twitch.lock().unwrap().get(account_id).is_some_and(|a| a.autojoin_channels.iter().any(|c| c.eq_ignore_ascii_case(&key)))
        } else {
            false
        }
    }

    pub fn is_effective_autojoin(&self, account_id: &str, channel: &str) -> bool {
        let prefs = self.channel_prefs();
        if account_id.starts_with("kick:") {
            prefs.kick_autojoin_all || self.is_channel_autojoin(account_id, channel)
        } else if account_id.starts_with("twitch:") {
            prefs.twitch_autojoin_all || self.is_channel_autojoin(account_id, channel)
        } else {
            false
        }
    }

    pub fn is_channel_notify_live(&self, account_id: &str, channel: &str) -> bool {
        let key = channel.trim().to_lowercase();
        if account_id.starts_with("kick:") {
            self.kick.lock().unwrap().get(account_id).is_some_and(|a| a.notify_live_channels.iter().any(|c| c.eq_ignore_ascii_case(&key)))
        } else if account_id.starts_with("twitch:") {
            self.twitch.lock().unwrap().get(account_id).is_some_and(|a| a.notify_live_channels.iter().any(|c| c.eq_ignore_ascii_case(&key)))
        } else {
            false
        }
    }

    pub fn set_channel_autojoin(&self, account_id: &str, channel: &str, on: bool) -> Result<bool> {
        let key = channel.trim().to_lowercase();
        if account_id.starts_with("kick:") {
            let changed = {
                let mut kick = self.kick.lock().unwrap();
                let Some(cfg) = kick.get_mut(account_id) else { return Ok(false) };
                let had = cfg.autojoin_channels.iter().any(|c| c.eq_ignore_ascii_case(&key));
                if had == on {
                    false
                } else {
                    if on {
                        cfg.autojoin_channels.push(key);
                    } else {
                        cfg.autojoin_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                    }
                    true
                }
            };
            if changed {
                self.persist(
                    &self.irc.lock().unwrap(),
                    &self.discord.lock().unwrap(),
                    &self.sneedchat.lock().unwrap(),
                    &self.matrix.lock().unwrap(),
                    &self.kick.lock().unwrap(),
                )?;
            }
            Ok(true)
        } else if account_id.starts_with("twitch:") {
            self.mutate_twitch(account_id, |cfg| {
                if on {
                    if !cfg.autojoin_channels.iter().any(|c| c.eq_ignore_ascii_case(&key)) {
                        cfg.autojoin_channels.push(key.clone());
                    }
                } else {
                    cfg.autojoin_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                }
            })
        } else {
            Ok(false)
        }
    }

    pub fn set_channel_notify_live(&self, account_id: &str, channel: &str, on: bool) -> Result<bool> {
        let key = channel.trim().to_lowercase();
        if account_id.starts_with("kick:") {
            let changed = {
                let mut kick = self.kick.lock().unwrap();
                let Some(cfg) = kick.get_mut(account_id) else { return Ok(false) };
                let had = cfg.notify_live_channels.iter().any(|c| c.eq_ignore_ascii_case(&key));
                if had == on {
                    false
                } else {
                    if on {
                        cfg.notify_live_channels.push(key);
                    } else {
                        cfg.notify_live_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                    }
                    true
                }
            };
            if changed {
                self.persist(
                    &self.irc.lock().unwrap(),
                    &self.discord.lock().unwrap(),
                    &self.sneedchat.lock().unwrap(),
                    &self.matrix.lock().unwrap(),
                    &self.kick.lock().unwrap(),
                )?;
            }
            Ok(true)
        } else if account_id.starts_with("twitch:") {
            self.mutate_twitch(account_id, |cfg| {
                if on {
                    if !cfg.notify_live_channels.iter().any(|c| c.eq_ignore_ascii_case(&key)) {
                        cfg.notify_live_channels.push(key.clone());
                    }
                } else {
                    cfg.notify_live_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                }
            })
        } else {
            Ok(false)
        }
    }

    /// Removes a channel from an account's per-channel autojoin and live-notify lists
    /// (called when closing or forgetting a channel).
    pub fn forget_channel_flags(&self, account_id: &str, channel: &str) -> Result<bool> {
        let key = channel.trim().to_lowercase();
        if account_id.starts_with("kick:") {
            let changed = {
                let mut kick = self.kick.lock().unwrap();
                let Some(cfg) = kick.get_mut(account_id) else { return Ok(false) };
                let before_a = cfg.autojoin_channels.len();
                let before_n = cfg.notify_live_channels.len();
                cfg.autojoin_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                cfg.notify_live_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                cfg.autojoin_channels.len() != before_a || cfg.notify_live_channels.len() != before_n
            };
            if changed {
                self.persist(
                    &self.irc.lock().unwrap(),
                    &self.discord.lock().unwrap(),
                    &self.sneedchat.lock().unwrap(),
                    &self.matrix.lock().unwrap(),
                    &self.kick.lock().unwrap(),
                )?;
            }
            Ok(true)
        } else if account_id.starts_with("twitch:") {
            self.mutate_twitch(account_id, |cfg| {
                cfg.autojoin_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
                cfg.notify_live_channels.retain(|c| !c.eq_ignore_ascii_case(&key));
            })
        } else {
            Ok(false)
        }
    }

    /// Called after a re-login (expired/rejected access_token) refreshes
    /// the session - device_id should normally be unchanged (the whole
    /// point of passing it back into backend/matrix/auth.rs::login is
    /// getting the *same* one back), but is still updated here rather than
    /// assumed, in case a homeserver ever behaves unexpectedly.
    pub fn set_matrix_session(&self, account_id: &str, access_token: &str, device_id: &str) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        match matrix.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.access_token = access_token.to_string();
                a.device_id = device_id.to_string();
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// See MatrixAccountConfig::next_batch's doc comment on why callers
    /// throttle how often this actually gets invoked.
    pub fn set_matrix_next_batch(&self, account_id: &str, next_batch: &str) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        match matrix.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.next_batch = Some(next_batch.to_string());
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// Replaces the account's configured room list - takes effect on the
    /// next reconnect (see backend/sneedchat::spawn, called after this by
    /// the RPC handler so it applies immediately rather than waiting for a
    /// daemon restart).
    pub fn set_sneedchat_rooms(&self, account_id: &str, rooms: Vec<SneedChatRoom>) -> Result<bool> {
        let mut sneedchat = self.sneedchat.lock().unwrap();
        match sneedchat.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.rooms = rooms;
                a.rooms_chosen = true;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// Whether any account's connections are routed, by account id. False
    /// when there is no such account.
    pub fn set_route_level(&self, account_id: &str, level: &str) -> Result<bool> {
        let (routed, strict) = match level {
            "strict" => (true, true),
            "service" => (true, false),
            _ => (false, false),
        };
        let (irc, discord, sneedchat, matrix, kick) = (
            &mut *self.irc.lock().unwrap(),
            &mut *self.discord.lock().unwrap(),
            &mut *self.sneedchat.lock().unwrap(),
            &mut *self.matrix.lock().unwrap(),
            &mut *self.kick.lock().unwrap(),
        );
        let found = if let Some(a) = discord.get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = matrix.get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = kick.get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = sneedchat.get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = irc.get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.steam.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.twitch.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.telegram.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.stoat.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.fluxer.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.mattermost.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.xmpp.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.signal.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.rocketchat.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.googlechat.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else if let Some(a) = self.slack.lock().unwrap().get_mut(account_id) {
            a.use_tor = routed;
            a.strict_route = strict;
            true
        } else {
            false
        };
        if found {
            self.persist(irc, discord, sneedchat, matrix, kick)?;
        }
        Ok(found)
    }

    /// An account's routing level, if there is such an account.
    pub fn route_level_of(&self, account_id: &str) -> Option<String> {
        let pick = |use_tor: bool, strict: bool| Some(route_level(use_tor, strict));
        if let Some(a) = self.get_irc(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_discord(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_sneedchat(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_matrix(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_steam(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_twitch(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_telegram(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_stoat(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_fluxer(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_mattermost(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_xmpp(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_signal(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_rocketchat(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_googlechat(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        if let Some(a) = self.get_slack(account_id) {
            return pick(a.use_tor, a.strict_route);
        }
        self.get_kick(account_id).and_then(|a| pick(a.use_tor, a.strict_route))
    }

    /// Whether an existing account is routed (either service-level or strict).
    pub fn is_routed(&self, account_id: &str) -> bool {
        self.route_level_of(account_id).is_some_and(|l| l != "clearnet")
    }

    /// Marks every stored account (connected or disconnected) and its tokens
    /// in the router, along with each service's shared-route flag.
    pub fn mark_all_in_router(&self, router: &crate::net::route::Router) {
        for a in self.all_irc() {
            router.mark(&a.account_id(), a.use_tor);
        }
        let discord = self.all_discord();
        let mut any_discord = false;
        for a in &discord {
            router.mark(&a.account_id(), a.use_tor);
            router.mark(&a.token, a.use_tor);
            any_discord |= a.use_tor;
        }
        router.mark(crate::backend::discord::http::SHARED_KEY, any_discord);

        for a in self.all_sneedchat() {
            router.mark(&a.account_id(), a.use_tor);
        }

        let matrix = self.all_matrix();
        let mut any_matrix = false;
        for a in &matrix {
            router.mark(&a.account_id(), a.use_tor);
            router.mark(&a.access_token, a.use_tor);
            any_matrix |= a.use_tor;
        }
        router.mark(crate::backend::matrix::http::SHARED_KEY, any_matrix);

        let kick = self.all_kick();
        let mut any_kick = false;
        for a in &kick {
            router.mark(&a.account_id(), a.use_tor);
            any_kick |= a.use_tor;
        }
        router.mark(crate::backend::kick::api::SHARED_KEY, any_kick);

        for a in self.all_steam() {
            router.mark(&a.account_id(), a.use_tor);
        }

        let twitch = self.all_twitch();
        let mut any_twitch = false;
        for a in &twitch {
            router.mark(&a.account_id(), a.use_tor);
            any_twitch |= a.use_tor;
        }
        router.mark(crate::backend::twitch::SHARED_KEY, any_twitch);

        for a in self.all_telegram() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_stoat() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_fluxer() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_mattermost() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_rocketchat() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_slack() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_googlechat() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_signal() {
            router.mark(&a.account_id(), a.use_tor);
        }
        for a in self.all_xmpp() {
            router.mark(&a.account_id(), a.use_tor);
        }
    }

    /// The old two-way switch: the service tunnel, or none.
    pub fn set_routed(&self, account_id: &str, routed: bool) -> Result<bool> {
        self.set_route_level(account_id, if routed { "service" } else { "clearnet" })
    }


    /// Called after a successful login once the `xf_user` cookie reveals the
    /// account's numeric id - best-effort, not required for the backend to
    /// function.
    pub fn set_sneedchat_user_id(&self, account_id: &str, user_id: u32) -> Result<bool> {
        let mut sneedchat = self.sneedchat.lock().unwrap();
        match sneedchat.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.user_id = Some(user_id);
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// The name the chat shows this account under, as its `welcome` says -
    /// kept so the account reads right before it next connects. Written only
    /// when it changed.
    pub fn set_sneedchat_display_name(&self, account_id: &str, name: &str) -> Result<bool> {
        let mut sneedchat = self.sneedchat.lock().unwrap();
        match sneedchat.get_mut(account_id) {
            None => Ok(false),
            Some(a) if a.display_name.as_deref() == Some(name) => Ok(false),
            Some(a) => {
                a.display_name = Some(name.to_string());
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// Records the session a browser sign-in produced, or the fresher one a
    /// connection has been handed since - the forum rotates `xf_session`, and
    /// a saved copy that is never updated is a saved copy that expires.
    pub fn set_sneedchat_cookies(&self, account_id: &str, cookies: std::collections::BTreeMap<String, String>) -> Result<bool> {
        let mut sneedchat = self.sneedchat.lock().unwrap();
        match sneedchat.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                if a.cookies == cookies {
                    // Written on every reconnect otherwise, which rewrites the
                    // whole file to say what it already said.
                    return Ok(true);
                }
                a.cookies = cookies;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// Whether the user explicitly disconnected this account.
    pub fn is_disconnected(&self, account_id: &str) -> bool {
        self.disconnected.lock().unwrap().contains(account_id)
    }

    /// Marks an account as explicitly disconnected (or clears that mark) and persists it.
    pub fn set_disconnected(&self, account_id: &str, disconnected: bool) -> Result<bool> {
        if !self.has_account(account_id) {
            return Ok(false);
        }
        let changed = {
            let mut set = self.disconnected.lock().unwrap();
            if disconnected {
                set.insert(account_id.to_string())
            } else {
                set.remove(account_id)
            }
        };
        if changed {
            self.persist(
                &self.irc.lock().unwrap(),
                &self.discord.lock().unwrap(),
                &self.sneedchat.lock().unwrap(),
                &self.matrix.lock().unwrap(),
                &self.kick.lock().unwrap(),
            )?;
        }
        Ok(true)
    }

    pub fn remove(&self, account_id: &str) -> Result<bool> {
        self.disconnected.lock().unwrap().remove(account_id);
        {
            let mut irc = self.irc.lock().unwrap();
            if irc.remove(account_id).is_some() {
                self.persist(&irc, &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let mut discord = self.discord.lock().unwrap();
            if discord.remove(account_id).is_some() {
                self.persist(&self.irc.lock().unwrap(), &discord, &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let mut sneedchat = self.sneedchat.lock().unwrap();
            if sneedchat.remove(account_id).is_some() {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let mut matrix = self.matrix.lock().unwrap();
            if matrix.remove(account_id).is_some() {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.steam.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.twitch.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.telegram.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.stoat.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.fluxer.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.mattermost.lock().unwrap().remove(account_id).is_some()
                || self.rocketchat.lock().unwrap().remove(account_id).is_some()
                || self.googlechat.lock().unwrap().remove(account_id).is_some()
                || self.slack.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.xmpp.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let removed = self.signal.lock().unwrap().remove(account_id).is_some();
            if removed {
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        let mut kick = self.kick.lock().unwrap();
        if kick.remove(account_id).is_some() {
            self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &kick)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn set_autojoin(&self, account_id: &str, channels_csv: &str) -> Result<bool> {
        self.mutate(account_id, |a| a.autojoin = channels_csv.to_string())
    }

    /// Replaces the watch list. Comma-separated, same shape as autojoin.
    pub fn set_irc_notify(&self, account_id: &str, nicks_csv: &str) -> Result<bool> {
        self.mutate(account_id, |a| a.notify = nicks_csv.to_string())
    }

    /// Names the media server this account's room calls go through.
    ///
    /// Empty clears it, which puts calls back on the mesh between the people
    /// in the room - that being what works with no infrastructure at all.
    /// Remembers whether this account keeps a dehydrated device.
    pub fn set_matrix_dehydration(&self, account_id: &str, enabled: bool) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        match matrix.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.dehydration_enabled = enabled;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// Turns sliding sync on or off for this account.
    ///
    /// Clears the token with it, for the same reason the kind-changed path
    /// does: the two are different streams and neither will take the other's
    /// place-marker.
    /// Keeps a rotated refresh token. Providers may hand back a new one on
    /// every refresh, and using a spent one is refused.
    pub fn set_matrix_oauth_refresh(&self, account_id: &str, refresh_token: &str) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        let Some(a) = matrix.get_mut(account_id) else { return Ok(false) };
        a.oauth_refresh_token = refresh_token.to_string();
        self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
        Ok(true)
    }

    pub fn set_matrix_prefer_sliding_sync(&self, account_id: &str, prefer: bool) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        match matrix.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.prefer_sliding_sync = prefer;
                a.next_batch = None;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// Remembers which sync produced the stored token.
    pub fn set_matrix_used_sliding_sync(&self, account_id: &str, used: bool) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        match matrix.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.used_sliding_sync = used;
                // The token this belongs to is cleared with it: the caller
                // starts a fresh stream, and a stored token from the other
                // kind would be rejected on every attempt.
                a.next_batch = None;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    pub fn set_matrix_rtc_focus(&self, account_id: &str, url: &str) -> Result<bool> {
        let mut matrix = self.matrix.lock().unwrap();
        match matrix.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                let url = url.trim();
                a.rtc_focus_url = if url.is_empty() { None } else { Some(url.to_string()) };
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    pub fn set_nickserv_password(&self, account_id: &str, password: &str) -> Result<bool> {
        self.mutate(account_id, |a| {
            a.nickserv_password = if password.is_empty() { None } else { Some(password.to_string()) }
        })
    }

    /// Opportunistic refresh, called on every gateway READY (see
    /// backend/discord/gateway.rs's run_gateway) rather than only at initial QR
    /// login - accounts added before this feature existed have no
    /// avatar_url yet, and a user's real Discord avatar can change over
    /// time anyway. Idempotent/cheap enough to just always persist rather
    /// than diffing first.
    pub fn set_discord_avatar_url(&self, account_id: &str, url: &str) -> Result<bool> {
        let mut discord = self.discord.lock().unwrap();
        match discord.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.avatar_url = Some(url.to_string());
                self.persist(&self.irc.lock().unwrap(), &discord, &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }

    /// What to call an account here, and nowhere else.
    ///
    /// Purely a local rename: no service is told about it, nothing is sent,
    /// and nothing about being addressed changes. Being pinged is decided
    /// against the real identity the service knows you by (see runtime.rs's
    /// `record_message`), so renaming yourself to "You" cannot stop anyone
    /// from reaching you - it only changes what this client calls you.
    ///
    /// Every service, which is the fix: this used to try IRC and then
    /// Discord, and `mutate` only knows about IrcAccountConfig - so setting a
    /// display name on a Matrix, Sneedchat or Kick account silently did
    /// nothing at all. Written out per store rather than looped, because the
    /// five configs are five types.
    pub fn set_display_name(&self, account_id: &str, name: &str) -> Result<bool> {
        let value = if name.is_empty() { None } else { Some(name.to_string()) };
        if self.mutate(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        {
            let mut discord = self.discord.lock().unwrap();
            if let Some(a) = discord.get_mut(account_id) {
                a.display_name = value;
                self.persist(&self.irc.lock().unwrap(), &discord, &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let mut sneedchat = self.sneedchat.lock().unwrap();
            if let Some(a) = sneedchat.get_mut(account_id) {
                a.display_name = value;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &sneedchat, &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        {
            let mut matrix = self.matrix.lock().unwrap();
            if let Some(a) = matrix.get_mut(account_id) {
                a.display_name = value;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &matrix, &self.kick.lock().unwrap())?;
                return Ok(true);
            }
        }
        if self.mutate_steam(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_twitch(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_telegram(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_stoat(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_fluxer(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_mattermost(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_xmpp(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_signal(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_rocketchat(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_googlechat(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        if self.mutate_slack(account_id, |a| a.display_name = value.clone())? {
            return Ok(true);
        }
        let mut kick = self.kick.lock().unwrap();
        match kick.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                a.display_name = value;
                self.persist(&self.irc.lock().unwrap(), &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &kick)?;
                Ok(true)
            }
        }
    }

    /// The local rename alone - `None` where there is none.
    ///
    /// Different from the `display_name` on a listed account, which falls
    /// back to the service's own identity so the sidebar always has a label.
    /// Here the absence is the answer: nothing to substitute.
    pub fn display_name_override(&self, account_id: &str) -> Option<String> {
        let named = |v: &Option<String>| v.clone().filter(|s| !s.trim().is_empty());
        if let Some(a) = self.irc.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.discord.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.sneedchat.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.matrix.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.steam.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.twitch.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.telegram.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.stoat.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.fluxer.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.mattermost.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.xmpp.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.signal.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.rocketchat.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.googlechat.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        if let Some(a) = self.slack.lock().unwrap().get(account_id) {
            return named(&a.display_name);
        }
        self.kick.lock().unwrap().get(account_id).and_then(|a| named(&a.display_name))
    }

    /// Empty password means "leave whatever's stored untouched" - same
    /// convention nobilis_set_account_sasl() uses (the frontend never reads
    /// the password back, see hasPassword/hasNickservPassword instead).
    #[allow(clippy::too_many_arguments)]
    pub fn set_sasl(
        &self,
        account_id: &str,
        enabled: bool,
        sasl_user: &str,
        password: &str,
        allow_plaintext: bool,
        mechanism: Option<&str>,
        cert_path: Option<&str>,
        cert_pass: Option<&str>,
    ) -> Result<bool> {
        self.mutate(account_id, |a| {
            a.sasl = enabled;
            a.sasl_user = if sasl_user.is_empty() { None } else { Some(sasl_user.to_string()) };
            a.allow_plaintext_sasl = allow_plaintext;
            if !password.is_empty() {
                a.password = Some(password.to_string());
            }
            // Absent means "leave it alone" and empty means "clear it", so a
            // caller that knows nothing about mechanisms cannot wipe one
            // somebody set.
            if let Some(mechanism) = mechanism {
                a.sasl_mechanism = (!mechanism.is_empty()).then(|| mechanism.to_string());
            }
            if let Some(path) = cert_path {
                a.sasl_cert_path = (!path.is_empty()).then(|| path.to_string());
            }
            if let Some(pass) = cert_pass {
                a.sasl_cert_pass = (!pass.is_empty()).then(|| pass.to_string());
            }
        })
    }

    /// Whether this network may be reconnected to log in with SASL.
    pub fn set_irc_reconnect_for_sasl(&self, account_id: &str, enabled: bool) -> Result<bool> {
        self.mutate(account_id, |a| a.reconnect_for_sasl = enabled)
    }

    /// The realname this IRC account registers with, changed while connected.
    ///
    /// Written down as well as sent, because `SETNAME` changes it on this
    /// connection only - the next registration sends `USER` again with
    /// whatever is stored, and would quietly revert it.
    pub fn set_irc_realname(&self, account_id: &str, realname: &str) -> Result<bool> {
        let value = (!realname.is_empty()).then(|| realname.to_string());
        self.mutate(account_id, |a| a.realname = value.clone())
    }

    fn mutate(&self, account_id: &str, f: impl FnOnce(&mut IrcAccountConfig)) -> Result<bool> {
        let mut irc = self.irc.lock().unwrap();
        match irc.get_mut(account_id) {
            None => Ok(false),
            Some(a) => {
                f(a);
                self.persist(&irc, &self.discord.lock().unwrap(), &self.sneedchat.lock().unwrap(), &self.matrix.lock().unwrap(), &self.kick.lock().unwrap())?;
                Ok(true)
            }
        }
    }
}

/// `state` ("connected"/"connecting"/"disconnected") comes from the
/// runtime's live connection tracking, not from AccountStore, which only
/// knows the persisted config - see runtime.rs.
/// The three positions an account's routing can be in, as the window shows
/// them: none, the service tunnel (the connection and the media the daemon
/// fetches for it), or strict (that, and everything the window loads).
pub fn route_level(use_tor: bool, strict: bool) -> String {
    match (use_tor, strict) {
        (true, true) => "strict",
        (true, false) => "service",
        _ => "clearnet",
    }
    .to_string()
}

pub fn irc_account_to_json(a: &IrcAccountConfig, state: &str) -> Account {
    let id = a.account_id();
    Account {
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a.display_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone()),
        id,
        service: "irc".to_string(),
        state: state.to_string(),
        autojoin: a.autojoin.clone(),
        has_nickserv_password: a.nickserv_password.is_some(),
        sasl_enabled: a.sasl,
        sasl_username: a.sasl_user.clone().unwrap_or_default(),
        allow_plaintext_sasl: a.allow_plaintext_sasl,
        reconnect_for_sasl: a.reconnect_for_sasl,
        sasl_mechanism: a.sasl_mechanism.clone().unwrap_or_default(),
        has_sasl_certificate: a.sasl_cert_path.as_deref().is_some_and(|p| !p.is_empty()),
        // Filled in by Runtime::list_accounts, which is the only place that
        // can see a live connection.
        current_nick: String::new(),
        // Filled in by Runtime::list_accounts, which can see the store these
        // live in; the constructors here only ever see one account's config.
        highlight_keywords: Vec::new(),
        ssl: a.ssl,
        has_password: a.password.as_deref().is_some_and(|p| !p.is_empty()),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: a.tor_proxy.clone(),
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Discord has none of IRC's autojoin/SASL/NickServ concepts - those
/// fields are just left at their zero values so the shared Account shape
/// (which the frontend renders generically) stays valid.
pub fn discord_account_to_json(a: &DiscordAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "discord".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a.display_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| a.username.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        // Filled in by Runtime::list_accounts, which can see the store these
        // live in; the constructors here only ever see one account's config.
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: !a.token.is_empty(),
        avatar_url: a.avatar_url.clone(),
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Sneedchat has none of IRC's autojoin/SASL/NickServ concepts either -
/// same zero-value convention as discord_account_to_json.
pub fn sneedchat_account_to_json(a: &SneedChatAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "sneedchat".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a.display_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| a.username.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        // Filled in by Runtime::list_accounts, which can see the store these
        // live in; the constructors here only ever see one account's config.
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: !a.password.is_empty(),
        avatar_url: None,
        sneedchat_rooms: a.rooms.iter().map(|r| crate::model::SneedChatRoomInfo { id: r.id.clone(), name: r.name.clone() }).collect(),
        tor_mode: Some(a.tor_mode.clone()),
        tor_proxy: a.proxy.clone(),
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Kick, like the others, has none of IRC's autojoin/SASL/NickServ concepts.
///
/// `has_password` is the one field carrying real information here, and it is
/// the answer to a question a Kick account genuinely has both answers to:
/// whether this one is signed in. A signed-out account is not broken or
/// half-configured - it reads every channel it watches - so the client shows
/// it as an ordinary connected account and only sending says otherwise.
pub fn kick_account_to_json(a: &KickAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "kick".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a.display_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| a.username.clone()),
        state: state.to_string(),
        // The watched channels are deliberately not reported as `autojoin`.
        // That field is IRC's comma-separated string with IRC's meaning, and
        // the client offers an edit box for it; a Kick channel list is added
        // to by watching a streamer and taken from by closing the buffer.
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        // Filled in by Runtime::list_accounts, which can see the store these
        // live in; the constructors here only ever see one account's config.
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.token.as_deref().is_some_and(|t| !t.is_empty()),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Steam has none of IRC's concepts either. What it has that the others
/// have too is a name to show, and whether it is signed in: `has_password`
/// says there is a token, which is what "signed in" means for an account that
/// never keeps a password.
///
/// `persona_name` is what Steam calls the account, learned on connecting; the
/// sign-in name is shown until then.
pub fn steam_account_to_json(a: &SteamAccountConfig, state: &str, persona_name: Option<&str>) -> Account {
    Account {
        id: a.account_id(),
        service: "steam".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| persona_name.filter(|n| !n.is_empty()).map(str::to_string))
            .unwrap_or_else(|| a.username.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: !a.refresh_token.is_empty(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Twitch has none of IRC's concepts either. `has_password` says there is a
/// token, which is what "signed in" means for an account that never keeps a
/// password; an anonymous reader has none and says so.
pub fn twitch_account_to_json(a: &TwitchAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "twitch".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| if a.anonymous { "Anonymous".to_string() } else { a.login.clone() }),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: !a.web_token.is_empty(),
        moderation: crate::backend::twitch::auth::has_moderation(&a.scopes),
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Telegram has none of IRC's concepts either. `has_password` says there is a sign-in behind the account, which is
/// what "signed in" means for one that never keeps a password.
pub fn telegram_account_to_json(a: &TelegramAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "telegram".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.name.clone()).filter(|s| !s.is_empty()))
            .or_else(|| a.username.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.phone.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Stoat has none of IRC's concepts either. `has_password` says there is a sign-in behind the account.
pub fn stoat_account_to_json(a: &StoatAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "stoat".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.username.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Nor has Fluxer. `has_password` says there is a sign-in behind the account.
pub fn fluxer_account_to_json(a: &FluxerAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "fluxer".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.username.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        disconnected: false,
        stop_reason: String::new(),
        reactions: false,
    }
}

/// Nor has Mattermost. `has_password` says there is a sign-in behind the account.
pub fn mattermost_account_to_json(a: &MattermostAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "mattermost".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.username.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        disconnected: false,
        stop_reason: String::new(),
        reactions: false,
    }
}

/// Slack has none of IRC's concepts either. `has_password` says there is a session behind the account; the sidebar
/// names it by the workspace and the person's handle.
pub fn slack_account_to_json(a: &SlackAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "slack".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(match (a.team_name.is_empty(), a.username.is_empty()) {
                (false, false) => format!("{} ({})", a.team_name, a.username),
                (false, true) => a.team_name.clone(),
                _ => a.username.clone(),
            }).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: a.username.clone(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        disconnected: false,
        stop_reason: String::new(),
        reactions: false,
    }
}

/// Google Chat has none of IRC's concepts. `has_password` says there is a session behind the account.
pub fn googlechat_account_to_json(a: &GoogleChatAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "googlechat".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.email.clone()).filter(|s| !s.is_empty()))
            .or_else(|| Some(a.name.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: a.name.clone(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        disconnected: false,
        stop_reason: String::new(),
        reactions: false,
    }
}

/// XMPP has none of IRC's concepts either. `has_password` says there is a sign-in behind the account.
pub fn xmpp_account_to_json(a: &XmppAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "xmpp".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| a.jid.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: if state == "auth_failed" { crate::backend::xmpp::connect::stop_reason(&a.account_id()) } else { String::new() },
    }
}

/// Signal has none of IRC's concepts either. `has_password` says there is a link behind the account.
pub fn signal_account_to_json(a: &SignalAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "signal".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.masked_number()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.aci.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: a.is_signed_in(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: false,
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

pub fn rocketchat_account_to_json(a: &RocketChatAccountConfig, state: &str) -> Account {
    Account {
        id: a.account_id(),
        service: "rocketchat".to_string(),
        status: a.default_status.clone().unwrap_or_else(|| "online".to_string()),
        status_text: String::new(),
        auto_idle: false,
        display_name: a
            .display_name
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| Some(a.username.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: a.username.clone(),
        highlight_keywords: Vec::new(),
        ssl: a.server_url.starts_with("https://"),
        has_password: a.is_signed_in(),
        avatar_url: if !a.username.is_empty() && !a.server_url.is_empty() {
            Some(format!("{}/avatar/{}", a.server_url.trim_end_matches('/'), a.username))
        } else {
            None
        },
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup: a.e2ee_passphrase.as_deref().is_some_and(|s| !s.is_empty()),
        rtc_focus_url: None,
        sliding_sync: false,
        dehydration: false,
        web_session: false,
        moderation: false,
        reactions: true,
        disconnected: false,
        stop_reason: String::new(),
    }
}

/// Matrix has none of IRC's autojoin/SASL/NickServ concepts either - same
/// zero-value convention as discord_account_to_json/sneedchat_account_to_json.
/// `has_key_backup` comes from the caller (Runtime::list_accounts) rather
/// than being derivable from `a` alone - it reflects live in-memory
/// BackupMachine state (see runtime.rs's matrix_backup_enabled), not
/// anything persisted in MatrixAccountConfig.
pub fn matrix_account_to_json(a: &MatrixAccountConfig, state: &str, has_key_backup: bool) -> Account {
    Account {
        id: a.account_id(),
        service: "matrix".to_string(),
        status: "online".to_string(),
        status_text: String::new(),
        auto_idle: false,
        display_name: a.display_name.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| a.user_id.clone()),
        state: state.to_string(),
        autojoin: String::new(),
        has_nickserv_password: false,
        sasl_enabled: false,
        sasl_username: String::new(),
        allow_plaintext_sasl: false,
        reconnect_for_sasl: false,
        sasl_mechanism: String::new(),
        has_sasl_certificate: false,
        current_nick: String::new(),
        // Filled in by Runtime::list_accounts, which can see the store these
        // live in; the constructors here only ever see one account's config.
        highlight_keywords: Vec::new(),
        ssl: true,
        has_password: !a.password.is_empty(),
        avatar_url: None,
        sneedchat_rooms: Vec::new(),
        tor_mode: None,
        tor_proxy: None,
        use_tor: a.use_tor,
        route_level: route_level(a.use_tor, a.strict_route),
        has_key_backup,
        rtc_focus_url: a.rtc_focus_url.clone(),
        sliding_sync: a.prefer_sliding_sync,
        dehydration: a.dehydration_enabled,
        web_session: false,
        moderation: false,
        reactions: false,
        disconnected: false,
        stop_reason: String::new(),
    }
}

#[cfg(test)]
mod display_name_tests {
    /// Saved Sneedchat accounts carry the onion address as their host, and
    /// all of them now start on the open internet: the address has to follow
    /// the choice rather than the stored host.
    #[test]
    fn a_sneedchat_account_reaches_the_address_its_tor_choice_implies() {
        let mut config: super::SneedChatAccountConfig =
            serde_json::from_value(serde_json::json!({ "username": "u", "password": "" })).unwrap();
        assert!(!config.use_tor, "the open internet unless asked");
        assert_eq!(config.site_host(), "kiwifarms.st");
        config.use_tor = true;
        assert_eq!(config.site_host(), crate::backend::sneedchat::DEFAULT_ONION);
        config.host = "kiwifarms.st".to_string();
        assert_eq!(config.site_host(), crate::backend::sneedchat::DEFAULT_ONION, "Tor means the onion");
        config.host = "example.test".to_string();
        assert_eq!(config.site_host(), "example.test", "a host of somebody's own is left alone");
    }

    use super::*;

    fn store(name: &str) -> AccountStore {
        let path = std::env::temp_dir().join(format!("nobilis-names-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        AccountStore::open(path).expect("accounts")
    }

    /// The rename used to reach IRC and Discord only - `mutate` knows about
    /// IrcAccountConfig and nothing else - so on the other three services
    /// typing a name into the box did nothing and said nothing.
    #[test]
    fn every_service_can_be_renamed_locally() {
        let store = store("all-services");
        store.add_kick(KickAccountConfig { username: "kotbarsik".into(), ..Default::default() }).expect("kick");
        let kick = "kick:kotbarsik";
        assert!(store.set_display_name(kick, "You").expect("set"));
        assert_eq!(store.display_name_override(kick).as_deref(), Some("You"));
        assert_eq!(kick_account_to_json(&store.get_kick(kick).unwrap(), "connected").display_name, "You");

        // And clearing it puts the service's own name back rather than
        // leaving an empty label.
        assert!(store.set_display_name(kick, "").expect("clear"));
        assert_eq!(store.display_name_override(kick), None);
        assert_eq!(kick_account_to_json(&store.get_kick(kick).unwrap(), "connected").display_name, "kotbarsik");
    }

    #[test]
    fn renaming_something_that_is_not_there_says_so() {
        let store = store("missing");
        assert!(!store.set_display_name("kick:nobody", "You").expect("set"));
    }
}

#[cfg(test)]
mod steam_account_tests {
    use super::*;

    fn store(name: &str) -> (AccountStore, PathBuf) {
        let path = std::env::temp_dir().join(format!("nobilis-steam-accounts-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (AccountStore::open(path.clone()).expect("accounts"), path)
    }

    fn account(name: &str, token: &str) -> SteamAccountConfig {
        SteamAccountConfig { username: name.into(), steamid: 76561197960287930, refresh_token: token.into(), session: "chat".into(), ..Default::default() }
    }

    #[test]
    fn a_steam_account_survives_a_restart_with_its_token_and_not_a_password() {
        let (s, path) = store("restart");
        s.add_steam(account("Someone", "eyJ.token")).unwrap();
        let text = crate::vault::testing::read_text(&path, crate::vault::label::ACCOUNTS);
        assert!(text.contains("[[steam_account]]"), "{text}");
        assert!(text.contains("eyJ.token"));
        assert!(!text.to_lowercase().contains("password"), "no password is ever written: {text}");

        let reopened = AccountStore::open(path.clone()).unwrap();
        let got = reopened.get_steam("steam:someone").expect("found under its lower-case id");
        assert_eq!((got.username.as_str(), got.steamid, got.refresh_token.as_str()), ("someone", 76561197960287930, "eyJ.token"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_name_is_how_steam_reads_it_so_two_spellings_are_one_account() {
        let (s, path) = store("case");
        s.add_steam(account("Someone", "a")).unwrap();
        s.add_steam(account("  SOMEONE ", "b")).unwrap();
        assert_eq!(s.all_steam().len(), 1);
        assert_eq!(s.get_steam("steam:someone").unwrap().refresh_token, "b");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn signing_in_again_keeps_the_route_and_the_local_name() {
        let (s, path) = store("relogin");
        s.add_steam(account("someone", "old")).unwrap();
        s.set_route_level("steam:someone", "strict").unwrap();
        s.set_display_name("steam:someone", "Me on Steam").unwrap();
        s.add_steam(account("someone", "new")).unwrap();
        let got = s.get_steam("steam:someone").unwrap();
        assert_eq!(got.refresh_token, "new");
        assert!(got.use_tor && got.strict_route, "a re-login must not send a routed account out directly");
        assert_eq!(s.route_level_of("steam:someone").as_deref(), Some("strict"));
        assert_eq!(s.display_name_override("steam:someone").as_deref(), Some("Me on Steam"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn removing_a_steam_account_takes_it_and_only_it() {
        let (s, path) = store("remove");
        s.add_steam(account("one", "a")).unwrap();
        s.add_steam(account("two", "b")).unwrap();
        assert!(s.remove("steam:one").unwrap());
        assert!(!s.remove("steam:one").unwrap());
        assert!(s.get_steam("steam:one").is_none());
        assert!(s.get_steam("steam:two").is_some());
        assert!(AccountStore::open(path.clone()).unwrap().get_steam("steam:one").is_none(), "the file forgot too");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_account_is_listed_with_a_name_and_whether_it_is_signed_in() {
        let mut a = account("someone", "tok");
        let listed = steam_account_to_json(&a, "connected", None);
        assert_eq!((listed.service.as_str(), listed.id.as_str(), listed.display_name.as_str()), ("steam", "steam:someone", "someone"));
        assert!(listed.has_password, "a token is what being signed in means");
        // Steam's name for the account stands in until the person picks one.
        assert_eq!(steam_account_to_json(&a, "connected", Some("Some One")).display_name, "Some One");
        a.display_name = Some("Mine".into());
        assert_eq!(steam_account_to_json(&a, "connected", Some("Some One")).display_name, "Mine");
        a.refresh_token.clear();
        assert!(!steam_account_to_json(&a, "disconnected", None).has_password);
    }

    #[test]
    fn a_steam_account_does_not_disturb_the_others_in_the_file() {
        let (s, path) = store("others");
        s.add_kick(KickAccountConfig { username: "streamer".into(), ..Default::default() }).unwrap();
        s.add_steam(account("someone", "tok")).unwrap();
        s.add_kick(KickAccountConfig { username: "streamer".into(), channels: vec!["x".into()], ..Default::default() }).unwrap();
        let reopened = AccountStore::open(path.clone()).unwrap();
        assert_eq!(reopened.get_kick("kick:streamer").unwrap().channels, vec!["x".to_string()]);
        assert!(reopened.get_steam("steam:someone").is_some(), "writing another service's account kept this one");
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod twitch_account_tests {
    use super::*;

    fn store(name: &str) -> AccountStore {
        let path = std::env::temp_dir().join(format!("nobilis-twitch-accounts-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        AccountStore::open(path).unwrap()
    }

    fn account(login: &str, access: &str) -> TwitchAccountConfig {
        TwitchAccountConfig { login: login.into(), user_id: "42".into(), access_token: access.into(), refresh_token: "ref".into(), expires_at: 1000, scopes: vec!["chat:read".into()], ..Default::default() }
    }

    #[test]
    fn a_twitch_account_survives_a_restart_with_its_tokens() {
        let s = store("restart");
        s.add_twitch(account("Someone", "acc")).unwrap();
        let text = crate::vault::testing::read_text(s.path_for_tests(), crate::vault::label::ACCOUNTS);
        assert!(text.contains("[[twitch_account]]"), "{text}");
        let reopened = AccountStore::open(s.path_for_tests().to_path_buf()).unwrap();
        let got = reopened.get_twitch("twitch:someone").expect("found under its lower-case id");
        assert_eq!((got.login.as_str(), got.user_id.as_str(), got.access_token.as_str(), got.scopes.len()), ("someone", "42", "acc", 1));
        assert!(got.is_signed_in());
    }

    #[test]
    fn an_anonymous_reader_has_an_id_no_login_can_have() {
        let s = store("anon");
        let saved = s.add_twitch(TwitchAccountConfig { anonymous: true, ..Default::default() }).unwrap();
        assert_eq!(saved.account_id(), TWITCH_ANONYMOUS_ID);
        assert!(!saved.is_signed_in());
        assert!(!TWITCH_ANONYMOUS_ID.trim_start_matches("twitch:").chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let json = twitch_account_to_json(&saved, "connected");
        assert_eq!((json.service.as_str(), json.display_name.as_str(), json.has_password), ("twitch", "Anonymous", false));
    }

    #[test]
    fn signing_in_again_keeps_the_route_the_name_and_the_open_channels() {
        let s = store("again");
        s.add_twitch(account("someone", "old")).unwrap();
        s.mutate_twitch("twitch:someone", |a| {
            a.channels = vec!["xqc".into()];
            a.display_name = Some("Mine".into());
        })
        .unwrap();
        s.set_route_level("twitch:someone", "strict").unwrap();
        let again = s.add_twitch(account("SOMEONE", "new")).unwrap();
        assert_eq!(s.all_twitch().len(), 1, "the same login is the same account");
        assert_eq!((again.access_token.as_str(), again.channels.clone(), again.display_name.clone()), ("new", vec!["xqc".to_string()], Some("Mine".to_string())));
        assert!(again.strict_route && again.use_tor, "a sign-in does not take a route away");
    }

    #[test]
    fn removing_a_twitch_account_removes_it_from_the_file() {
        let s = store("remove");
        s.add_twitch(account("someone", "acc")).unwrap();
        assert!(s.remove("twitch:someone").unwrap());
        assert!(s.get_twitch("twitch:someone").is_none());
        let reopened = AccountStore::open(s.path_for_tests().to_path_buf()).unwrap();
        assert!(reopened.all_twitch().is_empty());
    }
}

#[cfg(test)]
mod telegram_account_tests {
    use super::*;

    fn store(name: &str) -> (AccountStore, PathBuf) {
        let path = std::env::temp_dir().join(format!("nobilis-telegram-accounts-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (AccountStore::open(path.clone()).unwrap(), path)
    }

    fn account(user_id: i64) -> TelegramAccountConfig {
        TelegramAccountConfig { api_id: 12345, api_hash: "abcdef".into(), phone: "+15551234567".into(), user_id, name: "Some One".into(), username: Some("someone".into()), ..Default::default() }
    }

    #[test]
    fn a_telegram_account_survives_a_restart_without_its_session_in_the_file() {
        let (s, path) = store("restart");
        s.add_telegram(account(777)).unwrap();
        let text = crate::vault::testing::read_text(&path, crate::vault::label::ACCOUNTS);
        assert!(text.contains("[[telegram_account]]"), "{text}");
        assert!(!text.contains("session"), "the session is a file of its own, not a field here: {text}");
        let reopened = AccountStore::open(path.clone()).unwrap();
        let got = reopened.get_telegram("telegram:777").expect("found under the id built from Telegram's number");
        assert_eq!((got.api_id, got.api_hash.as_str(), got.phone.as_str(), got.username.as_deref()), (12345, "abcdef", "+15551234567", Some("someone")));
        assert!(got.is_signed_in());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn signing_in_again_keeps_what_the_person_set_up_and_removing_takes_only_that_account() {
        let (s, path) = store("again");
        s.add_telegram(account(1)).unwrap();
        s.add_telegram(account(2)).unwrap();
        s.set_route_level("telegram:1", "strict").unwrap();
        s.set_display_name("telegram:1", "Me on Telegram").unwrap();
        s.add_telegram(TelegramAccountConfig { name: "Renamed".into(), ..account(1) }).unwrap();
        let got = s.get_telegram("telegram:1").unwrap();
        assert_eq!((got.name.as_str(), got.display_name.as_deref(), got.strict_route), ("Renamed", Some("Me on Telegram"), true));
        assert_eq!(s.route_level_of("telegram:1").as_deref(), Some("strict"));
        assert_eq!(s.all_telegram().len(), 2);
        assert!(s.remove("telegram:1").unwrap());
        assert!(!s.remove("telegram:1").unwrap());
        assert!(s.get_telegram("telegram:2").is_some());
        assert!(AccountStore::open(path.clone()).unwrap().get_telegram("telegram:1").is_none(), "the file forgot too");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_listed_account_is_named_for_the_person_and_says_it_is_signed_in() {
        let listed = telegram_account_to_json(&account(5), "connected");
        assert_eq!((listed.service.as_str(), listed.id.as_str(), listed.display_name.as_str(), listed.has_password), ("telegram", "telegram:5", "Some One", true));
        let unnamed = telegram_account_to_json(&TelegramAccountConfig { name: String::new(), username: None, ..account(5) }, "connected");
        assert_eq!(unnamed.display_name, "+15551234567");
    }
}

#[cfg(test)]
mod stoat_account_tests {
    use super::*;

    fn store(name: &str) -> (AccountStore, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nobilis-stoat-accounts-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (AccountStore::open(path.clone()).unwrap(), path)
    }

    fn account(user: &str) -> StoatAccountConfig {
        StoatAccountConfig { instance: "https://api.stoat.chat".into(), user_id: user.into(), username: "someone#0001".into(), token: "secret-token".into(), session_id: "01SESSION".into(), ..Default::default() }
    }

    #[test]
    fn a_stoat_account_survives_a_restart_and_is_found_by_the_id_built_from_stoats() {
        let (s, path) = store("restart");
        s.add_stoat(account("01USER")).unwrap();
        let text = crate::vault::testing::read_text(&path, crate::vault::label::ACCOUNTS);
        assert!(text.contains("[[stoat_account]]"), "{text}");
        let reopened = AccountStore::open(path.clone()).unwrap();
        let got = reopened.get_stoat("stoat:01USER").expect("found");
        assert_eq!((got.instance.as_str(), got.token.as_str(), got.session_id.as_str()), ("https://api.stoat.chat", "secret-token", "01SESSION"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn signing_in_again_keeps_what_the_person_set_and_removing_forgets() {
        let (s, path) = store("again");
        s.add_stoat(account("01A")).unwrap();
        s.add_stoat(account("01B")).unwrap();
        s.set_route_level("stoat:01A", "strict").unwrap();
        s.set_display_name("stoat:01A", "Me on Stoat").unwrap();
        s.add_stoat(StoatAccountConfig { token: "newer".into(), ..account("01A") }).unwrap();
        let got = s.get_stoat("stoat:01A").unwrap();
        assert_eq!((got.token.as_str(), got.display_name.as_deref(), got.strict_route), ("newer", Some("Me on Stoat"), true));
        assert_eq!(s.route_level_of("stoat:01A").as_deref(), Some("strict"));
        assert_eq!(s.all_stoat().len(), 2);
        assert!(s.remove("stoat:01A").unwrap());
        assert!(!s.remove("stoat:01A").unwrap());
        assert!(s.get_stoat("stoat:01B").is_some());
        assert!(AccountStore::open(path.clone()).unwrap().get_stoat("stoat:01A").is_none(), "the file forgot too");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_listing_says_what_the_account_is_called_and_that_there_is_a_sign_in_behind_it() {
        let listed = stoat_account_to_json(&account("01C"), "connected");
        assert_eq!((listed.service.as_str(), listed.id.as_str(), listed.display_name.as_str(), listed.has_password), ("stoat", "stoat:01C", "someone#0001", true));
        let named = stoat_account_to_json(&StoatAccountConfig { display_name: Some("Me".into()), ..account("01C") }, "connected");
        assert_eq!(named.display_name, "Me");
        let signed_out = stoat_account_to_json(&StoatAccountConfig { token: String::new(), ..account("01C") }, "connected");
        assert!(!signed_out.has_password);
    }
}

#[cfg(test)]
mod xmpp_account_tests {
    use super::*;

    fn store(name: &str) -> (AccountStore, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nobilis-xmpp-accounts-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (AccountStore::open(path.clone()).unwrap(), path)
    }

    fn account(jid: &str) -> XmppAccountConfig {
        XmppAccountConfig { jid: jid.into(), password: "hunter2".into(), host: "xmpp.example.org".into(), port: 5222, security: "starttls".into(), ..Default::default() }
    }

    #[test]
    fn an_xmpp_account_survives_a_restart_and_is_found_by_its_jid() {
        let (s, path) = store("restart");
        s.add_xmpp(XmppAccountConfig { ca_pem: "-----BEGIN CERTIFICATE-----\nAA\n-----END CERTIFICATE-----\n".into(), pin_sha256: "ab".repeat(32), ..account("alice@example.org") }).unwrap();
        let text = crate::vault::testing::read_text(&path, crate::vault::label::ACCOUNTS);
        assert!(text.contains("[[xmpp_account]]"), "{text}");
        let got = AccountStore::open(path.clone()).unwrap().get_xmpp("xmpp:alice@example.org").expect("found");
        assert_eq!((got.host.as_str(), got.port, got.security.as_str(), got.pin_sha256.len(), got.ca_pem.contains("BEGIN")), ("xmpp.example.org", 5222, "starttls", 64, true));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn adding_the_same_address_again_keeps_the_resource_the_route_and_the_name() {
        let (s, path) = store("again");
        s.add_xmpp(XmppAccountConfig { resource: "moho.abcd2345".into(), ..account("a@example.org") }).unwrap();
        s.add_xmpp(account("b@example.org")).unwrap();
        s.set_route_level("xmpp:a@example.org", "strict").unwrap();
        s.set_display_name("xmpp:a@example.org", "Work").unwrap();
        s.add_xmpp(XmppAccountConfig { password: "new password".into(), ..account("a@example.org") }).unwrap();
        let got = s.get_xmpp("xmpp:a@example.org").unwrap();
        assert_eq!((got.password.as_str(), got.resource.as_str(), got.display_name.as_deref(), got.strict_route), ("new password", "moho.abcd2345", Some("Work"), true));
        assert_eq!(s.route_level_of("xmpp:a@example.org").as_deref(), Some("strict"));
        assert_eq!(s.all_xmpp().len(), 2);
        assert!(s.remove("xmpp:a@example.org").unwrap());
        assert!(!s.remove("xmpp:a@example.org").unwrap());
        assert!(AccountStore::open(path.clone()).unwrap().get_xmpp("xmpp:a@example.org").is_none(), "the file forgot too");
        assert!(s.get_xmpp("xmpp:b@example.org").is_some());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_listing_names_the_service_and_the_account_and_says_there_is_a_sign_in() {
        let listed = xmpp_account_to_json(&account("alice@example.org"), "connected");
        assert_eq!((listed.service.as_str(), listed.id.as_str(), listed.display_name.as_str(), listed.has_password), ("xmpp", "xmpp:alice@example.org", "alice@example.org", true));
        let named = xmpp_account_to_json(&XmppAccountConfig { display_name: Some("Me".into()), ..account("alice@example.org") }, "connected");
        assert_eq!(named.display_name, "Me");
        assert_eq!(crate::model::service_of("xmpp:alice@example.org"), "xmpp");
    }
}

#[cfg(test)]
mod signal_account_tests {
    use super::*;

    fn store(name: &str) -> (AccountStore, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("nobilis-signal-accounts-{name}-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (AccountStore::open(path.clone()).unwrap(), path)
    }

    fn account(aci: &str) -> SignalAccountConfig {
        SignalAccountConfig { aci: aci.into(), pni: "00000000-0000-4000-8000-0000000000aa".into(), number: "+15550100123".into(), device_id: 2, device_name: "moho (linux)".into(), ..Default::default() }
    }

    #[test]
    fn a_signal_account_survives_a_restart_and_is_found_by_the_id_built_from_its_aci() {
        let (s, path) = store("restart");
        s.add_signal(account("11111111-1111-4111-8111-111111111111")).unwrap();
        let text = crate::vault::testing::read_text(&path, crate::vault::label::ACCOUNTS);
        assert!(text.contains("[[signal_account]]"), "{text}");
        let reopened = AccountStore::open(path.clone()).unwrap();
        let got = reopened.get_signal("signal:11111111-1111-4111-8111-111111111111").expect("found");
        assert_eq!((got.device_id, got.device_name.as_str()), (2, "moho (linux)"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn linking_again_keeps_what_the_person_set_and_removing_forgets() {
        let (s, path) = store("again");
        s.add_signal(account("a")).unwrap();
        s.add_signal(account("b")).unwrap();
        s.set_route_level("signal:a", "strict").unwrap();
        s.set_display_name("signal:a", "Me on Signal").unwrap();
        s.add_signal(SignalAccountConfig { device_id: 3, ..account("a") }).unwrap();
        let got = s.get_signal("signal:a").unwrap();
        assert_eq!((got.device_id, got.display_name.as_deref(), got.strict_route), (3, Some("Me on Signal"), true));
        assert_eq!(s.route_level_of("signal:a").as_deref(), Some("strict"));
        assert_eq!(s.all_signal().len(), 2);
        assert!(s.remove("signal:a").unwrap());
        assert!(!s.remove("signal:a").unwrap());
        assert!(s.get_signal("signal:b").is_some());
        assert!(AccountStore::open(path.clone()).unwrap().get_signal("signal:a").is_none(), "the file forgot too");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_listing_never_reads_the_number_out() {
        let listed = signal_account_to_json(&account("c"), "connected");
        assert_eq!((listed.service.as_str(), listed.id.as_str(), listed.has_password), ("signal", "signal:c", true));
        assert_eq!(listed.display_name, "+15•••••••23");
        assert!(!listed.display_name.contains("0100"));
        let named = signal_account_to_json(&SignalAccountConfig { display_name: Some("Me".into()), ..account("c") }, "connected");
        assert_eq!(named.display_name, "Me");
        let unlinked = signal_account_to_json(&SignalAccountConfig { device_id: 0, ..account("c") }, "connected");
        assert!(!unlinked.has_password);
    }

    #[test]
    fn a_short_number_is_hidden_whole() {
        assert_eq!(mask_number(""), "");
        assert_eq!(mask_number("+1234"), "•••••");
        assert_eq!(mask_number("+4915112345678"), "+49•••••••••78");
    }
}

#[cfg(test)]
mod has_account_tests {
    use super::*;

    #[test]
    fn every_service_s_account_is_known_so_its_conversations_are_put_back_at_start() {
        let path = std::env::temp_dir().join(format!("nobilis-has-account-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let s = AccountStore::open(path.clone()).unwrap();
        let ids = [
            s.add_steam(SteamAccountConfig { username: "steamer".into(), ..Default::default() }).unwrap().account_id(),
            s.add_twitch(TwitchAccountConfig { login: "twitcher".into(), ..Default::default() }).unwrap().account_id(),
            s.add_telegram(TelegramAccountConfig { user_id: 42, ..Default::default() }).unwrap().account_id(),
            s.add_stoat(StoatAccountConfig { user_id: "01STOAT".into(), ..Default::default() }).unwrap().account_id(),
            s.add_fluxer(FluxerAccountConfig { user_id: "1501314428688990000".into(), ..Default::default() }).unwrap().account_id(),
            s.add_xmpp(XmppAccountConfig { jid: "alice@example.org".into(), ..Default::default() }).unwrap().account_id(),
            s.add_signal(SignalAccountConfig { aci: "00000000-0000-4000-8000-000000000009".into(), ..Default::default() }).unwrap().account_id(),
        ];
        for id in &ids {
            assert!(s.has_account(id), "{id} is not known, so the layout restore drops its conversations");
        }
        assert!(!s.has_account("xmpp:nobody@example.org"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn disconnected_state_survives_a_restart_and_clears_on_reconnect_or_remove() {
        let path = std::env::temp_dir().join(format!("nobilis-disconnected-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let s = AccountStore::open(path.clone()).unwrap();
        let a = s.add_kick(KickAccountConfig { username: "alpha".into(), ..Default::default() }).unwrap().account_id();
        let b = s.add_kick(KickAccountConfig { username: "beta".into(), ..Default::default() }).unwrap().account_id();

        assert!(!s.is_disconnected(&a));
        assert!(!s.set_disconnected("kick:missing", true).unwrap());
        assert!(s.set_disconnected(&a, true).unwrap());
        assert!(s.is_disconnected(&a));
        assert!(!s.is_disconnected(&b));

        // Persists across reopen (daemon reboot).
        let reopened = AccountStore::open(path.clone()).unwrap();
        assert!(reopened.is_disconnected(&a));
        assert!(!reopened.is_disconnected(&b));

        // Reconnecting clears the flag and persists.
        assert!(reopened.set_disconnected(&a, false).unwrap());
        let reopened2 = AccountStore::open(path.clone()).unwrap();
        assert!(!reopened2.is_disconnected(&a));

        // Removing a disconnected account drops its disconnected entry too.
        assert!(reopened2.set_disconnected(&b, true).unwrap());
        assert!(reopened2.remove(&b).unwrap());
        let reopened3 = AccountStore::open(path.clone()).unwrap();
        assert!(!reopened3.is_disconnected(&b));

        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod sealed_at_rest_tests {
    use super::*;

    /// #357: an accounts.toml from before sealing is read, sealed in place, and reads the same after.
    #[test]
    fn a_plaintext_accounts_file_is_sealed_on_first_load_and_keeps_every_account() {
        let dir = std::env::temp_dir().join(format!("nobilis-accounts-sealed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("accounts.toml");
        // What an older version wrote: the same file, in plain TOML.
        let plain = {
            let s = AccountStore::open(dir.join("scratch.toml")).unwrap();
            s.add_stoat(StoatAccountConfig { instance: "https://api.stoat.chat".into(), user_id: "01USER".into(), token: "hunter2-token".into(), session_id: "01SESSION".into(), ..Default::default() }).unwrap();
            crate::vault::testing::read_text(&dir.join("scratch.toml"), crate::vault::label::ACCOUNTS)
        };
        std::fs::write(&path, &plain).unwrap();

        let first = AccountStore::open(path.clone()).unwrap();
        assert_eq!(first.get_stoat("stoat:01USER").unwrap().token, "hunter2-token");
        let on_disk = std::fs::read(&path).unwrap();
        assert!(crate::vault::is_sealed(&on_disk), "sealed on first load");
        assert!(!on_disk.windows(7).any(|w| w == b"hunter2"), "the token is not on disk in the clear");

        // Loading again changes nothing on disk and finds the same account.
        let second = AccountStore::open(path.clone()).unwrap();
        assert_eq!(second.get_stoat("stoat:01USER").unwrap().token, "hunter2-token");
        assert_eq!(std::fs::read(&path).unwrap(), on_disk);

        // A sealed file that was changed is refused rather than read as empty and saved over.
        let mut tampered = on_disk.clone();
        let mid = tampered.len() / 2;
        tampered[mid] ^= 1;
        std::fs::write(&path, &tampered).unwrap();
        assert!(AccountStore::open(path.clone()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), tampered, "left as it was");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn mark_all_in_router_covers_disconnected_routed_accounts_and_tokens() {
        let dir = std::env::temp_dir().join(format!("nobilis-accounts-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = AccountStore::open(dir.join("accounts.toml")).unwrap();
        let routed_discord = store
            .add_discord(DiscordAccountConfig {
                user_id: "111".into(),
                username: "tor-user".into(),
                display_name: None,
                token: "tor-disc-tok".into(),
                avatar_url: None,
                use_tor: true,
                strict_route: false,
            })
            .unwrap();
        let direct_discord = store
            .add_discord(DiscordAccountConfig {
                user_id: "222".into(),
                username: "direct-user".into(),
                display_name: None,
                token: "direct-disc-tok".into(),
                avatar_url: None,
                use_tor: false,
                strict_route: false,
            })
            .unwrap();
        store.set_disconnected(&routed_discord.account_id(), true).unwrap();

        let router = crate::net::route::Router::open(
            dir.join("net.toml"),
            std::sync::Arc::new(crate::net::tor::TorManager::new(&dir)),
            None,
        );
        store.mark_all_in_router(&router);
        assert!(router.routed(&routed_discord.account_id()));
        assert!(router.routed_token("tor-disc-tok"));
        assert!(!router.routed(&direct_discord.account_id()));
        assert!(!router.routed_token("direct-disc-tok"));
        assert!(store.is_routed(&routed_discord.account_id()));
        assert!(!store.is_routed(&direct_discord.account_id()));
        std::fs::remove_dir_all(dir).ok();
    }
}
