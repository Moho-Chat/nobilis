//! A Telegram message as moho's: who said it, what it says, what it answers, what came with it.
//!
//! Telegram marks up a message with entities - a kind, an offset and a length, counted in UTF-16 code units - which
//! become the message's `html` (bold, italic, underline, strike, code, a quote, a link, a spoiler) beside its plain
//! `body`. Media is not drawn until Round 4; a message that carries some says what it is in words, after its caption.

use super::media;
use super::peers;
use crate::model::ReplyPreview;
use crate::state::AppState;
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::tl;

/// What the connection knows about the account itself: its name here, which a message it sent is attributed to.
#[derive(Clone)]
pub struct Own {
    pub name: String,
    pub user_id: i64,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// A span to mark: where it starts and ends in UTF-16 units, and the tags that open and close it.
struct Span {
    from: usize,
    to: usize,
    open: String,
    close: &'static str,
}

/// Whether an address in a message may be a link: what a browser or Telegram's own links open, never a script.
fn linkable(url: &str) -> bool {
    match url.split_once(':') {
        Some((scheme, _)) if scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) => {
            // "example.com:8080" is an address with a port, not a scheme.
            scheme.contains('.') || matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "tg" | "ton" | "mailto" | "tel" | "localhost")
        }
        _ => true,
    }
}

fn span_of(entity: &tl::enums::MessageEntity, text16: &[u16]) -> Option<Span> {
    use tl::enums::MessageEntity as E;
    let (offset, length, open, close): (i32, i32, String, &'static str) = match entity {
        E::Bold(e) => (e.offset, e.length, "<b>".into(), "</b>"),
        E::Italic(e) => (e.offset, e.length, "<i>".into(), "</i>"),
        E::Underline(e) => (e.offset, e.length, "<u>".into(), "</u>"),
        E::Strike(e) => (e.offset, e.length, "<s>".into(), "</s>"),
        E::Code(e) => (e.offset, e.length, "<code>".into(), "</code>"),
        E::Pre(e) => (e.offset, e.length, "<pre>".into(), "</pre>"),
        E::Blockquote(e) => (e.offset, e.length, "<blockquote>".into(), "</blockquote>"),
        E::Spoiler(e) => (e.offset, e.length, "<span class=\"spoiler\">".into(), "</span>"),
        E::TextUrl(e) if !linkable(&e.url) => return None,
        E::TextUrl(e) => (e.offset, e.length, format!("<a href=\"{}\">", escape(&e.url)), "</a>"),
        E::Url(e) => {
            // The link is its own text.
            let (from, to) = (e.offset.max(0) as usize, (e.offset.saturating_add(e.length).max(0) as usize).min(text16.len()));
            let target = String::from_utf16_lossy(text16.get(from..to)?);
            let target = if target.contains("://") { target } else { format!("https://{target}") };
            (e.offset, e.length, format!("<a href=\"{}\">", escape(&target)), "</a>")
        }
        _ => return None,
    };
    let from = offset.max(0) as usize;
    let to = (offset.saturating_add(length).max(0) as usize).min(text16.len());
    (from < to).then_some(Span { from, to, open, close })
}

/// The message's text with its entities as html, or `None` when it has none worth drawing.
pub fn entities_html(text: &str, entities: &[tl::enums::MessageEntity]) -> Option<String> {
    let text16: Vec<u16> = text.encode_utf16().collect();
    let mut spans: Vec<Span> = entities.iter().filter_map(|e| span_of(e, &text16)).collect();
    if spans.is_empty() {
        return None;
    }
    // Outer spans open first: by where they start, the longer before the shorter.
    spans.sort_by(|a, b| a.from.cmp(&b.from).then(b.to.cmp(&a.to)));
    let mut out = String::new();
    let mut open: Vec<&Span> = Vec::new();
    let mut next = 0;
    let mut position = 0;
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if !run.is_empty() {
            out.push_str(&escape(run).replace('\n', "<br>"));
            run.clear();
        }
    };
    let mut units = text16.iter().copied().peekable();
    while position <= text16.len() {
        // What ends here closes first, innermost first. Telegram lets two overlap without one holding the other: what
        // was opened inside one that ends is closed with it, and opened again after.
        if let Some(at) = open.iter().position(|s| s.to <= position) {
            flush(&mut run, &mut out);
            let inside = open.split_off(at);
            for span in inside.iter().rev() {
                out.push_str(span.close);
            }
            for span in inside.into_iter().filter(|s| s.to > position) {
                out.push_str(&span.open);
                open.push(span);
            }
        }
        while next < spans.len() && spans[next].from <= position {
            flush(&mut run, &mut out);
            out.push_str(&spans[next].open);
            open.push(&spans[next]);
            next += 1;
        }
        let Some(unit) = units.next() else { break };
        // A character outside the basic plane is two units: take both together.
        let mut pair = vec![unit];
        if (0xD800..0xDC00).contains(&unit) {
            if let Some(low) = units.next() {
                pair.push(low);
                position += 1;
            }
        }
        run.push_str(&String::from_utf16_lossy(&pair));
        position += 1;
    }
    flush(&mut run, &mut out);
    while let Some(last) = open.pop() {
        out.push_str(last.close);
    }
    Some(out)
}

