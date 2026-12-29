//! A message as moho's, a conversation's history, and a thread.
//!
//! A Slack message is: its `ts` (which is its id, and when it was said), who said it (`user`, or a bot or an app under
//! a name and picture of its own), the words in mrkdwn, the files it carries, reactions, and - for a reply - the `ts` of
//! the message its thread grew from (`thread_ts`). Replies are kept in their thread and out of the channel, as Slack
//! shows them, unless the sender also sent one to the channel (`thread_broadcast`). A message with a `subtype` may be
//! the channel speaking (`channel_join`, `channel_topic`...).
//!
//! Bots and apps lay out what they say as Block Kit `blocks` and the old `attachments`; both are drawn as cards, read
//! only - a button or menu is named, never pressed, since pressing it runs the app's code on its own server.

use super::world::{self, World};
use super::{emoji, media, mrkdwn, Handle, Named};
use crate::model::{Attachment, Embed, EmbedField, EmbedLink, Reaction, ReplyPreview};
use crate::state::AppState;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

/// The id of the notice that a free workspace's older history is hidden.
const LIMIT_NOTICE: &str = "slack-free-plan-limit";

/// The most messages read back for one conversation after being away.
const CATCH_UP_MOST: usize = 1000;

/// How many messages a page of history asks for.
pub const PAGE: usize = 60;

/// The subtypes that are the channel speaking rather than somebody.
const SYSTEM: &[&str] = &[
    "channel_join", "channel_leave", "channel_topic", "channel_purpose", "channel_name", "channel_archive", "channel_unarchive", "group_join", "group_leave", "group_topic", "group_purpose", "group_name",
    "group_archive", "group_unarchive", "pinned_item", "unpinned_item", "channel_convert_to_private", "channel_convert_to_public", "sh_room_created", "channel_posting_permissions",
    "joiner_notification",
];

/// The buffer a conversation is, if the account has one for it.
pub fn buffer_of(state: &AppState, account_id: &str, channel_id: &str) -> Option<crate::model::Buffer> {
    state.runtime.list_buffers().into_iter().find(|b| b.account_id == account_id && b.remote_id.as_deref() == Some(channel_id))
}

