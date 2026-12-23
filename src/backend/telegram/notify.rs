//! Muting a conversation on the account itself.
//!
//! Telegram keeps "mute until" per chat with the account, so a chat silenced on the phone is silent here and the
//! other way round. It is read off each dialog and from the update Telegram sends when it changes, and written when
//! the window asks.

use super::peers;
use super::send::{explain, peer_for};
use crate::model::Buffer;
use crate::notify::NotifyLevel;
use crate::state::AppState;
use grammers_client::tl;
use grammers_session::types::PeerId;

/// "Forever", as Telegram's own apps write it.
const FOREVER: i32 = i32::MAX;

/// Whether notification settings say the chat is silent at `now`.
pub fn silent(settings: &tl::enums::PeerNotifySettings, now: i64) -> bool {
    let tl::enums::PeerNotifySettings::Settings(s) = settings;
    s.mute_until.is_some_and(|until| i64::from(until) > now)
}

/// The conversation settings are about: a chat's, or a topic's in a group that has them.
fn remote_of(peer: &tl::enums::NotifyPeer) -> Option<String> {
    match peer {
        tl::enums::NotifyPeer::Peer(p) => Some(peers::remote_id(PeerId::from(p.peer.clone()))),
        tl::enums::NotifyPeer::NotifyForumTopic(t) => Some(super::topics::remote_of(&peers::remote_id(PeerId::from(t.peer.clone())), t.top_msg_id)),
        _ => None,
    }
}

/// A chat's settings changed (on another of the account's apps, or here): the buffer follows.
pub fn changed(state: &AppState, account_id: &str, update: &tl::types::UpdateNotifySettings) {
    let Some(remote) = remote_of(&update.peer) else { return };
    let Some(buffer) = state.runtime.list_buffers().into_iter().find(|b| b.account_id == account_id && b.remote_id.as_deref() == Some(remote.as_str())) else { return };
    let level = level_of(silent(&update.notify_settings, chrono::Utc::now().timestamp()));
    state.runtime.set_notify_level(state, &buffer.id, level, level);
}

/// Mutes a chat, or takes the mute off.
pub async fn set_muted(state: &AppState, buffer: &Buffer, muted: bool) -> Result<(), String> {
    let (handle, peer) = peer_for(state, buffer).await?;
    let settings = tl::types::InputPeerNotifySettings {
        show_previews: None,
        silent: None,
        mute_until: Some(if muted { FOREVER } else { 0 }),
        sound: None,
        stories_muted: None,
        stories_hide_sender: None,
        stories_sound: None,
    };
    // A topic is muted by itself: muting its group would silence every other topic too.
    let peer: tl::enums::InputNotifyPeer = match super::topics::topic_of_buffer(buffer) {
        Some(top_msg_id) => tl::types::InputNotifyForumTopic { peer: peer.into(), top_msg_id }.into(),
        None => tl::types::InputNotifyPeer { peer: peer.into() }.into(),
    };
    handle.client.invoke(&tl::functions::account::UpdateNotifySettings { peer, settings: settings.into() }).await.map_err(|e| explain(&e))?;
    let level = level_of(muted);
    state.runtime.set_notify_level(state, &buffer.id, level, level);
    Ok(())
}

/// A chat's level. Telegram keeps only "mute until" for a chat, so there are
/// two to read - what a timed mute comes to once it ends is the chat's own.
pub fn level_of(silent: bool) -> NotifyLevel {
    if silent {
        NotifyLevel::Mute
    } else {
        NotifyLevel::Default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(mute_until: Option<i32>) -> tl::enums::PeerNotifySettings {
        tl::enums::PeerNotifySettings::Settings(tl::types::PeerNotifySettings {
            show_previews: None,
            silent: None,
            mute_until,
            ios_sound: None,
            android_sound: None,
            other_sound: None,
            stories_muted: None,
            stories_hide_sender: None,
            stories_ios_sound: None,
            stories_android_sound: None,
            stories_other_sound: None,
        })
    }

    #[test]
    fn a_topics_settings_are_the_topics() {
        let channel = tl::enums::Peer::Channel(tl::types::PeerChannel { channel_id: 1234 });
        let group = peers::remote_id(PeerId::from(channel.clone()));
        assert_eq!(remote_of(&tl::types::NotifyPeer { peer: channel.clone() }.into()), Some(group.clone()));
        assert_eq!(remote_of(&tl::types::NotifyForumTopic { peer: channel, top_msg_id: 45 }.into()), Some(format!("{group}:45")));
        assert_eq!(remote_of(&tl::enums::NotifyPeer::NotifyUsers), None);
    }

    #[test]
    fn a_chat_is_silent_until_its_mute_runs_out() {
        assert!(silent(&settings(Some(FOREVER)), 1_790_000_000));
        assert!(silent(&settings(Some(1_790_000_100)), 1_790_000_000));
        assert!(!silent(&settings(Some(1_789_999_000)), 1_790_000_000));
        assert!(!silent(&settings(Some(0)), 1_790_000_000));
        assert!(!silent(&settings(None), 1_790_000_000));
    }
}