/// What a message with media says it carries, in words.
pub fn media_label(media: &tl::enums::MessageMedia) -> Option<String> {
    use tl::enums::MessageMedia as M;
    Some(match media {
        M::Empty | M::Unsupported => return None,
        // A link's card is the link already in the text.
        M::WebPage(_) => return None,
        M::Photo(_) => "[Photo]".to_string(),
        M::Geo(_) | M::GeoLive(_) => "[Location]".to_string(),
        M::Venue(v) => format!("[Place: {}]", v.title),
        M::Contact(c) => format!("[Contact: {} {}]", c.first_name, c.last_name).trim_end().replace(" ]", "]"),
        M::Poll(p) => format!("[Poll: {}]", poll_question(&p.poll)),
        M::Dice(d) => format!("[{} {}]", d.emoticon, d.value),
        M::Document(d) => match &d.document {
            Some(tl::enums::Document::Document(doc)) => document_label(doc),
            _ => "[File]".to_string(),
        },
        _ => "[Attachment]".to_string(),
    })
}

fn poll_question(poll: &tl::enums::Poll) -> String {
    match poll {
        tl::enums::Poll::Poll(p) => match &p.question {
            tl::enums::TextWithEntities::Entities(t) => t.text.clone(),
        },
    }
}

fn document_label(doc: &tl::types::Document) -> String {
    use tl::enums::DocumentAttribute as A;
    let name = doc.attributes.iter().find_map(|a| if let A::Filename(f) = a { Some(f.file_name.clone()) } else { None });
    for attribute in &doc.attributes {
        match attribute {
            A::Sticker(s) => return format!("[Sticker {}]", s.alt).replace("[Sticker ]", "[Sticker]"),
            A::Audio(a) if a.voice => return "[Voice message]".to_string(),
            A::Audio(a) => return format!("[Audio: {}]", a.title.clone().or(name.clone()).unwrap_or_else(|| "track".to_string())),
            A::Video(v) if v.round_message => return "[Video message]".to_string(),
            A::Video(_) => return format!("[Video{}]", name.map(|n| format!(": {n}")).unwrap_or_default()),
            A::Animated => return "[GIF]".to_string(),
            _ => {}
        }
    }
    format!("[File{}]", name.map(|n| format!(": {n}")).unwrap_or_default())
}

/// What a service message says (somebody joined, the title changed), or `None` for those with nothing to say.
pub fn service_text(who: &str, action: &tl::enums::MessageAction) -> Option<String> {
    use tl::enums::MessageAction as A;
    Some(match action {
        A::ChatCreate(a) => format!("{who} created the group \"{}\"", a.title),
        A::ChatEditTitle(a) => format!("{who} changed the title to \"{}\"", a.title),
        A::ChatEditPhoto(_) => format!("{who} changed the group photo"),
        A::ChatDeletePhoto => format!("{who} removed the group photo"),
        A::ChatAddUser(a) => format!("{who} added {} {}", a.users.len(), if a.users.len() == 1 { "person" } else { "people" }),
        A::ChatDeleteUser(_) => format!("{who} removed somebody from the group"),
        A::ChatJoinedByLink(_) => format!("{who} joined by invite link"),
        A::ChatJoinedByRequest => format!("{who} joined after being approved"),
        A::ChannelCreate(a) => format!("The channel \"{}\" was created", a.title),
        A::PinMessage => format!("{who} pinned a message"),
        A::HistoryClear => "The history was cleared".to_string(),
        A::ScreenshotTaken => format!("{who} took a screenshot"),
        A::ContactSignUp => format!("{who} joined Telegram"),
        A::SetMessagesTtl(a) => if a.period == 0 { "Messages no longer disappear".to_string() } else { format!("Messages now disappear after {} seconds", a.period) },
        // Which way it went is not in the action: `call_line` says it where that is known.
        A::PhoneCall(a) => format!("{who} made a {} call", if a.video { "video" } else { "voice" }),
        A::TopicCreate(a) => format!("{who} created the topic \"{}\"", a.title),
        A::Empty => return None,
        _ => format!("{who} did something Telegram describes in a way moho does not show yet"),
    })
}

/// How long something took, in words: "45 seconds", "2 minutes 5 seconds", "1 hour 3 minutes".
pub fn for_how_long(seconds: i32) -> String {
    let part = |n: i32, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let parts: Vec<String> = [(h, "hour"), (m, "minute"), (if h > 0 { 0 } else { s }, "second")].into_iter().filter(|(n, _)| *n > 0).map(|(n, u)| part(n, u)).collect();
    if parts.is_empty() { part(seconds, "second") } else { parts.join(" ") }
}