/// Text from a `rich_text` block's elements, as the window's Markdown.
pub fn rich_text(elements: &Value, world: &World) -> String {
    let mut out = String::new();
    for el in elements.as_array().into_iter().flatten() {
        match el["type"].as_str().unwrap_or("") {
            "rich_text_section" => out.push_str(&inline(&el["elements"], world)),
            "rich_text_preformatted" => {
                out.push_str("```\n");
                out.push_str(&el["elements"].as_array().into_iter().flatten().map(|e| e["text"].as_str().or(e["url"].as_str()).unwrap_or("")).collect::<String>());
                out.push_str("\n```\n");
            }
            "rich_text_quote" => {
                let text = inline(&el["elements"], world);
                out.push_str(&text.lines().map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n"));
                out.push('\n');
            }
            "rich_text_list" => {
                let ordered = el["style"].as_str() == Some("ordered");
                for (i, item) in el["elements"].as_array().into_iter().flatten().enumerate() {
                    let indent = "  ".repeat(el["indent"].as_u64().unwrap_or(0) as usize);
                    let mark = if ordered { format!("{}.", i + 1) } else { "•".to_string() };
                    out.push_str(&format!("{indent}{mark} {}\n", inline(&item["elements"], world)));
                }
            }
            _ => {}
        }
    }
    out.trim_end().to_string()
}

/// The inline elements of a rich text section.
fn inline(elements: &Value, world: &World) -> String {
    let mut out = String::new();
    for e in elements.as_array().into_iter().flatten() {
        let styled = |text: String| -> String {
            let s = &e["style"];
            let mut t = text;
            if t.trim().is_empty() {
                return t;
            }
            if s["code"].as_bool() == Some(true) {
                t = format!("`{t}`");
            }
            if s["bold"].as_bool() == Some(true) {
                t = format!("**{t}**");
            }
            if s["italic"].as_bool() == Some(true) {
                t = format!("*{t}*");
            }
            if s["strike"].as_bool() == Some(true) {
                t = format!("~~{t}~~");
            }
            t
        };
        match e["type"].as_str().unwrap_or("") {
            "text" => out.push_str(&styled(e["text"].as_str().unwrap_or("").to_string())),
            "link" => {
                let url = e["url"].as_str().unwrap_or("");
                match e["text"].as_str().filter(|t| !t.is_empty() && *t != url) {
                    Some(label) => out.push_str(&format!("[{label}]({url})")),
                    None => out.push_str(url),
                }
            }
            "user" => out.push_str(&format!("@{}", world.name_of(e["user_id"].as_str().unwrap_or("")))),
            "channel" => out.push_str(&format!("#{}", world.conversations.get(e["channel_id"].as_str().unwrap_or("")).map(|c| c.name.clone()).unwrap_or_else(|| "channel".into()))),
            "usergroup" => out.push_str(&format!("@{}", world.groups.get(e["usergroup_id"].as_str().unwrap_or("")).map(|g| g.handle.clone()).unwrap_or_else(|| "group".into()))),
            "broadcast" => out.push_str(&format!("@{}", e["range"].as_str().unwrap_or("here"))),
            "emoji" => out.push_str(&format!(":{}:", e["name"].as_str().unwrap_or(""))),
            "date" => out.push_str(e["fallback"].as_str().unwrap_or("a date")),
            _ => {}
        }
    }
    out
}

/// A Block Kit text object as the window's Markdown.
fn text_object(t: &Value, world: &World) -> String {
    let words = t["text"].as_str().unwrap_or("");
    if t["type"].as_str() == Some("mrkdwn") {
        mrkdwn::to_markdown(words, &Named(world))
    } else {
        words.to_string()
    }
}

/// An app's Block Kit layout as cards: a section's words and fields, a header, context, a picture; buttons named.
pub fn blocks_of(account_id: &str, blocks: &Value, world: &World) -> Vec<Embed> {
    let mut cards: Vec<Embed> = Vec::new();
    let mut current = Embed::default();
    let mut lines: Vec<String> = Vec::new();
    let mut actions: Vec<String> = Vec::new();
    let flush = |current: &mut Embed, lines: &mut Vec<String>, actions: &mut Vec<String>, cards: &mut Vec<Embed>| {
        if !lines.is_empty() {
            current.description = Some(lines.join("\n\n"));
        }
        if !actions.is_empty() {
            current.footer = Some(format!("{} (open in Slack to use {})", actions.join(", "), if actions.len() == 1 { "it" } else { "them" }));
        }
        if current.title.is_some() || current.description.is_some() || current.image_url.is_some() || !current.fields.is_empty() || current.footer.is_some() {
            cards.push(std::mem::take(current));
        }
        lines.clear();
        actions.clear();
    };
    for b in blocks.as_array().into_iter().flatten() {
        match b["type"].as_str().unwrap_or("") {
            "header" => {
                flush(&mut current, &mut lines, &mut actions, &mut cards);
                current.title = Some(text_object(&b["text"], world));
            }
            "section" => {
                if b["text"].is_object() {
                    lines.push(text_object(&b["text"], world));
                }
                for f in b["fields"].as_array().into_iter().flatten() {
                    let text = text_object(f, world);
                    let (name, value) = text.split_once('\n').map(|(a, b)| (a.to_string(), b.to_string())).unwrap_or((String::new(), text));
                    current.fields.push(EmbedField { name: name.trim_matches('*').to_string(), value });
                }
                if b["accessory"]["type"].as_str() == Some("image") && current.image_url.is_none() {
                    current.image_url = b["accessory"]["image_url"].as_str().and_then(|u| media::public(account_id, media::MEDIA, u));
                }
                if b["accessory"]["type"].as_str() == Some("button") {
                    actions.push(text_object(&b["accessory"]["text"], world));
                }
            }
            "context" => {
                let text: Vec<String> = b["elements"].as_array().into_iter().flatten().filter(|e| e["type"].as_str() != Some("image")).map(|e| text_object(e, world)).collect();
                if !text.is_empty() {
                    lines.push(text.join(" · "));
                }
            }
            "image" => {
                flush(&mut current, &mut lines, &mut actions, &mut cards);
                current.title = b["title"].is_object().then(|| text_object(&b["title"], world));
                current.image_url = b["image_url"].as_str().and_then(|u| media::public(account_id, media::MEDIA, u));
                flush(&mut current, &mut lines, &mut actions, &mut cards);
            }
            "divider" => flush(&mut current, &mut lines, &mut actions, &mut cards),
            "actions" => {
                for e in b["elements"].as_array().into_iter().flatten() {
                    let label = if e["text"].is_object() { text_object(&e["text"], world) } else { e["placeholder"]["text"].as_str().unwrap_or("a menu").to_string() };
                    actions.push(label);
                }
            }
            "rich_text" => lines.push(rich_text(&b["elements"], world)),
            "call" => {
                flush(&mut current, &mut lines, &mut actions, &mut cards);
                cards.extend(super::huddles::call_card(b));
            }
            _ => {}
        }
    }
    flush(&mut current, &mut lines, &mut actions, &mut cards);
    cards
}

/// The old cards (`attachments`): each with its colour, title, words and fields - and a link's preview, which Slack
/// writes the same way (an unfurl, `from_url`).
pub fn cards_of(account_id: &str, attachments: &Value, world: &World) -> Vec<Embed> {
    attachments
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            let md = |k: &str| a[k].as_str().filter(|t| !t.is_empty()).map(|t| mrkdwn::to_markdown(t, &Named(world)));
            let text = [md("pretext"), md("text")].into_iter().flatten().collect::<Vec<_>>().join("\n\n");
            let text = if text.is_empty() && a["blocks"].is_null() { a["fallback"].as_str().unwrap_or("").to_string() } else { text };
            let colour = a["color"].as_str().and_then(|c| {
                let hex = c.trim_start_matches('#');
                (hex.len() == 6).then(|| i64::from_str_radix(hex, 16).ok()).flatten()
            });
            let colour = colour.or(match a["color"].as_str() {
                Some("good") => Some(0x2eb886),
                Some("warning") => Some(0xdaa038),
                Some("danger") => Some(0xa30200),
                _ => None,
            });
            let actions: Vec<String> = a["actions"].as_array().into_iter().flatten().filter_map(|x| x["text"].as_str().or(x["name"].as_str()).map(str::to_string)).collect();
            let footer = [a["footer"].as_str().map(str::to_string), (!actions.is_empty()).then(|| format!("{} (open in Slack to use them)", actions.join(", ")))].into_iter().flatten().filter(|f| !f.is_empty()).collect::<Vec<_>>().join(" · ");
            let picture = a["image_url"].as_str().or(a["thumb_url"].as_str());
            let mut card = Embed {
                title: a["title"].as_str().filter(|t| !t.is_empty()).map(str::to_string),
                url: a["title_link"].as_str().or(a["from_url"].as_str()).filter(|t| !t.is_empty()).map(str::to_string),
                description: (!text.is_empty()).then_some(text),
                color: colour,
                author: a["author_name"].as_str().or(a["service_name"].as_str()).filter(|t| !t.is_empty()).map(str::to_string),
                provider: a["service_name"].as_str().filter(|t| !t.is_empty()).map(str::to_string),
                fields: a["fields"].as_array().into_iter().flatten().map(|f| EmbedField { name: f["title"].as_str().unwrap_or("").to_string(), value: mrkdwn::to_markdown(f["value"].as_str().unwrap_or(""), &Named(world)) }).collect(),
                image_url: picture.and_then(|u| media::public(account_id, media::MEDIA, u)),
                footer: (!footer.is_empty()).then_some(footer),
                cta: a["author_link"].as_str().filter(|t| !t.is_empty()).map(|u| EmbedLink { label: a["author_name"].as_str().unwrap_or("Open").to_string(), url: Some(u.to_string()) }),
                ..Default::default()
            };
            if card.author == card.provider {
                card.author = None;
            }
            // A card laid out in blocks of its own.
            if let Some(inner) = blocks_of(account_id, &a["blocks"], world).into_iter().next() {
                if card.description.is_none() {
                    card.description = inner.description;
                }
                card.fields.extend(inner.fields);
            }
            card
        })
        .filter(|c| c.title.is_some() || c.description.is_some() || c.image_url.is_some() || !c.fields.is_empty())
        .collect()
}

