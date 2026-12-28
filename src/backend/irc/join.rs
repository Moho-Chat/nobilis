//! Going into channels: what somebody typed, the autojoin list, and - after a connection was lost - the channels they
//! were in.
//!
//! A server forgets who was where when a connection ends. Only the autojoin list used to be asked for again, so a
//! channel joined by hand stayed on screen looking open after a reconnect, with nobody in it to hear or be heard.

use anyhow::{anyhow, Result};
use irc::client::Sender;
use irc::proto::Command;

use crate::state::AppState;

/// One JOIN: channels with commas between, and their keys the same way.
pub type Join = (String, Option<String>);

/// A line is 512 bytes with its ending; this leaves room for the command.
const MAX_CHANNELS_LEN: usize = 400;

/// "#a,#b key" and what people make of it ("#a, #b", "#a #b") as a server wants it: channels in one word, keys in the
/// next. Handed over whole, a key went out as part of the channel's name (`JOIN :#a key`).
fn parse(arg: &str) -> Option<Join> {
    let mut words = arg.split(|c: char| c.is_whitespace()).filter(|w| !w.is_empty()).peekable();
    let mut channels = Vec::new();
    let mut keys = Vec::new();
    let mut more_channels = true;
    while let Some(word) = words.next() {
        let named = word.trim_start_matches(',').starts_with(['#', '&', '!']);
        let to = if more_channels || named { &mut channels } else { &mut keys };
        to.extend(word.split(',').filter(|p| !p.is_empty()).map(str::to_string));
        more_channels = word.ends_with(',') || words.peek().is_some_and(|w| w.starts_with(','));
    }
    if channels.is_empty() {
        return None;
    }
    Some((channels.join(","), (!keys.is_empty()).then(|| keys.join(","))))
}

/// What to ask for once connected: the autojoin list as it is written, then every channel that was open and is not on it.
fn plan(autojoin: &str, open: Vec<Join>) -> Vec<Join> {
    let mut out: Vec<Join> = parse(autojoin).into_iter().collect();
    let listed: Vec<String> = out.iter().flat_map(|(c, _)| c.split(',')).map(str::to_lowercase).collect();
    let mut plain = String::new();
    for (channel, key) in open.into_iter().filter(|(c, _)| !listed.contains(&c.to_lowercase())) {
        if key.is_some() {
            out.push((channel, key));
            continue;
        }
        if !plain.is_empty() && plain.len() + 1 + channel.len() > MAX_CHANNELS_LEN {
            out.push((std::mem::take(&mut plain), None));
        }
        if !plain.is_empty() {
            plain.push(',');
        }
        plain.push_str(&channel);
    }
    if !plain.is_empty() {
        out.push((plain, None));
    }
    out
}

/// What this account asks for on a connection that has just been made.
pub fn on_connect(state: &AppState, account_id: &str, autojoin: &str) -> Vec<Join> {
    if let Some((channels, Some(keys))) = parse(autojoin) {
        state.runtime.remember_irc_keys(account_id, &channels, &keys);
    }
    plan(autojoin, state.runtime.irc_open_channels(account_id))
}

pub fn send_all(sender: &Sender, joins: &[Join]) {
    for (channels, keys) in joins {
        if let Err(e) = sender.send(Command::JOIN(channels.clone(), keys.clone(), None)) {
            tracing::warn!("joining failed: {e}");
        }
    }
}

/// Somebody asked for a channel.
pub fn join(state: &AppState, account_id: &str, sender: &Sender, arg: &str) -> Result<()> {
    let (channels, keys) = parse(arg).ok_or_else(|| anyhow!("name the channel to join"))?;
    if let Some(keys) = &keys {
        state.runtime.remember_irc_keys(account_id, &channels, keys);
    }
    sender.send(Command::JOIN(channels, keys, None)).map_err(|e| anyhow!(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn j(channels: &str, keys: Option<&str>) -> Join {
        (channels.to_string(), keys.map(str::to_string))
    }

    #[test]
    fn a_key_is_a_word_of_its_own() {
        assert_eq!(parse("#a"), Some(j("#a", None)));
        assert_eq!(parse("  #a  sesame "), Some(j("#a", Some("sesame"))));
        assert_eq!(parse("#a,#b one,two"), Some(j("#a,#b", Some("one,two"))));
        assert_eq!(parse("0"), Some(j("0", None)));
        let line = String::from(&Command::JOIN("#a".into(), Some("sesame".into()), None));
        assert_eq!(line, "JOIN #a sesame");
    }

    #[test]
    fn lists_as_people_write_them() {
        assert_eq!(parse("#a, #b ,#c"), Some(j("#a,#b,#c", None)));
        assert_eq!(parse("#a #b"), Some(j("#a,#b", None)));
        assert_eq!(parse("#a, #b key"), Some(j("#a,#b", Some("key"))));
        assert_eq!(parse(" , "), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn after_a_lost_connection_the_open_channels_are_asked_for_too() {
        let open = vec![j("#A", None), j("#hand", None), j("#locked", Some("k")), j("#more", None)];
        assert_eq!(
            plan("#a,#b", open),
            vec![j("#a,#b", None), j("#locked", Some("k")), j("#hand,#more", None)]
        );
        assert!(plan("", Vec::new()).is_empty());
    }

    #[test]
    fn many_channels_are_several_lines() {
        let open: Vec<Join> = (0..100).map(|i| j(&format!("#channel-number-{i}"), None)).collect();
        let lines = plan("", open);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|(c, _)| c.len() <= MAX_CHANNELS_LEN));
        assert_eq!(lines.iter().flat_map(|(c, _)| c.split(',')).count(), 100);
    }

    /// Left and kicked channels lose their conversation, so they are not asked for; nor is one from the last run.
    #[tokio::test]
    async fn what_is_open_is_what_was_joined_and_not_left() {
        let state = crate::backend::kick::testkit::simulated_daemon("irc-rejoin");
        let (me, other) = ("robin@irc.example", "wren@irc.example");
        for name in ["#stay", "#Locked", "#left"] {
            state.runtime.ensure_buffer(&state, me, name, "channel");
        }
        state.runtime.ensure_buffer(&state, me, "ada", "dm");
        state.runtime.ensure_buffer(&state, other, "#theirs", "channel");
        state.runtime.remember_irc_keys(me, "#locked", "sesame");
        state.runtime.remove_buffer(&state, &crate::model::buffer_id(me, "#left"));
        assert_eq!(on_connect(&state, me, "#auto"), vec![j("#auto", None), j("#Locked", Some("sesame")), j("#stay", None)]);
        state.runtime.forget_account(me);
        assert!(on_connect(&state, me, "").is_empty());
    }
}