/// A call as the history keeps it: the line of text, and the card it is drawn as (an embed of kind "call": `title`
/// what happened, `description` how long it was, `icon` a Material Symbols name, `target` "voice" or "video", which
/// is what calling back makes).
pub fn call_line(call: &tl::types::MessageActionPhoneCall, outgoing: bool) -> (String, crate::model::Embed) {
    use tl::enums::PhoneCallDiscardReason as R;
    let kind = if call.video { "video" } else { "voice" };
    let lasted = call.duration.filter(|d| *d > 0).map(for_how_long);
    let way = if outgoing { "Outgoing" } else { "Incoming" };
    let (title, icon) = match (&call.reason, outgoing) {
        (Some(R::Missed), false) => (format!("Missed {kind} call"), if call.video { "missed_video_call" } else { "phone_missed" }),
        (Some(R::Missed), true) => (format!("Outgoing {kind} call, not answered"), "call_made"),
        (Some(R::Busy), false) => (format!("Declined {kind} call"), "call_end"),
        (Some(R::Busy), true) => (format!("Outgoing {kind} call, declined"), "call_end"),
        (Some(R::MigrateConferenceCall(_)), _) => (format!("{way} {kind} call, which became a group call"), "groups"),
        (Some(R::Disconnect), _) if lasted.is_none() => (format!("{way} {kind} call, could not connect"), "call_end"),
        _ => (format!("{way} {kind} call"), if outgoing { "call_made" } else { "call_received" }),
    };
    let body = match &lasted {
        Some(lasted) => format!("{title}, {lasted}"),
        None => title.clone(),
    };
    let card = crate::model::Embed { title: Some(title), description: lasted, kind: Some("call".to_string()), icon: Some(icon.to_string()), target: Some(kind.to_string()), ..Default::default() };
    (body, card)
}

/// A person's name, for a line that says who did something.
pub fn name_of(peer: &Peer) -> String {
    peers::title_of(peer)
}

/// Everything about a message that is words: the caption or text and what came with it. Where it was forwarded from is
/// said above it (see `forward_preview`), not in it.
pub fn body_of(message: &Message) -> String {
    let mut parts: Vec<String> = Vec::new();
    let text = message.text();
    if !text.is_empty() {
        parts.push(text.to_string());
    }
    if let tl::enums::Message::Message(m) = &message.raw {
        // A picture, a video, a file, a voice message or a sticker is drawn from its attachment: saying it again in
        // words (with the file's name) is noise. Everything else with no picture of its own keeps its label.
        let drawn = matches!(m.media, Some(tl::enums::MessageMedia::Photo(_)) | Some(tl::enums::MessageMedia::Document(_)));
        if let Some(label) = m.media.as_ref().filter(|_| !drawn).and_then(media_label) {
            parts.push(label);
        }
    }
    parts.join("\n")
}

/// Puts a message's link cards in place of those it has.
pub fn show_cards(state: &AppState, buffer_id: &str, id: &str, cards: &[crate::model::Embed]) {
    let Ok(Some(stored)) = state.store.get_message(buffer_id, id) else { return };
    if stored.embeds != cards && state.store.set_message_embeds(buffer_id, id, cards).unwrap_or(false) {
        state.events.emit("messageUpdated", serde_json::json!({ "bufferId": buffer_id, "id": id, "body": stored.body, "edited": false, "embeds": cards, "attachments": stored.attachments }));
    }
}

/// The page a message links to, when Telegram has not finished reading it: the message comes first, without a card.
fn pending_page(message: &tl::enums::Message) -> Option<i64> {
    let tl::enums::Message::Message(m) = message else { return None };
    match m.media.as_ref()? {
        tl::enums::MessageMedia::WebPage(w) => match &w.webpage {
            tl::enums::WebPage::Pending(p) => Some(p.id),
            _ => None,
        },
        _ => None,
    }
}

/// Which messages wait for a page, by account and Telegram's number for the page: the conversation and the message.
type Waiting = std::collections::HashMap<(String, i64), Vec<(String, i32)>>;

fn waiting() -> &'static std::sync::Mutex<Waiting> {
    static WAITING: std::sync::OnceLock<std::sync::Mutex<Waiting>> = std::sync::OnceLock::new();
    WAITING.get_or_init(Default::default)
}

/// Pages waited for at once; one Telegram never says more of should not be remembered for good.
const PAGES: usize = 200;

fn wait_for_page(account_id: &str, page: i64, remote: &str, id: i32) {
    let mut waiting = waiting().lock().unwrap_or_else(|e| e.into_inner());
    if waiting.len() >= PAGES {
        waiting.clear();
    }
    let list = waiting.entry((account_id.to_string(), page)).or_default();
    let one = (remote.to_string(), id);
    if !list.contains(&one) {
        list.push(one);
    }
}

/// The messages that waited for a page Telegram now has (or has given up on: those go without a card).
fn page_came(account_id: &str, page: &tl::enums::WebPage) -> Vec<(String, i32)> {
    let (id, ready) = match page {
        tl::enums::WebPage::Page(p) => (p.id, true),
        tl::enums::WebPage::Empty(p) => (p.id, false),
        _ => return Vec::new(),
    };
    let found = waiting().lock().unwrap_or_else(|e| e.into_inner()).remove(&(account_id.to_string(), id)).unwrap_or_default();
    if ready { found } else { Vec::new() }
}