/// A file a message carries, as Slack described it: a picture by its largest thumbnail, anything else as the file.
pub fn attachment_of(account_id: &str, f: &Value) -> Option<Attachment> {
    if f["mode"].as_str() == Some("tombstone") || f["mode"].as_str() == Some("hidden_by_limit") {
        return None;
    }
    let mime = f["mimetype"].as_str().map(str::to_string);
    let name = f["name"].as_str().or(f["title"].as_str()).map(str::to_string);
    let kind = match mime.as_deref().unwrap_or("") {
        m if m.starts_with("image/") => "image",
        m if m.starts_with("video/") => "video",
        m if m.starts_with("audio/") => "audio",
        _ => "file",
    };
    let thumb = ["thumb_1024", "thumb_960", "thumb_720", "thumb_480", "thumb_360"].iter().filter_map(|k| f[*k].as_str()).next();
    let (url, shown_name, content_type) = match (kind, thumb) {
        ("image", Some(t)) if mime.as_deref() != Some("image/gif") => (t, None, Some("image/jpeg")),
        _ => (f["url_private"].as_str()?, name.as_deref(), mime.as_deref()),
    };
    let path = media::private(account_id, url, shown_name.or(name.as_deref()), content_type)?;
    let video_thumb = f["thumb_video"].as_str().and_then(|t| media::private(account_id, t, None, Some("image/jpeg")));
    Some(Attachment {
        kind: kind.to_string(),
        mimetype: mime,
        filename: name,
        size: f["size"].as_u64(),
        width: f["original_w"].as_u64().map(|w| w as u32),
        height: f["original_h"].as_u64().map(|h| h as u32),
        duration_secs: f["duration_ms"].as_f64().map(|ms| ms / 1000.0),
        voice: f["subtype"].as_str() == Some("slack_audio"),
        path: Some(path),
        thumbnail_path: video_thumb,
        ..Default::default()
    })
}

/// The reactions on a message as moho's, the account's own marked.
pub fn reactions_of(handle: &Handle, list: &Value) -> Vec<Reaction> {
    let own = handle.own_id();
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let name = r["name"].as_str()?;
            let users: Vec<&str> = r["users"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            Some(Reaction { emoji: emoji::shown(handle, name), count: r["count"].as_i64().unwrap_or(users.len() as i64), me: users.contains(&own.as_str()), animated: false })
        })
        .collect()
}

