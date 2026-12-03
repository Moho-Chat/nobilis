//! Slack: a workspace's channels and direct messages, over Slack's Web API and its real-time websocket - the same calls
//! Slack's own web app makes, with the session its sign-in page gives a browser.
//!
//! The plan, and what has been checked, is issue #24. In short: an account is a person in one workspace (an Enterprise
//! Grid organisation's workspaces are each an account), named `slack:<team id>:<user id>`. The workspace is a group on
//! the rail; its channels are filed under the person's own sidebar sections, in their order; direct and group messages
//! are under Direct Messages. Replies form threads, which open in the thread panel beside the channel; a reply also sent
//! to the channel is in both.
//!
//! # How this folder is arranged
//!
//! - `api` - the Web API client: the token in the form (never in an address), the `d` cookie, `Retry-After` kept to,
//!   and the refusals that end a session
//! - `login` - adding an account: the session Slack's sign-in page left in the window (`xoxc-` and the `d` cookie), or a
//!   user token (`xoxp-`) pasted
//! - `world` - what the account can see: the workspace, people, conversations, sidebar sections, what is unread
//! - `connect` - an account's connection: `rtm.connect`'s websocket, kept up with pings, made again when it drops, and
//!   stopped - not retried - when Slack has ended the session
//! - `events` - the first load that makes the rail, and what the websocket says after it
//! - `mrkdwn` - Slack's markup as the window's Markdown, and back
//! - `messages` - a message as moho's, a conversation's history, a thread
//! - `send` - saying things: send, files, edit, delete, react, typing, read
//! - `media` - pictures and files: public ones from Slack's image hosts, the workspace's own with the session
//! - `emoji` - Slack's names for emoji, and the workspace's own
//! - `features` - what the workspace's plan lets it do, which decides what the window offers
//! - `drafts` - unsent words, kept on the account for its other apps
//! - `huddles` - who is in a huddle, and the way in to one
//! - `shared` - Slack Connect: what is shared with another organisation, and the invitations to it
//! - `workspaces` - the other workspaces of the same sign-in, added and removed as the person joins and leaves them
//! - `people` - who is in a conversation, presence, profiles, the account's own status, direct messages opened by name
//!
//! # What moho tells Slack about itself
//!
//! The user agent is `moho/<version>`. One websocket per account. The token and cookie live in accounts.toml (owner-only)
//! and in the bodies and headers of requests to Slack; never in an address, a log line or an error.

pub mod api;
pub mod connect;
pub mod drafts;
pub mod emoji;
pub mod events;
pub mod extra;
pub mod features;
pub mod huddles;
pub mod later;
pub mod login;
pub mod manage;
pub mod media;
pub mod messages;
pub mod mrkdwn;
pub mod own;
pub mod people;
pub mod send;
pub mod shared;
pub mod workspaces;
pub mod world;

pub use connect::spawn;

use std::sync::{Arc, Mutex};

/// What the rest of the daemon needs to act on a connected account.
#[derive(Clone)]
pub struct Handle {
    pub account_id: String,
    pub api: Arc<api::Api>,
    pub world: Arc<Mutex<world::World>>,
    /// Lines for the websocket (typing, presence subscriptions), written by the connection that owns it.
    pub socket: tokio::sync::mpsc::UnboundedSender<String>,
}

impl Handle {
    /// The account's own user id.
    pub fn own_id(&self) -> String {
        self.world.lock().unwrap_or_else(|e| e.into_inner()).own_id.clone()
    }
}

/// The account id for a person in a workspace: `slack:<team id>:<user id>`.
pub fn account_id(team_id: &str, user_id: &str) -> String {
    format!("slack:{team_id}:{user_id}")
}

/// What the tokens of a message name, read from what the account knows.
pub struct Named<'a>(pub &'a world::World);

impl mrkdwn::Names for Named<'_> {
    fn user(&self, id: &str) -> Option<String> {
        self.0.users.get(id).map(|u| u.shown())
    }
    fn channel(&self, id: &str) -> Option<String> {
        self.0.conversations.get(id).map(|c| c.name.clone()).filter(|n| !n.is_empty())
    }
    fn group(&self, id: &str) -> Option<String> {
        self.0.groups.get(id).map(|g| g.handle.clone())
    }
}

impl mrkdwn::Ids for Named<'_> {
    fn user_by_name(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        let w = self.0;
        // The handle first (it is unique); then a display name without spaces, where only one person has it.
        if let Some(u) = w.users.values().find(|u| !u.deleted && u.name.to_lowercase() == lower) {
            return Some(u.id.clone());
        }
        let by_display: Vec<&world::User> = w.users.values().filter(|u| !u.deleted && u.display_name.to_lowercase() == lower).collect();
        (by_display.len() == 1).then(|| by_display[0].id.clone())
    }
    fn channel_by_name(&self, name: &str) -> Option<String> {
        self.0.conversations.values().find(|c| !c.is_personal() && c.name == name).map(|c| c.id.clone())
    }
    fn group_by_handle(&self, handle: &str) -> Option<String> {
        self.0.groups.values().find(|g| g.handle == handle).map(|g| g.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_is_named_by_its_workspace_and_its_user() {
        assert_eq!(account_id("T024BE7LD", "U012AB3CD"), "slack:T024BE7LD:U012AB3CD");
        assert_eq!(crate::model::service_of("slack:T024BE7LD:U012AB3CD"), "slack");
    }
}