/// Telegram has read a page (`updateWebPage`): the messages that link to it are asked for again, with their card.
pub fn page_ready(state: &AppState, account_id: &str, handle: &super::Handle, page: &tl::enums::WebPage) {
    for (remote, id) in page_came(account_id, page) {
        let Some(peer) = peers::peer_id_of(&remote) else { continue };
        let (state, account_id, handle) = (state.clone(), account_id.to_string(), handle.clone());
        tokio::spawn(async move {
            use grammers_session::Session;
            let Some(peer) = handle.session.peer_ref(peer).await.ok().flatten() else { return };
            let Ok(found) = handle.client.get_messages_by_id(peer, &[id]).await else { return };
            for message in found.into_iter().flatten() {
                record_named(&state, &account_id, &handle.own, &message, Some(&handle.names));
            }
        });
    }
}

/// The message's words with their formatting, when they have any.
pub fn html_of(message: &Message) -> Option<String> {
    message.fmt_entities().and_then(|e| entities_html(message.text(), e)).filter(|h| !h.is_empty())
}

/// How the first line of an answer that was also forwarded begins.
const FORWARDED: &str = "↪ Forwarded from ";

/// Puts a message as it now is in place of what was kept of it. Its formatting is replaced with its words, or the
/// next reading of the conversation would show what it said before. `attachments` is what it now carries, or `None`
/// where that did not change. `quiet` is a change Telegram asks not to be shown as an edit: a tally or a reaction
/// moved, or a bot changed its buttons. Answers whether anything was different.
pub fn revise(state: &AppState, buffer_id: &str, id: &str, body: &str, html: Option<String>, attachments: Option<&[crate::model::Attachment]>, quiet: bool) -> bool {
    let Ok(Some(stored)) = state.store.get_message(buffer_id, id) else { return false };
    // An answer that was forwarded says so in a first line of ours, which Telegram's words do not have.
    let line = stored.body.split_once('\n').map(|(first, _)| first).filter(|l| l.starts_with(FORWARDED) && !body.starts_with(FORWARDED));
    let (body, html) = match line {
        Some(line) => (format!("{line}\n{body}"), None),
        None => (body.to_string(), html),
    };
    let body = body.as_str();
    let paths = |list: &[crate::model::Attachment]| list.iter().map(|a| a.path.clone()).collect::<Vec<_>>();
    let attachments = attachments.filter(|a| paths(a) != paths(&stored.attachments));
    let same_words = stored.body == body && stored.html == html;
    if same_words && attachments.is_none() {
        return false;
    }
    if let Err(e) = state.store.set_message_html(buffer_id, id, html.as_deref()) {
        tracing::warn!("telegram: keeping an edit's formatting: {e:#}");
    }
    if quiet {
        if let Some(now) = attachments {
            let _ = state.store.update_message_attachments(buffer_id, id, now);
        }
        if stored.body != body {
            let _ = state.store.update_message_body_silent(buffer_id, id, body);
        }
    } else {
        state.runtime.update_message(state, buffer_id, id, body, &[], attachments.unwrap_or(&stored.attachments));
    }
    let mut change = serde_json::json!({ "bufferId": buffer_id, "id": id, "body": body, "html": html, "edited": !quiet });
    if let Some(now) = attachments {
        change["attachments"] = serde_json::json!(now);
    }
    state.events.emit("messageUpdated", change);
    true
}

/// Records a message in its conversation, as it arrived live or as history. `false` when it was already there.
pub fn record(state: &AppState, account_id: &str, own: &Own, message: &Message) -> bool {
    record_named(state, account_id, own, message, None)
}

/// The same, remembering who the sender is for `names` when it is given.
pub fn record_named(state: &AppState, account_id: &str, own: &Own, message: &Message, names: Option<&std::sync::Mutex<std::collections::HashMap<i64, String>>>) -> bool {
    let Some(peer) = message.peer() else { return false };
    record_in(state, account_id, own, message, peer, message.sender(), names)
}