/// What the channel says, for a message with a system subtype.
pub fn system_text(world: &World, m: &Value) -> String {
    let who = world.name_of(m["user"].as_str().unwrap_or(""));
    let names = Named(world);
    match m["subtype"].as_str().unwrap_or("") {
        "channel_join" | "group_join" => match m["inviter"].as_str() {
            Some(inviter) => format!("{who} joined, added by {}", world.name_of(inviter)),
            None => format!("{who} joined"),
        },
        "channel_leave" | "group_leave" => format!("{who} left"),
        "channel_topic" | "group_topic" => format!("{who} set the topic: {}", mrkdwn::to_markdown(m["topic"].as_str().unwrap_or(""), &names)),
        "channel_purpose" | "group_purpose" => format!("{who} set the description: {}", mrkdwn::to_markdown(m["purpose"].as_str().unwrap_or(""), &names)),
        "channel_name" | "group_name" => format!("{who} renamed the channel from #{} to #{}", m["old_name"].as_str().unwrap_or("?"), m["name"].as_str().unwrap_or("?")),
        "channel_archive" | "group_archive" => format!("{who} archived the channel"),
        "channel_unarchive" | "group_unarchive" => format!("{who} unarchived the channel"),
        // Said as of the person: "made this channel private...".
        "channel_convert_to_private" | "channel_convert_to_public" | "channel_posting_permissions" => format!("{who} {}", mrkdwn::to_markdown(m["text"].as_str().unwrap_or(""), &names)),
        _ => mrkdwn::to_markdown(m["text"].as_str().unwrap_or(""), &names),
    }
}

/// What a message looks like as moho's, without recording it.
pub struct Shaped {
    pub from: String,
    pub avatar: Option<String>,
    pub body: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<Embed>,
    pub reactions: Vec<Reaction>,
    pub badges: Vec<crate::backend::kick::api::Badge>,
    pub highlight: bool,
    pub system: bool,
    pub action: bool,
}

pub fn shape(handle: &Handle, m: &Value) -> Shaped {
    use crate::backend::kick::api::Badge;
    let account_id = &handle.account_id;
    let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    let subtype = m["subtype"].as_str().unwrap_or("");
    if SYSTEM.contains(&subtype) {
        let body = system_text(&world, m);
        drop(world);
        return Shaped { from: "Slack".into(), avatar: None, body: emoji::words(handle, &body), attachments: Vec::new(), embeds: Vec::new(), reactions: Vec::new(), badges: Vec::new(), highlight: false, system: true, action: false };
    }
    let user = m["user"].as_str().unwrap_or("");
    let bot = &m["bot_profile"];
    let known = world.users.get(user);
    // A bot or an app may post under a name and picture of its own.
    let from = m["username"].as_str().filter(|n| !n.is_empty()).map(str::to_string).or_else(|| (!user.is_empty()).then(|| world.name_of(user))).or_else(|| bot["name"].as_str().map(str::to_string)).unwrap_or_else(|| "a bot".to_string());
    let by_app = by_an_app(m, known);
    let icon = m["icons"]["image_72"].as_str().or(m["icons"]["image_48"].as_str()).or(bot["icons"]["image_72"].as_str().or(bot["icons"]["image_48"].as_str()).filter(|_| by_app));
    let avatar = icon.or(known.and_then(|u| u.image.as_deref())).and_then(|u| media::public(account_id, media::AVATARS, u));
    let mut badges = Vec::new();
    if by_app {
        badges.push(Badge { kind: "app".into(), text: if bot["app_id"].is_string() || !m["app_id"].is_null() { "App".into() } else { "Bot".into() }, ..Default::default() });
    }
    if let Some(u) = known {
        if u.ultra_restricted {
            badges.push(Badge { kind: "guest".into(), text: "Single-channel guest".into(), ..Default::default() });
        } else if u.restricted {
            badges.push(Badge { kind: "guest".into(), text: "Guest".into(), ..Default::default() });
        }
        if !u.team_id.is_empty() && !world.team.id.is_empty() && u.team_id != world.team.id && world.team.enterprise_id.is_empty() {
            badges.push(Badge { kind: "external".into(), text: "From another organisation (Slack Connect)".into(), ..Default::default() });
        }
    }
    let raw = m["text"].as_str().unwrap_or("");
    let names = Named(&world);
    let mut body = mrkdwn::to_markdown(raw, &names);
    // A message whose words are only in its blocks (the web app sends both; some apps send only blocks).
    let rich: Vec<&Value> = m["blocks"].as_array().into_iter().flatten().filter(|b| b["type"].as_str() == Some("rich_text")).collect();
    if body.trim().is_empty() && !rich.is_empty() {
        body = rich.iter().map(|b| rich_text(&b["elements"], &world)).collect::<Vec<_>>().join("\n");
    }
    // An app's layout, where it is more than the words already said.
    let layout: Vec<Value> = m["blocks"].as_array().into_iter().flatten().filter(|b| b["type"].as_str() != Some("rich_text")).cloned().collect();
    let mut embeds = blocks_of(account_id, &Value::Array(layout), &world);
    if body.trim().is_empty() && embeds.len() == 1 && embeds[0].title.is_none() && embeds[0].fields.is_empty() && embeds[0].image_url.is_none() {
        body = embeds.remove(0).description.unwrap_or_default();
    }
    embeds.extend(cards_of(account_id, &m["attachments"], &world));
    let own = world.me().cloned();
    let groups_of_mine: Vec<String> = world.groups.values().filter(|g| g.users.contains(&world.own_id)).map(|g| g.id.clone()).collect();
    let keywords = world.keywords.clone();
    drop(world);
    // Named by id, or everybody here: Slack's own words for a mention are in the raw text.
    let highlight = own.as_ref().is_some_and(|me| raw.contains(&format!("<@{}>", me.id)) || raw.contains(&format!("<@{}|", me.id)))
        || ["<!here", "<!channel", "<!everyone"].iter().any(|t| raw.contains(t))
        || groups_of_mine.iter().any(|g| raw.contains(&format!("<!subteam^{g}")))
        || has_keyword(raw, &keywords);
    let body = emoji::words(handle, &body);
    let attachments: Vec<Attachment> = m["files"].as_array().into_iter().flatten().filter_map(|f| attachment_of(account_id, f)).collect();
    let reactions = reactions_of(handle, &m["reactions"]);
    Shaped { from, avatar, body, attachments, embeds, reactions, badges, highlight, system: false, action: subtype == "me_message" }
}

