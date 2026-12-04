//! Slack names its emoji: a message says `:smile:`, a reaction is `+1` or `+1::skin-tone-3`, and a workspace can add its
//! own pictures under names of their own (`emoji.list`), some of them only another name for one (`alias:party`).
//!
//! The standard names are the emoji-data set's, which Mattermost's app uses too, so its table serves both. A custom emoji
//! is drawn as its picture in the form the window draws (`[slack:emoji:name:file]`).

use super::{media, Handle};
use crate::backend::mattermost::emoji as names;
use crate::state::AppState;
use regex::Regex;
use std::sync::OnceLock;

/// Skin tones as Slack writes them (`skin-tone-2` .. `skin-tone-6`) and as the characters that modify an emoji.
const TONES: [&str; 5] = ["\u{1F3FB}", "\u{1F3FC}", "\u{1F3FD}", "\u{1F3FE}", "\u{1F3FF}"];

/// The character for a standard name, with its skin tone if it has one.
pub fn char_of(name: &str) -> Option<String> {
    let (base, tone) = match name.split_once("::skin-tone-") {
        Some((b, t)) => (b, t.parse::<usize>().ok().filter(|t| (2..=6).contains(t))),
        None => (name, None),
    };
    let ch = names::char_of(base).or_else(|| names::char_of(&alias_of(base)))?;
    Some(match tone {
        Some(t) => format!("{}{}", ch.trim_end_matches('\u{fe0f}'), TONES[t - 2]),
        None => ch.to_string(),
    })
}

/// The few standard names Slack spells differently from the emoji-data set.
fn alias_of(name: &str) -> String {
    match name {
        "thumbsup" => "+1",
        "thumbsdown" => "-1",
        "simple_smile" => "slightly_smiling_face",
        "white_check_mark" => "white_check_mark",
        "slightly_smiling" => "slightly_smiling_face",
        other => other,
    }
    .to_string()
}

/// A custom name followed through its aliases to the picture's address.
pub fn custom_url(handle: &Handle, name: &str) -> Option<String> {
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    let mut at = name.to_string();
    for _ in 0..5 {
        let value = world.emoji.get(&at)?;
        match value.strip_prefix("alias:") {
            Some(next) => at = next.to_string(),
            None => return Some(value.clone()),
        }
    }
    None
}

/// How a name is shown: a standard emoji as its character, a custom one as its picture, an alias of a standard one as
/// that, anything unknown by its name between colons.
pub fn shown(handle: &Handle, name: &str) -> String {
    if let Some(ch) = char_of(name) {
        return ch;
    }
    // An alias of a standard emoji.
    let target = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.emoji.get(name).and_then(|v| v.strip_prefix("alias:")).map(str::to_string)
    };
    if let Some(ch) = target.as_deref().and_then(char_of) {
        return ch;
    }
    match custom_url(handle, name).and_then(|url| media::public(&handle.account_id, media::MEDIA, &url)) {
        Some(file) => format!("[slack:emoji:{name}:{file}]"),
        None => format!(":{name}:"),
    }
}

/// The name a reaction the window chose goes out as: a character by its name (with its skin tone), a custom emoji's
/// picture or `:name:` by the name inside.
pub fn wire_name(shown: &str) -> String {
    if let Some(rest) = shown.strip_prefix("[slack:emoji:") {
        return rest.split(':').next().unwrap_or("").to_string();
    }
    let trimmed = shown.trim();
    if trimmed.starts_with(':') && trimmed.ends_with(':') && trimmed.len() > 2 {
        return trimmed.trim_matches(':').to_string();
    }
    if let Some((i, tone)) = TONES.iter().enumerate().find_map(|(i, t)| trimmed.ends_with(t).then_some((i, *t))) {
        let base = trimmed.trim_end_matches(tone);
        if let Some(name) = names::name_of(base) {
            return format!("{name}::skin-tone-{}", i + 2);
        }
    }
    names::name_of(trimmed).map(str::to_string).unwrap_or_else(|| trimmed.to_string())
}

/// A message's `:name:` words drawn: a standard emoji as its character, a custom one as its picture. A name that is
/// neither (and the colons of a time, `12:30:45`) is left as it is.
pub fn words(handle: &Handle, text: &str) -> String {
    static NAMED: OnceLock<Regex> = OnceLock::new();
    let named = NAMED.get_or_init(|| Regex::new(r":([a-z0-9_+'\-]{1,64}(?:::skin-tone-[2-6])?):").expect("a fixed pattern parses"));
    named
        .replace_all(text, |c: &regex::Captures| {
            let name = &c[1];
            let shown = shown(handle, name);
            if shown == format!(":{name}:") {
                c[0].to_string()
            } else {
                shown
            }
        })
        .to_string()
}

/// Reads the workspace's own emoji and tells the window's picker of them.
pub async fn load(state: &AppState, handle: &Handle) {
    let Ok(list) = handle.api.call("emoji.list", &[("include_categories", "false".into())]).await else { return };
    let emoji: std::collections::HashMap<String, String> = list["emoji"].as_object().map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect()).unwrap_or_default();
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).emoji = emoji;
    publish(state, handle);
}

/// Gives the picker the workspace's own emoji, usable anywhere in it.
pub fn publish(state: &AppState, handle: &Handle) {
    let (names, team) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let mut n: Vec<String> = world.emoji.iter().filter(|(_, v)| !v.starts_with("alias:")).map(|(k, _)| k.clone()).collect();
        n.sort();
        (n, world.team.clone())
    };
    let account_id = &handle.account_id;
    state.runtime.clear_emoji_sources(account_id, "slack");
    if names.is_empty() {
        return;
    }
    let buffers: Vec<String> = state.runtime.list_buffers().into_iter().filter(|b| b.account_id == *account_id).map(|b| b.id).collect();
    let emoji = names
        .into_iter()
        .filter_map(|name| {
            let url = custom_url(handle, &name).and_then(|u| media::public(account_id, media::MEDIA, &u))?;
            Some(crate::model::EmojiEntry { url: Some(url), id: name.clone(), name, animated: false, locked: false })
        })
        .collect();
    state.runtime.set_emoji_source(
        account_id,
        crate::model::EmojiSource {
            id: format!("slack:{}", team.id),
            name: if team.name.is_empty() { "This workspace".to_string() } else { team.name.clone() },
            service: "slack".to_string(),
            kind: "text".to_string(),
            icon_url: team.icon.as_deref().and_then(|u| media::public(account_id, media::AVATARS, u)),
            buffers,
            sendable_anywhere: true,
            emoji,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_standard_name_is_its_character_with_its_skin_tone() {
        assert_eq!(char_of("+1").as_deref(), Some("👍"));
        assert_eq!(char_of("thumbsup").as_deref(), Some("👍"));
        assert_eq!(char_of("+1::skin-tone-3").as_deref(), Some("👍\u{1F3FC}"));
        assert_eq!(char_of("not_an_emoji_at_all"), None);
    }

    #[test]
    fn what_the_window_chose_goes_out_by_slacks_name() {
        assert_eq!(wire_name("👍"), "+1");
        assert_eq!(wire_name("👍\u{1F3FC}"), "+1::skin-tone-3");
        assert_eq!(wire_name(":party_parrot:"), "party_parrot");
        assert_eq!(wire_name("[slack:emoji:party_parrot:file:///x/slack-media/a.png]"), "party_parrot");
    }
}