/// The same for a message whose conversation the caller found. A message a person sent in a private chat arrives as
/// a short update that names no one, so the library cannot say who it is from or where it is: the caller asks
/// Telegram, and the other person in a private chat is the sender of everything not sent by the account.
pub fn record_in(state: &AppState, account_id: &str, own: &Own, message: &Message, peer: &Peer, sender: Option<&Peer>, names: Option<&std::sync::Mutex<std::collections::HashMap<i64, String>>>) -> bool {
    let buffer = super::topics::buffer_of_message(state, account_id, peer, &message.raw);
    let outgoing = message.outgoing();
    let sender = sender.or_else(|| (!outgoing && matches!(peer, Peer::User(_))).then_some(peer));
    if let (Some(names), Some(Peer::User(user))) = (names, sender) {
        names.lock().unwrap_or_else(|e| e.into_inner()).insert(user.id().bare_id_unchecked(), name_of(&Peer::User(user.clone())));
    }
    let from = if outgoing {
        own.name.clone()
    } else {
        sender.map(name_of).unwrap_or_else(|| peers::title_of(peer))
    };
    let sender_id = if outgoing { Some(own.user_id.to_string()) } else { message.sender_id().map(peers::remote_id) };
    let ts = message.date().as_second();
    let id = message.id().to_string();

    if let Some(action) = message.action() {
        let (text, cards) = match action {
            tl::enums::MessageAction::PhoneCall(call) => {
                let (text, card) = call_line(call, outgoing);
                (text, vec![card])
            }
            action => {
                let Some(text) = service_text(&from, action) else { return false };
                (text, Vec::new())
            }
        };
        return state.runtime.record_message_at(state, account_id, &buffer.name, &buffer.kind, "Telegram", &text, false, "system", None, Some(id), false, None, cards, Vec::new(), None, Some(ts), None, None);
    }

    let topic_only = matches!(&message.raw, tl::enums::Message::Message(m) if m.reply_to.as_ref().is_some_and(is_topic_root));
    let answered = if topic_only { None } else { reply_preview(state, account_id, &buffer, message) };
    let forward = message.forward_header().map(|h| forward_preview(state, account_id, &h));
    // One slot above a message: an answer wins, and says it was forwarded in its text.
    let (reply, forward_line) = match (answered, forward) {
        (Some(answer), Some(forwarded)) => (Some(answer), Some(format!("{FORWARDED}{}", forwarded.from))),
        (Some(answer), None) => (Some(answer), None),
        (None, forwarded) => (forwarded, None),
    };
    let ask_for_reply = reply.as_ref().filter(|r| r.body.is_empty() && !r.forwarded).map(|r| (r.id.clone(), r.chat.clone()));
    let has_forward_line = forward_line.is_some();
    let body = match forward_line {
        Some(line) => format!("{line}\n{}", body_of(message)),
        None => body_of(message),
    };
    let html = html_of(message);
    // The first line of a forward is words of our own, so the html (made from the text alone) would lose it: a
    // forwarded message is shown as plain text.
    let html = if has_forward_line { None } else { html };
    let attachments = buffer.remote_id.as_deref().map(|remote| media::attachments_of(own.user_id, remote, message)).unwrap_or_default();
    // A post in a channel has no sender but the channel, whose picture it is.
    let avatar = if outgoing { None } else { sender.or(Some(peer)).and_then(|p| media::avatar_url(own.user_id, p)) };
    if let Some(remote) = buffer.remote_id.as_deref() {
        media::prefetch_preview(state, account_id, own.user_id, remote, message);
    }
    let again = attachments.clone();
    let html_again = html.clone();
    let reply_target = ask_for_reply.map(|(reply_id, chat)| {
        // Where the answered message is: the other conversation if it is one, else this.
        let remote = chat.and_then(|c| state.runtime.get_buffer(&c)).and_then(|b| b.remote_id).or_else(|| buffer.remote_id.clone());
        (remote, reply_id)
    });
    let cards = buffer.remote_id.as_deref().map(|remote| media::embeds_of(own.user_id, remote, message)).unwrap_or_default();
    let cards_again = cards.clone();
    let recorded = state.runtime.record_message_at(state, account_id, &buffer.name, &buffer.kind, &from, &body, false, "chat", reply, Some(id.clone()), message.mentioned(), avatar, cards, attachments, sender_id, Some(ts), html, None);
    if !recorded && !cards_again.is_empty() {
        show_cards(state, &buffer.id, &id, &cards_again);
    }
    if let (Some(page), Some(remote)) = (pending_page(&message.raw), buffer.remote_id.as_deref()) {
        wait_for_page(account_id, page, remote, message.id());
    }
    // Read again, a message kept with a label for its picture in its text (earlier builds wrote "[Photo]") loses it.
    if !recorded {
        if let Ok(Some(stored)) = state.store.get_message(&buffer.id, &id) {
            let clean = body.trim_end();
            if stored.body != body && stored.body.starts_with(clean) && stored.body[clean.len()..].trim_start().starts_with('[') && !again.is_empty() {
                state.runtime.update_message_body_only(state, &buffer.id, &id, &body);
            }
        }
    }
    // Read again, a message edited while moho was not looking is shown as it is now.
    if !recorded && matches!(&message.raw, tl::enums::Message::Message(m) if m.edit_date.is_some() && !m.edit_hide) {
        revise(state, &buffer.id, &id, &body, html_again, None, false);
    }
    // Read again, a message already kept without its picture or file gets it: earlier builds kept the text alone.
    if !recorded && !again.is_empty() {
        if let Ok(Some(stored)) = state.store.get_message(&buffer.id, &id) {
            if stored.attachments.is_empty() && state.store.update_message_attachments(&buffer.id, &id, &again).unwrap_or(false) {
                state.events.emit("messageUpdated", serde_json::json!({ "bufferId": buffer.id, "id": id, "body": stored.body, "edited": false, "embeds": stored.embeds, "attachments": again }));
            }
        }
    }
    // The buttons a bot put under it.
    super::keyboards::note(state, &buffer.id, &id, &message.raw, false);
    // What a reply answered, when it was not in hand: asked of Telegram, and the row is filled in when it comes.
    if let Some((Some(remote), reply_id)) = reply_target {
        fill_reply_later(state, account_id, &buffer.id, &id, &remote, &reply_id);
    }
    // A poll that is still open is the conversation's card.
    if let tl::enums::Message::Message(raw) = &message.raw {
        if let Some(tl::enums::MessageMedia::Poll(p)) = &raw.media {
            let (tl::enums::Poll::Poll(poll), tl::enums::PollResults::Results(results)) = (&p.poll, &p.results);
            super::polls::announce(state, &buffer.id, message.id(), poll, results);
        }
    }
    // What people have reacted with, which a message arrives carrying.
    if let tl::enums::Message::Message(m) = &message.raw {
        // How many have answered it, or commented under it if it is a channel's post.
        if let Some(tl::enums::MessageReplies::Replies(r)) = &m.replies {
            if r.replies > 0 {
                state.events.emit("threadCount", serde_json::json!({ "bufferId": buffer.id, "id": id, "count": r.replies }));
            }
        }
        match &m.reactions {
            Some(reactions) => super::reactions::read(state, &buffer.id, &id, reactions),
            // Read again with none: they were taken off while moho was not looking.
            None if !recorded => super::reactions::read_none(state, &buffer.id, &id),
            None => {}
        }
    }
    recorded
}