/// Whether the words hold one the account asked to hear about, as a word of its own (not inside another).
pub fn has_keyword(raw: &str, keywords: &[String]) -> bool {
    let lower = raw.to_lowercase();
    keywords.iter().any(|k| {
        lower.match_indices(k.as_str()).any(|(at, _)| {
            let before = lower[..at].chars().next_back();
            let after = lower[at + k.len()..].chars().next();
            before.is_none_or(|c| !c.is_alphanumeric()) && after.is_none_or(|c| !c.is_alphanumeric())
        })
    })
}

/// What a reply's quote says: the message it answers, where it is kept.
fn quoted(state: &AppState, buffer_id: &str, root: &str, thread: bool) -> ReplyPreview {
    let stored = state.store.get_message(buffer_id, root).ok().flatten();
    ReplyPreview {
        id: root.to_string(),
        from: stored.as_ref().map(|m| m.from.clone()).unwrap_or_default(),
        body: stored.map(|m| if m.body.trim().is_empty() { "Attachment".to_string() } else { m.body }).unwrap_or_default(),
        thread,
        forwarded: false,
        thread_root: (!thread).then(|| root.to_string()),
        chat: None,
    }
}

/// A huddle's message carries the huddle as a card: who is in it, and the way to it while it goes.
fn with_huddle(state: &AppState, handle: &Handle, channel: &str, m: &Value, mut embeds: Vec<Embed>) -> Vec<Embed> {
    if m["subtype"].as_str() == Some("huddle_thread") {
        super::huddles::note(state, handle, &m["room"]);
        embeds.extend(super::huddles::huddle_card(handle, channel, m));
    }
    embeds
}

/// A card that quotes a message of this workspace (Slack unfurls a link to one) gets a button that goes to it, where the
/// account has its conversation.
fn with_jumps(state: &AppState, account_id: &str, mut embeds: Vec<Embed>) -> Vec<Embed> {
    for card in embeds.iter_mut() {
        let Some((channel, ts)) = card.url.as_deref().and_then(super::extra::parse_permalink) else { continue };
        let Some(buffer) = buffer_of(state, account_id, &channel) else { continue };
        let mut url = url::Url::parse("moho:jump").expect("a fixed address parses");
        url.query_pairs_mut().append_pair("buffer", &buffer.id).append_pair("message", &ts);
        card.kind = Some("quote".into());
        card.target = Some(ts);
        card.cta = Some(EmbedLink { label: "Go to the message".into(), url: Some(url.to_string()) });
    }
    embeds
}

/// Records a message of a conversation, as heard live or read from history. Answers whether it was new.
pub fn record(state: &AppState, handle: &Handle, channel_id: &str, m: &Value) -> bool {
    let Some(ts) = m["ts"].as_str() else { return false };
    let account_id = &handle.account_id;
    let Some(buffer) = buffer_of(state, account_id, channel_id) else {
        tracing::debug!("slack[{account_id}]: a message in a conversation with no buffer was not shown");
        return false;
    };
    let when = world::ts_seconds(ts);
    let shaped = shape(handle, m);
    if shaped.system {
        return state.runtime.record_message_at(state, account_id, &buffer.name, &buffer.kind, "Slack", &shaped.body, false, "system", None, Some(ts.to_string()), false, None, Vec::new(), Vec::new(), None, when, None, None);
    }
    // A reply is in its thread; one also sent to the channel is in the channel, pointing at its thread.
    let root = m["thread_ts"].as_str().filter(|t| *t != ts);
    let broadcast = m["subtype"].as_str() == Some("thread_broadcast");
    let reply = root.map(|r| quoted(state, &buffer.id, r, !broadcast));
    let author = m["user"].as_str().or(m["bot_id"].as_str()).map(str::to_string);
    let style = (!shaped.badges.is_empty()).then_some(crate::model::SenderStyle { color: None, badges: shaped.badges });
    let embeds = with_jumps(state, account_id, with_huddle(state, handle, channel_id, m, shaped.embeds));
    let recorded = state.runtime.record_message_at(state, account_id, &buffer.name, &buffer.kind, &shaped.from, &shaped.body, shaped.action, "chat", reply, Some(ts.to_string()), shaped.highlight, shaped.avatar, embeds, shaped.attachments, author, when, None, style);
    if !shaped.reactions.is_empty() && state.store.set_reactions(&buffer.id, ts, &shaped.reactions).unwrap_or(false) {
        state.events.emit("reactionsChanged", json!({ "bufferId": buffer.id, "id": ts, "reactions": shaped.reactions }));
    }
    // How many replies a thread has, as Slack counts them: the replies are not in the channel to be counted.
    if root.is_none() {
        if let Some(count) = m["reply_count"].as_i64().filter(|n| *n > 0) {
            handle.world.lock().unwrap_or_else(|e| e.into_inner()).replies.insert(ts.to_string(), (count, m["latest_reply"].as_str().unwrap_or("").to_string()));
            state.events.emit("threadCount", json!({ "bufferId": buffer.id, "id": ts, "count": count }));
        }
    }
    if recorded && m["edited"].is_object() {
        state.runtime.update_message_body_only(state, &buffer.id, ts, &shaped.body);
    }
    recorded
}

