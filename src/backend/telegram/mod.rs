//! Telegram, over MTProto, in pure Rust (the `grammers` crates).
//!
//! # How this folder is arranged
//!
//! Built in rounds, as Twitch was (see Gitea issue #26 for the checklist and what has been verified):
//!
//! - this file - the identity moho gives Telegram, and what every other file shares
//! - `session` - what the library remembers between runs, in a private file of its own per account
//! - `link` - one connection to Telegram: the sender pool, the client and the stream of updates
//! - `links` - what a t.me or tg:// link points at, and opening it
//! - `login` - adding an account: phone, code, cloud password
//! - `connect` - an account's connection, kept up and reconnected
//! - `dialogs` - the account's conversations, read when it connects
//! - `history` - a conversation's history, read when it is opened and scrolled back
//! - `markup` - what the message box holds, as plain text and entities
//! - `updates` - what Telegram sends that is not a message: typing, reads on other apps
//! - `send` - saying things: send, answer, edit, delete, typing, read
//! - `media` - pictures, video, files and voice: what a message carries, fetched when it is looked at
//! - `reactions` - the emoji on a message, and the account's own
//! - `pins` - a conversation's pinned messages
//! - `members` - who is in a group
//! - `profile` - the card for a person
//! - `search` - searching on Telegram's side
//! - `polls` - a poll as the conversation's card, voted in from it
//! - `threads` - replies in a thread, and a channel post's comments
//! - `membership` - joining by @name or link, leaving
//! - `chats` - a group or channel's own settings, and making a new one
//! - `admin` - what an administrator may do to a member
//! - `account` - the account itself: its profile, its sessions, whether it shows as online
//! - `notify` - muting a chat on the account
//! - `instant` - an Instant View article as a page of its own
//! - `keyboards` - a bot's inline buttons
//! - `bots` - a bot's command menu
//! - `topics` - a group with Topics as several conversations
//! - `folders` - the account's chat folders, kept in step with moho's categories
//! - `gifs` - saved GIFs and the GIF search
//! - `stickers` - the account's sticker packs, and sending one
//! - `people` - a person met in a group: a conversation with them, blocking, who reacted; forwarding and reporting
//! - `voicechat` - a group's voice chat: joining, video, screen sharing
//! - `calls` - a call with one person: its key, the encryption of its signaling, its stages (nothing here connects)
//! - `calls_flow` - the same with Telegram: calling, ringing, picking up, hanging up
//! - `peers` - a conversation as a buffer: its name, its kind, its heading in the list
//! - `messages` - a message as moho's, with its entities as html
//!
//! # The api_id
//!
//! Telegram gives one `api_id` and `api_hash` to a phone number's owner, and a client sends them with every
//! connection. Moho does not embed one: each account carries its own, typed into the sign-in form, and they are
//! kept with the session like a password. Nothing here logs them.
//!
//! # What moho tells Telegram about itself
//!
//! Telegram lists every session of an account (Settings, Devices) with the app and device each one reported, and
//! treats a stream of unfamiliar sessions as a risk. So the identity is set once, is the same on every connection,
//! and says what this is: the device is "moho" on this operating system, the version is moho's own. A session is
//! saved and reused; nothing here signs in afresh to get over a hiccup.

pub mod account;
pub mod admin;
pub mod bots;
pub mod calls;
pub mod calls_flow;
pub mod chats;
pub mod connect;
pub mod dialogs;
pub mod folders;
pub mod gifs;
pub mod history;
pub mod instant;
pub mod keyboards;
pub mod link;
pub mod links;
pub mod login;
pub mod markup;
pub mod media;
pub mod members;
pub mod membership;
pub mod messages;
pub mod notify;
pub mod people;
pub mod peers;
pub mod pins;
pub mod polls;
pub mod profile;
pub mod reactions;
pub mod search;
pub mod secret;
pub mod secret_flow;
mod secret_tl;
pub mod send;
pub mod stickers;
pub mod threads;
pub mod topics;
pub mod updates;
pub mod voicechat;
pub mod session;

use grammers_mtsender::ConnectionParams;
use std::sync::Arc;

/// What the rest of the daemon needs to act on a connected account: its client, its session (to turn a conversation
/// into something Telegram will accept, an id with the authority to use it) and its own name.
#[derive(Clone)]
pub struct Handle {
    pub client: grammers_client::Client,
    pub session: Arc<session::FileSession>,
    pub own: messages::Own,
    /// What people are called, by Telegram's number for them, so a typing notice can say who. Filled as people are
    /// met in the conversation list and in messages.
    pub names: Arc<std::sync::Mutex<std::collections::HashMap<i64, String>>>,
}

/// The name Telegram shows for this app's sessions: `moho` and the kind of machine it runs on.
pub fn device_model() -> String {
    format!("moho ({} {})", std::env::consts::OS, std::env::consts::ARCH)
}

/// How every connection of an account introduces itself.
///
/// `proxy` is the SOCKS5 address of the account's route (Tor or the proxy in the network settings), if it has one.
pub fn connection_params(proxy: Option<&str>) -> ConnectionParams {
    ConnectionParams {
        device_model: device_model(),
        // Moho's own version, which is the daemon's.
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        proxy_url: proxy.map(str::to_string),
        ..ConnectionParams::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_says_what_this_is_and_is_the_same_each_time() {
        let a = connection_params(None);
        let b = connection_params(None);
        assert!(a.device_model.starts_with("moho ("), "{}", a.device_model);
        assert_eq!((a.device_model.as_str(), a.app_version.as_str()), (b.device_model.as_str(), b.app_version.as_str()));
        assert_eq!(a.app_version, env!("CARGO_PKG_VERSION"));
        assert!(!a.system_version.is_empty() && !a.lang_code.is_empty());
    }
}