/// Where a forwarded message came from, as the line above it: the name of the source and, when it was a post in a
/// channel this account has open, where to find it.
fn forward_preview(state: &AppState, account_id: &str, header: &tl::enums::MessageFwdHeader) -> ReplyPreview {
    let tl::enums::MessageFwdHeader::Header(h) = header;
    let source = h.from_id.clone().map(|p| peers::remote_id(grammers_session::types::PeerId::from(p)));
    let origin = source.as_ref().and_then(|remote| state.runtime.list_buffers().into_iter().find(|b| b.account_id == account_id && b.remote_id.as_deref() == Some(remote.as_str())));
    let from = origin.as_ref().map(|b| b.name.clone()).or_else(|| h.from_name.clone()).or_else(|| h.post_author.clone()).unwrap_or_else(|| "somebody".to_string());
    // Only a post in a channel can be gone to: a person's forward has no message of theirs to point at.
    let (chat, id) = match (&origin, h.channel_post) {
        (Some(b), Some(post)) if b.kind == "channel" => (Some(b.id.clone()), post.to_string()),
        _ => (None, String::new()),
    };
    ReplyPreview { id, from, body: String::new(), thread: false, forwarded: true, thread_root: None, chat }
}

/// What a message answers, as the quote above it: the words quoted (or the message answered), who said them, and - when
/// it was said in another conversation - where, so the reader can go there.
fn reply_preview(state: &AppState, account_id: &str, buffer: &crate::model::Buffer, message: &Message) -> Option<ReplyPreview> {
    let reply_id = message.reply_to_message_id()?;
    let header = match &message.raw {
        tl::enums::Message::Message(m) => match &m.reply_to {
            Some(tl::enums::MessageReplyHeader::Header(h)) => Some(h.clone()),
            _ => None,
        },
        _ => None,
    };
    let elsewhere = header
        .as_ref()
        .and_then(|h| h.reply_to_peer_id.clone())
        .map(|p| peers::remote_id(grammers_session::types::PeerId::from(p)))
        .filter(|remote| buffer.remote_id.as_deref() != Some(remote.as_str()));
    let other = elsewhere.as_ref().and_then(|remote| state.runtime.list_buffers().into_iter().find(|b| b.account_id == account_id && b.remote_id.as_deref() == Some(remote.as_str())));
    let source = other.as_ref().map(|b| b.id.clone()).unwrap_or_else(|| buffer.id.clone());
    // A message in a conversation this account has not got open is not one to look for here.
    let stored = if elsewhere.is_some() && other.is_none() { None } else { state.store.get_message(&source, &reply_id.to_string()).ok().flatten() };
    let quote = header.as_ref().and_then(|h| h.quote_text.clone()).filter(|t| !t.trim().is_empty());
    let named = header.as_ref().and_then(|h| h.reply_from.as_ref()).and_then(|f| {
        let tl::enums::MessageFwdHeader::Header(f) = f;
        f.from_name.clone().or_else(|| f.post_author.clone())
    });
    let shown_media = header.as_ref().and_then(|h| h.reply_media.as_ref()).and_then(media_label);
    let from = other.as_ref().map(|b| b.name.clone()).or(named).or_else(|| stored.as_ref().map(|m| m.from.clone())).unwrap_or_default();
    let body = quote.or_else(|| stored.map(|m| if m.body.trim().is_empty() { attachment_words(&m.attachments) } else { m.body })).filter(|b| !b.is_empty()).or(shown_media).unwrap_or_default();
    Some(ReplyPreview { id: reply_id.to_string(), from, body, thread: false, forwarded: false, thread_root: None, chat: other.map(|b| b.id) })
}