/// An edited message brought up to date: its words, files, cards and reactions.
pub fn update(state: &AppState, handle: &Handle, channel_id: &str, m: &Value) {
    let Some(ts) = m["ts"].as_str() else { return };
    let Some(buffer) = buffer_of(state, &handle.account_id, channel_id) else { return };
    if state.store.get_message(&buffer.id, ts).ok().flatten().is_none() {
        // A thread's first message, changed because a reply came: it is in the channel, counted.
        record(state, handle, channel_id, m);
        return;
    }
    let shaped = shape(handle, m);
    let embeds = with_jumps(state, &handle.account_id, with_huddle(state, handle, channel_id, m, shaped.embeds));
    if m["edited"].is_object() || m["subtype"].as_str() == Some("tombstone") {
        state.runtime.update_message(state, &buffer.id, ts, &shaped.body, &embeds, &shaped.attachments);
    } else {
        state.runtime.set_message_embeds(state, &buffer.id, ts, &embeds);
    }
    if state.store.set_reactions(&buffer.id, ts, &shaped.reactions).unwrap_or(false) {
        state.events.emit("reactionsChanged", json!({ "bufferId": buffer.id, "id": ts, "reactions": shaped.reactions }));
    }
    if let Some(count) = m["reply_count"].as_i64() {
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).replies.insert(ts.to_string(), (count, m["latest_reply"].as_str().unwrap_or("").to_string()));
        state.events.emit("threadCount", json!({ "bufferId": buffer.id, "id": ts, "count": count }));
    }
}

/// Learns the people a set of messages names that are not known yet (`users.info` each, a few at a time).
pub async fn learn_people(handle: &Handle, messages: &[Value]) {
    let mut wanted: Vec<String> = Vec::new();
    {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        for m in messages {
            let mut ids: Vec<String> = m["user"].as_str().map(|u| vec![u.to_string()]).unwrap_or_default();
            ids.extend(m["reply_users"].as_array().into_iter().flatten().filter_map(|u| u.as_str().map(str::to_string)));
            // Who added somebody who joined.
            ids.extend(m["inviter"].as_str().map(str::to_string));
            // Those named in the words: `<@U...>`.
            let text = m["text"].as_str().unwrap_or("");
            let mut rest = text;
            while let Some(at) = rest.find("<@") {
                let id: String = rest[at + 2..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
                ids.push(id);
                rest = &rest[at + 2..];
            }
            for id in ids {
                if world::is_slack_id(&id) && !world.users.contains_key(&id) && !wanted.contains(&id) {
                    wanted.push(id);
                }
            }
        }
    }
    super::people::learn(handle, wanted).await;
}

/// Whether this is the first time a conversation is opened on this connection.
pub fn first_opened(handle: &Handle, buffer_id: &str) -> bool {
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).opened.insert(buffer_id.to_string())
}

/// Reads a page of a conversation's history and records it, oldest first so a reply finds what it answers already kept.
/// `before` is the `ts` of the oldest message held. Answers how many came.
pub async fn history(state: &AppState, handle: &Handle, buffer: &crate::model::Buffer, before: Option<&str>) -> Result<usize> {
    let channel = buffer.remote_id.as_deref().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    // Up against the free plan's limit: there is nothing further back, until the plan changes. Asked once more each time
    // moho connects (and when Slack says the plan changed), from the oldest real message, with the notice taken away.
    let mut oldest = None;
    if before == Some(LIMIT_NOTICE) {
        if !handle.world.lock().unwrap_or_else(|e| e.into_inner()).limit_asked.insert(channel.to_string()) {
            return Ok(0);
        }
        state.runtime.delete_message(state, &buffer.id, LIMIT_NOTICE);
        oldest = state.store.oldest_msg_id(&buffer.id).ok().flatten();
    }
    let before = oldest.as_deref().or(before);
    let mut args = vec![("channel", channel.to_string()), ("limit", PAGE.to_string()), ("include_pin_count", "false".to_string())];
    if let Some(before) = before.filter(|b| b.contains('.')) {
        args.push(("latest", before.to_string()));
        args.push(("inclusive", "false".to_string()));
    }
    let page = handle.api.call("conversations.history", &args).await.map_err(|e| anyhow!("{e}"))?;
    let mut list: Vec<Value> = page["messages"].as_array().cloned().unwrap_or_default();
    list.reverse();
    learn_people(handle, &list).await;
    for m in &list {
        record(state, handle, channel, m);
    }
    // A free workspace shows only the last 90 days: where Slack says the page was cut for that (`is_limited`), it is
    // said once, at the top, rather than asked for again and again.
    if page["is_limited"].as_bool() == Some(true) && !page["has_more"].as_bool().unwrap_or(false) {
        let already = state.store.get_message(&buffer.id, LIMIT_NOTICE).ok().flatten().is_some();
        if !already {
            let when = list.first().and_then(|m| m["ts"].as_str()).and_then(world::ts_seconds).or_else(|| state.store.oldest_ts(&buffer.id).ok().flatten()).map(|t| t - 1);
            state.runtime.record_message_at(state, &handle.account_id, &buffer.name, &buffer.kind, "Slack", "Older messages are hidden: this workspace is on Slack's free plan, which shows the last 90 days.", false, "system", None, Some(LIMIT_NOTICE.to_string()), false, None, Vec::new(), Vec::new(), None, when, None, None);
        }
    }
    Ok(list.len())
}

/// What was said since the newest message held, read when a connection is made again.
pub async fn catch_up(state: &AppState, handle: &Handle, buffer: &crate::model::Buffer, since: &str) -> Result<usize> {
    let channel = buffer.remote_id.as_deref().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    // Every page of it (Slack answers the newest first, a page at a time), so nothing between is left out; a conversation
    // that said more than this while away is read back from the newest end and paged as history.
    let mut list = handle.api.paged("conversations.history", &[("channel", channel.to_string()), ("oldest", since.to_string()), ("inclusive", "false".into()), ("limit", "200".into())], "messages", CATCH_UP_MOST).await.map_err(|e| anyhow!("{e}"))?;
    list.sort_by_key(|m| world::ts_key(m["ts"].as_str().unwrap_or("")));
    learn_people(handle, &list).await;
    let mut n = 0;
    for m in &list {
        if record(state, handle, channel, m) {
            n += 1;
        }
    }
    Ok(n)
}

/// A thread, whole: its first message and every reply, as the thread panel wants them.
pub async fn thread(state: &AppState, handle: &Handle, buffer: &crate::model::Buffer, root: &str) -> Result<Value> {
    let channel = buffer.remote_id.as_deref().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let list = handle.api.paged("conversations.replies", &[("channel", channel.to_string()), ("ts", root.to_string()), ("limit", "200".into())], "messages", 1000).await.map_err(|e| anyhow!("{e}"))?;
    learn_people(handle, &list).await;
    for m in &list {
        record(state, handle, channel, m);
    }
    let messages: Vec<Value> = list.iter().filter_map(|m| m["ts"].as_str()).filter_map(|id| state.store.get_message(&buffer.id, id).ok().flatten()).filter_map(|m| serde_json::to_value(m).ok()).collect();
    // Opened is read, on the account's other apps too. A thread it does not follow has nothing to mark.
    if let Some(last) = list.last().and_then(|m| m["ts"].as_str()) {
        let args = [("channel", channel.to_string()), ("thread_ts", root.to_string()), ("ts", last.to_string()), ("read", "true".to_string())];
        if let Err(e) = handle.api.call("subscriptions.thread.mark", &args).await {
            tracing::debug!("slack[{}]: marking a thread read: {e}", handle.account_id);
        }
    }
    Ok(json!({ "messages": messages }))
}