/// What a message with only a picture or a file says in a quote, from what it carries.
fn attachment_words(attachments: &[crate::model::Attachment]) -> String {
    let Some(first) = attachments.first() else { return String::new() };
    match (first.kind.as_str(), first.voice) {
        (_, true) => "Voice message".to_string(),
        ("image", _) => "Photo".to_string(),
        ("video", _) => "Video".to_string(),
        ("audio", _) => "Audio".to_string(),
        _ => first.filename.clone().unwrap_or_else(|| "File".to_string()),
    }
}

/// Asks Telegram what a reply answered and fills the quote in.
fn fill_reply_later(state: &AppState, account_id: &str, buffer_id: &str, msg_id: &str, remote: &str, reply_id: &str) {
    let (Some(handle), Some(id), Ok(reply)) = (state.runtime.telegram_handle(account_id), peers::peer_id_of(remote), reply_id.parse::<i32>()) else { return };
    let (state, buffer_id, msg_id) = (state.clone(), buffer_id.to_string(), msg_id.to_string());
    tokio::spawn(async move {
        use grammers_session::Session;
        let Some(peer) = handle.session.peer_ref(id).await.ok().flatten() else { return };
        let Ok(found) = handle.client.get_messages_by_id(peer, &[reply]).await else { return };
        let Some(Some(original)) = found.into_iter().next() else { return };
        let body = body_of(&original);
        let from = original.sender().map(name_of).unwrap_or_else(|| original.peer().map(peers::title_of).unwrap_or_default());
        if !body.is_empty() {
            state.runtime.fill_reply_preview(&state, &buffer_id, &msg_id, &from, &body);
        }
    });
}

/// In a group with topics every message "replies" to its topic's first message; that is where it is, not who it
/// answers. A real reply names a message and the topic it is in as well.
fn is_topic_root(header: &tl::enums::MessageReplyHeader) -> bool {
    matches!(header, tl::enums::MessageReplyHeader::Header(h) if h.forum_topic && h.reply_to_top_id.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tl::types as t;

    fn bold(offset: i32, length: i32) -> tl::enums::MessageEntity {
        tl::enums::MessageEntity::Bold(t::MessageEntityBold { offset, length })
    }
    fn italic(offset: i32, length: i32) -> tl::enums::MessageEntity {
        tl::enums::MessageEntity::Italic(t::MessageEntityItalic { offset, length })
    }

    #[test]
    fn formatting_that_overlaps_is_closed_and_opened_again() {
        // *abc* over 0..3 and _bcd_ over 1..4.
        assert_eq!(entities_html("abcde", &[bold(0, 3), italic(1, 3)]).unwrap(), "<b>a<i>bc</i></b><i>d</i>e");
        // Numbers out of all reason are cut to the text.
        assert_eq!(entities_html("ab", &[bold(1, i32::MAX)]).unwrap(), "a<b>b</b>");
    }

    #[test]
    fn a_message_whose_page_was_still_being_read_is_asked_for_when_it_is_there() {
        let done = |id| tl::enums::WebPage::Empty(t::WebPageEmpty { id, url: None });
        wait_for_page("telegram:pages", 7, "-1001", 5);
        wait_for_page("telegram:pages", 7, "-1001", 5);
        assert!(page_came("telegram:other", &done(7)).is_empty());
        assert_eq!(waiting().lock().unwrap()[&("telegram:pages".to_string(), 7)], vec![("-1001".to_string(), 5)], "once, and not another account's");
        assert!(page_came("telegram:pages", &done(7)).is_empty(), "there is no such page: no card to fetch");
        assert!(!waiting().lock().unwrap().contains_key(&("telegram:pages".to_string(), 7)));
    }

    #[test]
    fn a_link_that_would_run_something_is_only_words() {
        let link = |url: &str| entities_html("here", &[t::MessageEntityTextUrl { offset: 0, length: 4, url: url.into() }.into()]);
        assert_eq!(link("https://example.org/"), Some("<a href=\"https://example.org/\">here</a>".into()));
        assert!(link("tg://resolve?domain=x").is_some() && link("example.org:8080/a").is_some());
        assert_eq!(link("JavaScript:alert(1)"), None);
        assert_eq!(link("file:///etc/passwd"), None);
    }

    #[test]
    fn an_edit_replaces_the_formatting_and_keeps_the_picture() {
        let state = crate::backend::kick::testkit::simulated_daemon("telegram-revise");
        let buffer = state.runtime.ensure_buffer(&state, "telegram:1", "Ada", "dm");
        let picture = crate::model::Attachment { kind: "image".into(), path: Some("a.jpg".into()), ..Default::default() };
        state.runtime.record_message_at(&state, "telegram:1", "Ada", "dm", "Ada", "old words", false, "chat", None, Some("5".into()), false, None, Vec::new(), vec![picture], None, Some(100), Some("<b>old</b> words".into()), None);
        let now = || state.store.get_message(&buffer.id, "5").unwrap().unwrap();
        // A reaction moved: nothing about the message did.
        assert!(!revise(&state, &buffer.id, "5", "old words", Some("<b>old</b> words".into()), None, true));
        assert!(!now().edited);
        assert!(revise(&state, &buffer.id, "5", "new words", None, None, false));
        assert_eq!((now().body.as_str(), now().html, now().attachments.len(), now().edited), ("new words", None, 1, true));
    }

    fn header(forum_topic: bool, msg: i32, top: Option<i32>) -> tl::enums::MessageReplyHeader {
        tl::enums::MessageReplyHeader::Header(t::MessageReplyHeader {
            reply_to_scheduled: false,
            forum_topic,
            quote: false,
            reply_to_ephemeral: false,
            reply_to_msg_id: Some(msg),
            reply_to_peer_id: None,
            reply_from: None,
            reply_media: None,
            reply_to_top_id: top,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            todo_item_id: None,
            poll_option: None,
        })
    }

    #[test]
    fn a_message_in_a_topic_is_not_a_reply_to_the_topic() {
        assert!(is_topic_root(&header(true, 10, None)));
        assert!(!is_topic_root(&header(true, 55, Some(10))), "answering a message inside the topic");
        assert!(!is_topic_root(&header(false, 10, None)), "an ordinary reply");
    }

    #[test]
    fn entities_become_html_and_nest() {
        assert_eq!(entities_html("hello world", &[bold(0, 5)]).unwrap(), "<b>hello</b> world");
        assert_eq!(entities_html("a bc d", &[bold(2, 2), italic(2, 1)]).unwrap(), "a <b><i>b</i>c</b> d");
        assert_eq!(entities_html("plain", &[]), None);
        // The text is escaped, and a line break is one.
        assert_eq!(entities_html("a < b\nc", &[bold(0, 1)]).unwrap(), "<b>a</b> &lt; b<br>c");
    }

    #[test]
    fn offsets_are_in_utf16_units_so_an_emoji_before_the_text_moves_it_by_two() {
        // "😀 hi": the emoji is two units, the space one, so "hi" starts at 3.
        assert_eq!(entities_html("😀 hi", &[bold(3, 2)]).unwrap(), "😀 <b>hi</b>");
        // A span that runs past the end is cut at it rather than panicking.
        assert_eq!(entities_html("ab", &[bold(1, 50)]).unwrap(), "a<b>b</b>");
    }

    #[test]
    fn a_link_is_its_own_text_or_its_url_and_a_bare_domain_gets_a_scheme() {
        let url = tl::enums::MessageEntity::Url(t::MessageEntityUrl { offset: 4, length: 11 });
        assert_eq!(entities_html("see example.com now", &[url]).unwrap(), "see <a href=\"https://example.com\">example.com</a> now");
        let text_url = tl::enums::MessageEntity::TextUrl(t::MessageEntityTextUrl { offset: 0, length: 4, url: "https://a.example/?q=1&r=2".into() });
        assert_eq!(entities_html("here", &[text_url]).unwrap(), "<a href=\"https://a.example/?q=1&amp;r=2\">here</a>");
    }

    #[test]
    fn service_messages_say_who_did_what() {
        let title = tl::enums::MessageAction::ChatEditTitle(t::MessageActionChatEditTitle { title: "Lunch".into() });
        assert_eq!(service_text("Ann", &title).as_deref(), Some("Ann changed the title to \"Lunch\""));
        assert_eq!(service_text("Ann", &tl::enums::MessageAction::PinMessage).as_deref(), Some("Ann pinned a message"));
        assert_eq!(service_text("Ann", &tl::enums::MessageAction::Empty), None);
    }

    #[test]
    fn a_call_in_the_history_says_how_it_went() {
        use tl::enums::PhoneCallDiscardReason as R;
        let line = |outgoing: bool, video: bool, reason: Option<R>, duration: Option<i32>| {
            let (body, card) = call_line(&tl::types::MessageActionPhoneCall { video, call_id: 1, reason, duration }, outgoing);
            assert_eq!((card.kind.as_deref(), card.target.as_deref()), (Some("call"), Some(if video { "video" } else { "voice" })));
            assert_eq!(card.description.is_some(), duration.is_some());
            (body, card.icon.unwrap())
        };
        assert_eq!(line(false, false, Some(R::Missed), None), ("Missed voice call".into(), "phone_missed".into()));
        assert_eq!(line(false, true, Some(R::Missed), None), ("Missed video call".into(), "missed_video_call".into()));
        assert_eq!(line(true, false, Some(R::Missed), None).0, "Outgoing voice call, not answered");
        assert_eq!(line(false, false, Some(R::Busy), None).0, "Declined voice call");
        assert_eq!(line(true, true, Some(R::Busy), None).0, "Outgoing video call, declined");
        assert_eq!(line(true, false, Some(R::Hangup), Some(125)), ("Outgoing voice call, 2 minutes 5 seconds".into(), "call_made".into()));
        assert_eq!(line(false, true, None, Some(3661)).0, "Incoming video call, 1 hour 1 minute");
        assert_eq!(line(false, false, Some(R::Disconnect), None).0, "Incoming voice call, could not connect");
        assert_eq!((for_how_long(0), for_how_long(1), for_how_long(60)), ("0 seconds".into(), "1 second".into(), "1 minute".into()));
    }
}