/// Whether a message is an app's. One a person sent through an app with their own token names the app too, and is theirs:
/// Slack shows it as any other of theirs.
fn by_an_app(m: &Value, author: Option<&super::world::User>) -> bool {
    let renamed = m["username"].as_str().is_some_and(|n| !n.is_empty());
    match author {
        Some(u) if u.bot => true,
        Some(_) => renamed,
        None => !m["bot_id"].is_null(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_message_sent_with_a_persons_own_token_is_theirs() {
        let m = serde_json::json!({ "user": "U1", "bot_id": "B1", "app_id": "A1", "text": "hi" });
        let person = super::super::world::User::default();
        let bot = super::super::world::User { bot: true, ..Default::default() };
        assert!(!super::by_an_app(&m, Some(&person)));
        assert!(super::by_an_app(&m, Some(&bot)));
        assert!(super::by_an_app(&m, None));
    }

    use super::*;

    fn world() -> World {
        let mut w = World { own_id: "U1".into(), ..Default::default() };
        w.users.insert("U1".into(), world::User { id: "U1".into(), name: "ann".into(), real_name: "Ann Lee".into(), ..Default::default() });
        w.users.insert("U2".into(), world::User { id: "U2".into(), name: "bob".into(), ..Default::default() });
        w.conversations.insert("C1".into(), world::Conversation { id: "C1".into(), name: "general".into(), ..Default::default() });
        w
    }

    #[test]
    fn rich_text_is_drawn_with_its_styles_people_and_lists() {
        let w = world();
        let elements = json!([
            { "type": "rich_text_section", "elements": [{ "type": "text", "text": "hi " }, { "type": "user", "user_id": "U2" }, { "type": "text", "text": " look", "style": { "bold": true } }, { "type": "text", "text": " at " }, { "type": "channel", "channel_id": "C1" }, { "type": "link", "url": "https://x.org", "text": "this" }] },
            { "type": "rich_text_list", "style": "bullet", "elements": [{ "type": "rich_text_section", "elements": [{ "type": "text", "text": "one" }] }] },
            { "type": "rich_text_preformatted", "elements": [{ "type": "text", "text": "code()" }] }
        ]);
        let text = rich_text(&elements, &w);
        assert!(text.starts_with("hi @bob** look** at #general[this](https://x.org)"), "{text}");
        assert!(text.contains("• one") && text.contains("```\ncode()\n```"), "{text}");
    }

    #[test]
    fn an_apps_blocks_are_cards_and_its_buttons_are_named_not_pressed() {
        let w = world();
        let blocks = json!([
            { "type": "header", "text": { "type": "plain_text", "text": "Deploy" } },
            { "type": "section", "text": { "type": "mrkdwn", "text": "*Done* for <@U2>" }, "fields": [{ "type": "mrkdwn", "text": "*Env*\nprod" }] },
            { "type": "actions", "elements": [{ "type": "button", "text": { "type": "plain_text", "text": "Roll back" } }] }
        ]);
        let cards = blocks_of("slack:T:U", &blocks, &w);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].title.as_deref(), Some("Deploy"));
        assert_eq!(cards[0].description.as_deref(), Some("**Done** for @bob"));
        assert_eq!((cards[0].fields[0].name.as_str(), cards[0].fields[0].value.as_str()), ("Env", "prod"));
        assert!(cards[0].footer.as_deref().is_some_and(|f| f.contains("Roll back") && f.contains("open in Slack")));
    }

    #[test]
    fn an_old_card_has_its_colour_title_and_words() {
        let w = world();
        let cards = cards_of("slack:T:U", &json!([{ "color": "36a64f", "title": "Build", "title_link": "https://ci.example/1", "text": "_ok_", "fields": [{ "title": "Branch", "value": "main" }] }, { "fallback": "nothing else" }, { "from_url": "https://x.org", "service_name": "X", "title": "A page", "text": "about it" }]), &w);
        assert_eq!(cards.len(), 3);
        assert_eq!((cards[0].color, cards[0].title.as_deref(), cards[0].url.as_deref()), (Some(0x36a64f), Some("Build"), Some("https://ci.example/1")));
        assert_eq!(cards[1].description.as_deref(), Some("nothing else"));
        assert_eq!((cards[2].provider.as_deref(), cards[2].url.as_deref()), (Some("X"), Some("https://x.org")));
    }

    #[test]
    fn a_picture_is_drawn_from_its_thumbnail_and_a_file_is_the_file() {
        let pic = attachment_of("slack:T:U", &json!({ "name": "cat.png", "mimetype": "image/png", "url_private": "https://files.slack.com/files-pri/T-F/cat.png", "thumb_720": "https://files.slack.com/files-tmb/T-F/cat_720.png", "original_w": 10, "original_h": 5 })).unwrap();
        assert_eq!((pic.kind.as_str(), pic.width, pic.filename.as_deref()), ("image", Some(10), Some("cat.png")));
        assert!(pic.path.as_deref().is_some_and(|p| p.ends_with(".png") && p.contains("slack-media")));
        let doc = attachment_of("slack:T:U", &json!({ "name": "a.pdf", "mimetype": "application/pdf", "url_private": "https://files.slack.com/files-pri/T-F/a.pdf" })).unwrap();
        assert!(doc.kind == "file" && doc.path.as_deref().is_some_and(|p| p.ends_with(".bin")) && doc.filename.as_deref() == Some("a.pdf"));
        assert!(attachment_of("slack:T:U", &json!({ "mode": "tombstone" })).is_none());
        assert!(attachment_of("slack:T:U", &json!({ "name": "x", "url_private": "https://evil.example/x" })).is_none());
    }

    #[test]
    fn the_channel_speaking_is_said() {
        let w = world();
        assert_eq!(system_text(&w, &json!({ "subtype": "channel_join", "user": "U2" })), "bob joined");
        assert_eq!(system_text(&w, &json!({ "subtype": "channel_join", "user": "U2", "inviter": "U1" })), "bob joined, added by Ann Lee");
        assert_eq!(system_text(&w, &json!({ "subtype": "channel_topic", "user": "U1", "topic": "*new*" })), "Ann Lee set the topic: **new**");
    }
}
