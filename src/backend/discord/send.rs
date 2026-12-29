//! Everything this client says: messages, edits, deletions, reactions.
//!
//! The writing half of `messages`, kept apart from it because the two are
//! asymmetric in a way worth seeing - reading is parsing whatever arrives,
//! and writing is a small set of deliberate requests, each of which can be
//! refused.

use crate::net::body::Bounded as _;
use super::*;

/// How long a "typing" notice stands before it should be forgotten.
///
/// Discord sends no "stopped typing" event and its own client expires the
/// indicator after ten seconds, so this is that convention rather than a
/// number from the protocol. Matrix does carry a timeout of its own, and
/// uses this as what to ask for.
pub const TYPING_TTL_MS: u64 = 10_000;

/// Builds the `message_reference` object Discord expects for a native
/// reply - the same mechanism its own clients use, not a quoted-text
/// convention layered on top.
pub(super) fn reply_reference(reply_to_id: Option<&str>) -> Option<Value> {
    reply_to_id.map(|id| json!({ "message_id": id }))
}

/// A message's reply fields: the reference, and - when the person turned the
/// "@ ON" switch off - the instruction not to ping the author. Discord pings
/// the one answered by default, and `allowed_mentions` is how its own client
/// says not to; everything else the message mentions stays allowed.
pub(super) fn put_reply(payload: &mut Value, reply_to_id: Option<&str>, ping_author: bool) {
    if let Some(reference) = reply_reference(reply_to_id) {
        payload["message_reference"] = reference;
        if !ping_author {
            payload["allowed_mentions"] = json!({ "parse": ["users", "roles", "everyone"], "replied_user": false });
        }
    }
}

/// Says where the message answered is, as Discord's clients do: the channel, and the server where there is one. The id
/// alone is enough for the API, and is not what its own clients send.
pub(super) fn put_reply_place(payload: &mut Value, channel_id: &str, guild_id: Option<&str>) {
    if payload["message_reference"].is_object() {
        payload["message_reference"]["channel_id"] = Value::from(channel_id);
        if let Some(guild) = guild_id {
            payload["message_reference"]["guild_id"] = Value::from(guild);
        }
    }
}

/// Said when Discord refuses a message that creates one: a captcha closes the place for a while (moho does not answer
/// those, and trying again is what escalates), a channel's slowmode says how long is left, anything else is as
/// `refusal_text` has it.
pub(super) fn refused(state: &AppState, buffer_id: &str, status: reqwest::StatusCode, text: &str) -> String {
    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    if parsed.get("captcha_key").is_some() {
        super::send_guard::hold_captcha(state, buffer_id);
        return "Discord asked for a captcha before this message. moho does not answer Discord's captchas - trying again is what gets an account blocked - so this place is closed to it for a while: say something here from Discord's own app.".to_string();
    }
    if parsed["code"].as_u64() == Some(20016) {
        let seconds = parsed["retry_after"].as_f64().unwrap_or(0.0).ceil() as u64;
        return format!("This channel has slowmode on: wait {} more seconds.", seconds.max(1));
    }
    refusal_text(status, text)
}

/// REST message send - Discord's gateway is receive-only from the client's
/// perspective for user accounts; sending is always a plain HTTP POST.
/// Turns the names somebody typed into the mentions Discord understands.
///
/// Discord pings on `<@id>` and on nothing else: a literal "@alice" is text.
/// So every mention typed in this client reached the channel looking right
/// and notifying nobody - which is worse than not being able to mention at
/// all, because it looks like it worked.
///
/// Longest name first, because display names overlap: a channel with "Sam"
/// and "Sam Vimes" in it must not turn "@Sam Vimes" into a ping for Sam
/// followed by the word "Vimes".
///
/// `@everyone` and `@here` are left exactly as typed. They are Discord's own
/// keywords, not names, and rewriting them would be inventing an id for
/// something that has none.
pub(super) fn resolve_outgoing_mentions(body: &str, mut candidates: Vec<(String, String)>) -> String {
    candidates.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    let mut out = body.to_string();
    for (name, id) in candidates {
        if name.is_empty() || name.eq_ignore_ascii_case("everyone") || name.eq_ignore_ascii_case("here") {
            continue;
        }
        out = replace_mention(&out, &name, &id);
    }
    out
}

/// One name, everywhere it was typed as a mention.
///
/// Case-insensitive, because nobody types capitals the way a display name
/// carries them - and bounded, so "@sam" inside "email@sample.org" is left
/// alone: the "@" must start a word, and the name must end one.
pub(super) fn replace_mention(body: &str, name: &str, id: &str) -> String {
    let lower_body = body.to_lowercase();
    let needle = format!("@{}", name.to_lowercase());
    let mut out = String::with_capacity(body.len());
    let mut cursor = 0usize;

    while let Some(found) = lower_body[cursor..].find(&needle) {
        let start = cursor + found;
        let end = start + needle.len();
        let before_ok = start == 0 || body[..start].chars().next_back().is_some_and(|c| c.is_whitespace() || c == '(');
        let after_ok = body[end..]
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | ')' | '\''));
        out.push_str(&body[cursor..start]);
        if before_ok && after_ok {
            // A role id arrives with its own "&" already on it, which is
            // the only difference between the two forms Discord accepts.
            out.push_str(&format!("<@{id}>"));
        } else {
            out.push_str(&body[start..end]);
        }
        cursor = end;
    }
    out.push_str(&body[cursor..]);
    out
}

#[cfg(test)]
mod mention_tests {
    use super::resolve_outgoing_mentions;

    fn people() -> Vec<(String, String)> {
        vec![
            ("Sam".into(), "1".into()),
            ("Sam Vimes".into(), "2".into()),
            ("alice".into(), "3".into()),
        ]
    }

    /// The whole point: Discord pings on `<@id>` and treats "@alice" as text,
    /// so a mention that is not rewritten reaches the channel looking right
    /// and notifying nobody.
    #[test]
    fn a_typed_name_becomes_the_id_discord_pings_on() {
        assert_eq!(resolve_outgoing_mentions("@alice hello", people()), "<@3> hello");
        assert_eq!(resolve_outgoing_mentions("hello @alice", people()), "hello <@3>");
        assert_eq!(resolve_outgoing_mentions("(@alice)", people()), "(<@3>)");
        assert_eq!(resolve_outgoing_mentions("@alice, hello", people()), "<@3>, hello");
    }

    /// Display names overlap. Longest first, or "@Sam Vimes" becomes a ping
    /// for Sam followed by the loose word "Vimes".
    #[test]
    fn the_longer_name_wins() {
        assert_eq!(resolve_outgoing_mentions("@Sam Vimes hi", people()), "<@2> hi");
        assert_eq!(resolve_outgoing_mentions("@Sam hi", people()), "<@1> hi");
    }

    #[test]
    fn case_does_not_matter_but_word_boundaries_do() {
        assert_eq!(resolve_outgoing_mentions("@ALICE hi", people()), "<@3> hi");
        // Inside a word: an address, not a mention.
        assert_eq!(resolve_outgoing_mentions("mail@alice.example", people()), "mail@alice.example");
        // A longer name that merely starts with a known one.
        assert_eq!(resolve_outgoing_mentions("@alicent hi", people()), "@alicent hi");
    }

    /// Discord's own keywords are not names and have no id to become.
    #[test]
    fn everyone_and_here_are_left_alone() {
        let mut roster = people();
        roster.push(("everyone".into(), "9".into()));
        roster.push(("here".into(), "10".into()));
        assert_eq!(resolve_outgoing_mentions("@everyone look", roster.clone()), "@everyone look");
        assert_eq!(resolve_outgoing_mentions("@here look", roster), "@here look");
    }

    /// Roles are tagged the same way, with an ampersand in the id - which is
    /// carried on the id itself so one rewrite handles both.
    #[test]
    fn a_role_becomes_a_role_mention() {
        let roster = vec![("Gaymer Word User".to_string(), "&42".to_string())];
        assert_eq!(resolve_outgoing_mentions("@Gaymer Word User look", roster), "<@&42> look");
    }

    #[test]
    fn text_with_no_mentions_is_untouched() {
        assert_eq!(resolve_outgoing_mentions("just talking", people()), "just talking");
        assert_eq!(resolve_outgoing_mentions("", people()), "");
    }
}

/// Everybody this conversation could be talking about: the channel's own
/// member list first, then anybody this account has seen elsewhere.
///
/// The roster is what a person is looking at when they type a name, so it is
/// the authority; the wider cache catches somebody who has left the visible
/// window but is still in the conversation.
pub(super) fn mention_candidates(state: &AppState, account_id: &str, buffer_id: &str) -> Vec<(String, String)> {
    let mut candidates: Vec<(String, String)> = Vec::new();
    if let Some(members) = state.runtime.get_presence(buffer_id) {
        for member in members.as_array().into_iter().flatten() {
            if let (Some(nick), Some(id)) = (member["nick"].as_str(), member["userId"].as_str()) {
                candidates.push((nick.to_string(), id.to_string()));
            }
        }
    }
    // Roles are mentioned as `<@&id>` - the same shape with an ampersand -
    // and a guild's mentionable roles are as much a thing people tag as its
    // members are.
    if let Some(guild) = state
        .runtime
        .get_buffer(buffer_id)
        .and_then(|b| b.group_id)
        .and_then(|g| g.rsplit_once("guild:").map(|(_, id)| id.to_string()))
    {
        for role in state.runtime.discord_mentionable_roles(&guild) {
            if let (Some(name), Some(id)) = (role["name"].as_str(), role["id"].as_str()) {
                candidates.push((name.to_string(), format!("&{id}")));
            }
        }
    }
    candidates.extend(state.runtime.discord_known_names(account_id));
    candidates
}

/// Sends somebody else's message on, as a forward.
///
/// Not a copy with quotation marks round it: Discord has a forward of its own,
/// and it is a message whose entire content is a reference to another one. The
/// server takes the snapshot, so what arrives at the far end is the original -
/// which is how a forward carries pictures and embeds this client never
/// re-uploads.
///
/// The source channel is named as well as the message, because a forward
/// crosses rooms and servers, and that is the whole point of it.
pub async fn forward_message(
    state: &AppState,
    from_buffer: &str,
    message_id: &str,
    to_buffer: &str,
    token: &str,
) -> Result<()> {
    let source_channel = state
        .runtime
        .get_discord_channel(from_buffer)
        .ok_or_else(|| anyhow!("that message is not in a Discord conversation"))?;
    let target_channel = state
        .runtime
        .get_discord_channel(to_buffer)
        .ok_or_else(|| anyhow!("there is no Discord conversation to send it to"))?;
    super::send_guard::ensure_may_speak(state, to_buffer).await?;
    let _turn = super::send_guard::channel_turn(&target_channel).await;
    let mut reference = json!({
        // 1 is Discord's own number for a forward, as against 0 for a reply.
        "type": 1,
        "channel_id": source_channel,
        "message_id": message_id,
    });
    // Where it is from, when it is from a server. A direct message has no
    // guild, and naming one would be a claim the server would refuse.
    if let Some(guild_id) = state.runtime.get_discord_guild(from_buffer) {
        reference["guild_id"] = json!(guild_id);
    }
    let resp = send_write(
        http_client_for(token)
            .post(format!("{API_BASE}/channels/{target_channel}/messages"))
            .header("Authorization", token)
            .json(&{
                let mut payload = json!({ "content": "", "message_reference": reference });
                super::send_guard::stamp(&mut payload);
                payload
            }),
    )
    .await
    .context("forwarding the message")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refused(state, to_buffer, status, &text));
    }
    super::send_guard::record_own_send(to_buffer);
    super::send_guard::note_sent(resp).await;
    Ok(())
}

pub async fn send_message(state: &AppState, buffer_id: &str, token: &str, body: &str, reply_to_id: Option<&str>, reply_ping: bool) -> Result<()> {
    let started = std::time::Instant::now();
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    // Nothing is said anywhere the account has not spoken before: see send_guard.
    super::send_guard::ensure_may_speak(state, buffer_id).await?;
    let account_id = state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default();
    let content = resolve_outgoing_mentions(body, mention_candidates(state, &account_id, buffer_id));
    super::send_guard::check_text(&content, state.runtime.discord_premium(&account_id), false)?;
    let mut payload = json!({ "content": content });
    put_reply(&mut payload, reply_to_id, reply_ping);
    put_reply_place(&mut payload, &channel_id, state.runtime.get_discord_guild(buffer_id).as_deref());
    super::send_guard::stamp(&mut payload);
    // One send at a time to a channel, and each a moment after the last.
    let _turn = super::send_guard::channel_turn(&channel_id).await;
    super::send_guard::take_turn(&account_id, false).await;
    let turn = started.elapsed();
    let resp = send_write(
        http_client_for(token)
        .post(format!("{API_BASE}/channels/{channel_id}/messages"))
        .header("Authorization", token)
        .json(&payload)
        )
    .await
        .context("sending Discord message")?;
    // A send slow enough to be felt says where the time went.
    if started.elapsed() >= std::time::Duration::from_secs(2) {
        tracing::info!(
            "discord: a message took {}ms to send ({}ms before it was its turn: checks and the channel's queue)",
            started.elapsed().as_millis(),
            turn.as_millis()
        );
    }
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refused(state, buffer_id, status, &text));
    }
    super::send_guard::record_own_send(buffer_id);
    super::send_guard::note_sent(resp).await;
    Ok(())
}

/// The most files Discord takes in one message.
pub const MAX_ATTACHMENTS: usize = 10;

/// Counts the bytes of an upload as they are taken from the files, and says
/// how far it has got.
///
/// The files are streamed rather than read whole, so the count is real: what
/// has been handed to the connection, which can run a little ahead of what the
/// network has carried - by about what its buffers hold - until the last chunk,
/// after which the wait for Discord's answer is said separately.
struct Meter {
    sent: std::sync::atomic::AtomicU64,
    total: u64,
    /// When the last report went out, and what it said.
    last: std::sync::Mutex<(std::time::Instant, u64)>,
    progress: Option<crate::upload::Progress>,
    /// The least time between two reports.
    gap: std::time::Duration,
}

impl Meter {
    const HOST: &'static str = "Discord";
    const GAP: std::time::Duration = std::time::Duration::from_millis(120);

    fn add(&self, n: usize) {
        use std::sync::atomic::Ordering;
        let Some(progress) = &self.progress else { return };
        let sent = self.sent.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
        let mut last = self.last.lock().unwrap();
        if sent >= self.total {
            // Everything is out; what is left is Discord's answer.
            if last.1 != self.total {
                *last = (std::time::Instant::now(), self.total);
                progress.at(crate::upload::Phase::Waiting, self.total as usize, Self::HOST);
            }
        } else if last.0.elapsed() >= self.gap && sent - last.1 >= self.total / 200 {
            // Often enough to look like movement, not so often that a fast
            // link floods the socket to the window with events.
            *last = (std::time::Instant::now(), sent);
            progress.sent(sent, self.total, Self::HOST);
        }
    }
}

/// A file as one part of the upload, read from disk as it is sent and counted
/// by `meter` as it goes.
fn counted_part(path: &str, name: &str, len: u64, meter: std::sync::Arc<Meter>) -> Result<reqwest::multipart::Part> {
    let file = std::fs::File::open(path).with_context(|| format!("reading {path}"))?;
    let stream = tokio_util::io::ReaderStream::with_capacity(tokio::fs::File::from_std(file), 64 * 1024);
    let counted = futures::StreamExt::map(stream, move |chunk| {
        if let Ok(bytes) = &chunk {
            meter.add(bytes.len());
        }
        chunk
    });
    Ok(reqwest::multipart::Part::stream_with_length(reqwest::Body::wrap_stream(counted), len).file_name(name.to_string()))
}

/// The name a file goes up under. Discord hides an attachment behind a
/// spoiler when its name starts with `SPOILER_` - there is no flag for it - so
/// that is how one is sent, and every other client reads it the same way.
fn upload_name(name: &str, spoiler: bool) -> String {
    const MARK: &str = "SPOILER_";
    if spoiler && !name.starts_with(MARK) {
        format!("{MARK}{name}")
    } else {
        name.to_string()
    }
}

/// The "+" attachment button's backend: a single multipart POST carrying
/// both the message JSON (as a `payload_json` part) and the files (as
/// `files[0]`, `files[1]`...) - Discord's documented way to send attachments
/// inline with a message in one request, no separate upload-then-attach step
/// needed for files under the account's size limit. Up to ten files make one
/// message, which is what Discord's own client does with several chosen at
/// once.
pub async fn send_attachments(
    state: &AppState,
    buffer_id: &str,
    token: &str,
    body: &str,
    attachments: &[(String, bool)],
    reply: (Option<&str>, bool),
    progress: Option<&crate::upload::Progress>,
) -> Result<()> {
    use crate::upload::Phase;
    // Who is answered, and whether they are told.
    let (reply_to_id, reply_ping) = reply;
    if attachments.is_empty() {
        bail!("no file to send");
    }
    if attachments.len() > MAX_ATTACHMENTS {
        bail!("Discord takes at most {MAX_ATTACHMENTS} files in one message");
    }
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    super::send_guard::ensure_may_speak(state, buffer_id).await?;
    let _turn = super::send_guard::channel_turn(&channel_id).await;
    if let Some(p) = progress {
        p.at(Phase::Preparing, 0, Meter::HOST);
    }
    // Sizes first, from the files themselves, so the ring has its whole
    // length before the first byte goes.
    let mut files = Vec::with_capacity(attachments.len());
    let mut total = 0u64;
    for (path, spoiler) in attachments {
        let len = tokio::fs::metadata(path).await.with_context(|| format!("reading {path}"))?.len();
        let name = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let name = upload_name(name, *spoiler);
        total += len;
        files.push((path.clone(), name, len));
    }
    // What Discord would refuse is refused here, before any of it is sent.
    super::send_guard::ensure_fits(state, buffer_id, &files)?;
    // A caption is a message like any other, so a name typed in one is a
    // mention like any other.
    let account_id = state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default();
    let content = resolve_outgoing_mentions(body, mention_candidates(state, &account_id, buffer_id));
    super::send_guard::check_text(&content, state.runtime.discord_premium(&account_id), true)?;
    let mut payload = json!({ "content": content });
    put_reply(&mut payload, reply_to_id, reply_ping);
    put_reply_place(&mut payload, &channel_id, state.runtime.get_discord_guild(buffer_id).as_deref());
    super::send_guard::stamp(&mut payload);
    // A file does not follow straight on from a message.
    super::send_guard::take_turn(&account_id, true).await;
    if let Some(p) = progress {
        p.sent(0, total, Meter::HOST);
    }

    let meter = std::sync::Arc::new(Meter {
        sent: std::sync::atomic::AtomicU64::new(0),
        total,
        last: std::sync::Mutex::new((std::time::Instant::now(), 0)),
        progress: progress.cloned(),
        gap: Meter::GAP,
    });
    let uploads: Vec<Upload> = files.iter().map(|(path, name, len)| Upload { path: path.clone(), name: name.clone(), len: *len, voice: None }).collect();
    let resp = match upload_in_steps(state, token, &channel_id, &uploads, &mut payload, &meter).await? {
        Some(resp) => resp,
        // Where the way Discord's own apps send files is not there, the one bots use is.
        None => {
            let client = http_client_for(token);
            let url = format!("{API_BASE}/channels/{channel_id}/messages");
            for key in ["attachments", "type", "sticker_ids", "channel_id"] {
                if let Some(object) = payload.as_object_mut() {
                    object.remove(key);
                }
            }
            send_write_rebuilt(|| {
                // Built afresh for every try: a streamed body is used up by sending it, so a rate-limited request has
                // to open its files again.
                let meter = std::sync::Arc::new(Meter {
                    sent: std::sync::atomic::AtomicU64::new(0),
                    total,
                    last: std::sync::Mutex::new((std::time::Instant::now(), 0)),
                    progress: progress.cloned(),
                    gap: Meter::GAP,
                });
                let mut form = reqwest::multipart::Form::new().text("payload_json", payload.to_string());
                for (i, (path, name, len)) in files.iter().enumerate() {
                    form = form.part(format!("files[{i}]"), counted_part(path, name, *len, meter.clone())?);
                }
                Ok(client.post(&url).header("Authorization", token).multipart(form))
            })
            .await
            .context("uploading Discord attachment")?
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refused(state, buffer_id, status, &text));
    }
    super::send_guard::record_own_send(buffer_id);
    super::send_guard::note_sent(resp).await;
    Ok(())
}

/// A file on its way, and what it is when it is a voice message.
struct Upload {
    path: String,
    name: String,
    len: u64,
    /// A voice message's duration and waveform.
    voice: Option<(f64, String)>,
}

/// What Discord answered to a request for somewhere to put the files: for each, by its place in the request, where to
/// send its bytes and the name to give the message. None when the answer is not that.
fn parse_slots(body: &Value, count: usize) -> Option<Vec<(String, String)>> {
    let list = body["attachments"].as_array()?;
    let mut slots: Vec<Option<(String, String)>> = vec![None; count];
    for slot in list {
        let id = slot["id"].as_u64().or_else(|| slot["id"].as_str().and_then(|s| s.parse().ok()))? as usize;
        let url = slot["upload_url"].as_str().filter(|u| u.starts_with("https://"))?;
        let name = slot["upload_filename"].as_str().filter(|n| !n.is_empty())?;
        *slots.get_mut(id)? = Some((url.to_string(), name.to_string()));
    }
    slots.into_iter().collect()
}

/// The `attachments` a message names once its files are uploaded.
fn attachments_named(uploads: &[Upload], slots: &[(String, String)]) -> Value {
    Value::Array(
        uploads
            .iter()
            .zip(slots)
            .enumerate()
            .map(|(i, (upload, (_, uploaded)))| {
                let mut entry = json!({ "id": i.to_string(), "filename": upload.name, "uploaded_filename": uploaded });
                if let Some((duration, waveform)) = &upload.voice {
                    entry["duration_secs"] = json!(duration);
                    entry["waveform"] = json!(waveform);
                }
                entry
            })
            .collect(),
    )
}

/// The body of an upload: the file, read from disk as it goes, counted by `meter`.
fn counted_body(path: &str, meter: std::sync::Arc<Meter>) -> Result<reqwest::Body> {
    let file = std::fs::File::open(path).with_context(|| format!("reading {path}"))?;
    let stream = tokio_util::io::ReaderStream::with_capacity(tokio::fs::File::from_std(file), 64 * 1024);
    let counted = futures::StreamExt::map(stream, move |chunk| {
        if let Ok(bytes) = &chunk {
            meter.add(bytes.len());
        }
        chunk
    });
    Ok(reqwest::Body::wrap_stream(counted))
}

/// Sends files the way Discord's own apps do: ask where to put them (a file too big is refused here, before a byte
/// goes), put each there, then send the message with the files named - not the way bots do, with the bytes inside the
/// message. Returns the answer to the message, or `None` when Discord has no such way to offer (the endpoint is
/// missing, or answers something that is not slots) and the old one is to be used.
async fn upload_in_steps(
    state: &AppState,
    token: &str,
    channel_id: &str,
    uploads: &[Upload],
    payload: &mut Value,
    meter: &std::sync::Arc<Meter>,
) -> Result<Option<reqwest::Response>> {
    let _ = state;
    let request = json!({
        "files": uploads.iter().enumerate().map(|(i, u)| json!({ "filename": u.name, "file_size": u.len, "id": i.to_string() })).collect::<Vec<_>>(),
    });
    let resp = send_write(
        http_client_for(token).post(format!("{API_BASE}/channels/{channel_id}/attachments")).header("Authorization", token).json(&request),
    )
    .await
    .context("asking Discord where to put the files")?;
    let status = resp.status();
    if matches!(status.as_u16(), 404 | 405 | 501) {
        return Ok(None);
    }
    if status.as_u16() == 413 {
        bail!("Discord says a file is too big to send here");
    }
    if !status.is_success() {
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, "asking where to put the files"));
    }
    let body: Value = resp.read_json().await.context("reading where Discord said to put the files")?;
    let Some(slots) = parse_slots(&body, uploads.len()) else { return Ok(None) };

    // The bytes go to the address Discord gave, which is another host: none of Discord's headers go with them.
    let storage = bare_client_for(token);
    for (upload, (url, _)) in uploads.iter().zip(&slots) {
        let put = storage
            .put(url)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, upload.len)
            .body(counted_body(&upload.path, meter.clone())?)
            .send()
            .await
            .with_context(|| format!("uploading {}", upload.name))?;
        if !put.status().is_success() {
            bail!("Discord's storage refused {} ({})", upload.name, put.status());
        }
    }

    payload["attachments"] = attachments_named(uploads, &slots);
    payload["type"] = json!(0);
    payload["sticker_ids"] = json!([]);
    payload["channel_id"] = json!(channel_id);
    // A message that names its files is not sent as a bare one.
    if let Some(object) = payload.as_object_mut() {
        object.remove("tts");
        if object.get("flags") == Some(&json!(0)) {
            object.remove("flags");
        }
    }
    let sent = send_write(
        http_client_for(token).post(format!("{API_BASE}/channels/{channel_id}/messages")).header("Authorization", token).json(&*payload),
    )
    .await
    .context("sending the message with the files")?;
    Ok(Some(sent))
}

/// Sending a recording as a voice message rather than as a sound file.
///
/// Three things make Discord treat it as one, and all three are required: the
/// IS_VOICE_MESSAGE flag on the message, and `duration_secs` and `waveform` on
/// the attachment. Without them the same bytes arrive as an .ogg somebody
/// attached - which is what every other client would then show, because that
/// is what it would be.
///
/// The attachment metadata travels in `payload_json` alongside the file, keyed
/// by the index of the file part. That is the same single multipart POST the
/// ordinary attachment path uses; the separate upload-then-attach flow exists
/// for files too large for one request, which a voice message is not.
///
/// A voice message carries no text: Discord rejects one with content, and
/// there is nowhere in its own client to type any.
pub async fn send_voice_message(
    state: &AppState,
    buffer_id: &str,
    token: &str,
    file_path: &std::path::Path,
    duration_secs: f64,
    waveform: &str,
) -> Result<()> {
    const IS_VOICE_MESSAGE: u64 = 1 << 13;

    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    super::send_guard::ensure_may_speak(state, buffer_id).await?;
    let bytes = tokio::fs::read(file_path)
        .await
        .with_context(|| format!("reading {}", file_path.display()))?;
    // The name Discord's own client uses. Its clients key on the flag rather
    // than on this, but a file that arrives anywhere else should say what it
    // is - and an unnamed part is rejected outright.
    let file_name = "voice-message.ogg";
    let mut payload = json!({
        "content": "",
        "flags": IS_VOICE_MESSAGE,
        "attachments": [{
            "id": "0",
            "filename": file_name,
            "duration_secs": duration_secs,
            "waveform": waveform,
        }],
    });
    super::send_guard::stamp(&mut payload);
    let _turn = super::send_guard::channel_turn(&channel_id).await;
    let account_id = state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default();
    super::send_guard::take_turn(&account_id, true).await;
    // Sent the way Discord's own apps send a recording, with the old way (the bytes inside the message) where that is
    // not there.
    let meter = std::sync::Arc::new(Meter {
        sent: std::sync::atomic::AtomicU64::new(0),
        total: bytes.len() as u64,
        last: std::sync::Mutex::new((std::time::Instant::now(), 0)),
        progress: None,
        gap: Meter::GAP,
    });
    let upload = Upload { path: file_path.to_string_lossy().into_owned(), name: file_name.to_string(), len: bytes.len() as u64, voice: Some((duration_secs, waveform.to_string())) };
    let resp = match upload_in_steps(state, token, &channel_id, std::slice::from_ref(&upload), &mut payload, &meter).await? {
        Some(resp) => resp,
        None => {
            for key in ["type", "sticker_ids", "channel_id"] {
                if let Some(object) = payload.as_object_mut() {
                    object.remove(key);
                }
            }
            payload["attachments"] = json!([{ "id": "0", "filename": file_name, "duration_secs": duration_secs, "waveform": waveform }]);
            let form = reqwest::multipart::Form::new()
                .text("payload_json", payload.to_string())
                .part(
                    "files[0]",
                    reqwest::multipart::Part::bytes(bytes)
                        .file_name(file_name)
                        .mime_str("audio/ogg")
                        .context("audio/ogg is a valid mime type")?,
                );
            send_write(
                http_client_for(token)
                    .post(format!("{API_BASE}/channels/{channel_id}/messages"))
                    .header("Authorization", token)
                    .multipart(form),
            )
            .await
            .context("uploading the voice message")?
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refused(state, buffer_id, status, &text));
    }
    super::send_guard::record_own_send(buffer_id);
    super::send_guard::note_sent(resp).await;
    Ok(())
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    #[test]
    fn a_reply_pings_its_author_unless_told_not_to() {
        let mut ping = json!({ "content": "hi" });
        put_reply(&mut ping, Some("42"), true);
        assert_eq!(ping["message_reference"]["message_id"], "42");
        assert!(ping.get("allowed_mentions").is_none(), "Discord's own default stands");

        let mut quiet = json!({ "content": "hi" });
        put_reply(&mut quiet, Some("42"), false);
        assert_eq!(quiet["allowed_mentions"]["replied_user"], false);
        // Whatever else the message mentions is still allowed.
        assert_eq!(quiet["allowed_mentions"]["parse"], json!(["users", "roles", "everyone"]));
    }

    #[test]
    fn a_message_that_answers_nothing_has_neither() {
        let mut plain = json!({ "content": "hi" });
        put_reply(&mut plain, None, false);
        assert!(plain.get("message_reference").is_none() && plain.get("allowed_mentions").is_none());
    }
}

#[cfg(test)]
mod spoiler_tests {
    use super::upload_name;

    #[test]
    fn a_spoiler_goes_up_under_the_name_discord_hides() {
        assert_eq!(upload_name("cat.png", true), "SPOILER_cat.png");
    }

    #[test]
    fn it_is_not_marked_twice_or_when_it_is_not_one() {
        assert_eq!(upload_name("SPOILER_cat.png", true), "SPOILER_cat.png");
        assert_eq!(upload_name("cat.png", false), "cat.png");
    }
}

#[cfg(test)]
mod upload_tests {
    //! Several files in one request, counted as they go - against a server of
    //! our own, since Discord's address is not ours to point at.
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn several_files_make_one_counted_request() {
        let dir = std::env::temp_dir().join(format!("nobilis-multi-{}", crate::model::next_message_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = vec![b'a'; 700_000];
        let second = vec![b'b'; 500_000];
        std::fs::write(dir.join("one.png"), &first).unwrap();
        std::fs::write(dir.join("two.png"), &second).unwrap();

        // A server that reads one whole request and says what it saw.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut chunk = vec![0u8; 65536];
            let mut header_end = None;
            let mut want = usize::MAX;
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(at + 4);
                        let head = String::from_utf8_lossy(&seen[..at]).to_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length: "))
                            .map(|v| v.trim().parse::<usize>().unwrap());
                        want = at + 4 + length.expect("a known content-length, not chunked");
                    }
                }
                if seen.len() >= want {
                    break;
                }
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await.unwrap();
            seen
        });

        let bus = crate::events::EventBus::new();
        let mut rx = bus.subscribe();
        let total = (first.len() + second.len()) as u64;
        let meter = std::sync::Arc::new(Meter {
            sent: std::sync::atomic::AtomicU64::new(0),
            total,
            last: std::sync::Mutex::new((std::time::Instant::now() - std::time::Duration::from_secs(1), 0)),
            progress: Some(crate::upload::Progress::new(bus, "up-1")),
            gap: std::time::Duration::ZERO,
        });
        let form = reqwest::multipart::Form::new()
            .text("payload_json", "{}")
            .part("files[0]", counted_part(dir.join("one.png").to_str().unwrap(), "one.png", first.len() as u64, meter.clone()).unwrap())
            .part("files[1]", counted_part(dir.join("two.png").to_str().unwrap(), "two.png", second.len() as u64, meter.clone()).unwrap());
        let resp = reqwest::Client::new().post(format!("http://{addr}/")).multipart(form).send().await.unwrap();
        assert!(resp.status().is_success());

        let seen = server.await.unwrap();
        let text = String::from_utf8_lossy(&seen);
        assert!(text.contains("name=\"files[0]\"") && text.contains("filename=\"one.png\""));
        assert!(text.contains("name=\"files[1]\"") && text.contains("filename=\"two.png\""));
        assert!(seen.windows(1000).any(|w| w.iter().all(|&b| b == b'a')), "the first file's bytes arrived");
        assert!(seen.windows(1000).any(|w| w.iter().all(|&b| b == b'b')), "the second file's bytes arrived");

        // Reported as it went: counts that only rise, then the wait for the answer.
        let mut counts = Vec::new();
        let mut last_phase = String::new();
        while let Ok(event) = rx.try_recv() {
            last_phase = event.data["phase"].as_str().unwrap_or_default().to_string();
            if let Some(sent) = event.data["sent"].as_u64() {
                assert_eq!(event.data["total"].as_u64(), Some(total));
                counts.push(sent);
            }
        }
        assert!(counts.len() >= 3, "progress was reported along the way: {counts:?}");
        assert!(counts.windows(2).all(|w| w[0] <= w[1]), "counts only rise: {counts:?}");
        assert!(counts.iter().all(|&c| c < total), "the last of it is the wait, not more sending: {counts:?}");
        assert_eq!(last_phase, "waiting");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod live_probe {
    //! Sending a real voice message to a real conversation, run by hand.
    //!
    //! The encoder can be checked offline and is - ffprobe agrees the file is
    //! Ogg/Opus of the right length. What cannot be checked offline is whether
    //! Discord accepts it *as a voice message* rather than as a sound file
    //! somebody attached, because that answer only exists on their side.
    //!
    //! `#[ignore]`d, and it takes the token and the channel from the
    //! environment rather than from anywhere in this repository:
    //!   MOHO_DISCORD_TOKEN=… MOHO_DISCORD_CHANNEL=… \
    //!     cargo test --release -- --ignored --nocapture voice_message_probe

    use crate::net::body::Bounded as _;
    #[tokio::test]
    #[ignore]
    async fn voice_message_probe() {
        crate::tls::install_ring_default();
        let token = std::env::var("MOHO_DISCORD_TOKEN").expect("MOHO_DISCORD_TOKEN");
        let channel = std::env::var("MOHO_DISCORD_CHANNEL").expect("MOHO_DISCORD_CHANNEL");

        // Two seconds of a tone that rises and falls, so the waveform that
        // arrives is one a person can recognise as this recording rather than
        // as a flat bar.
        let samples: Vec<f32> = (0..crate::oggopus::RATE * 2)
            .map(|i| {
                let t = i as f32 / crate::oggopus::RATE as f32;
                (t * 440.0 * std::f32::consts::TAU).sin() * (t * std::f32::consts::PI / 2.0).sin() * 0.4
            })
            .collect();
        let duration = crate::oggopus::duration_secs(&samples);
        let waveform = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(crate::oggopus::waveform(&samples, 256))
        };
        let bytes = crate::oggopus::encode(&samples).expect("encoding");
        println!("{} bytes of ogg, {duration:.2}s", bytes.len());

        const IS_VOICE_MESSAGE: u64 = 1 << 13;
        let payload = serde_json::json!({
            "content": "",
            "flags": IS_VOICE_MESSAGE,
            "attachments": [{ "id": "0", "filename": "voice-message.ogg", "duration_secs": duration, "waveform": waveform }],
        });
        let form = reqwest::multipart::Form::new()
            .text("payload_json", payload.to_string())
            .part(
                "files[0]",
                reqwest::multipart::Part::bytes(bytes)
                    .file_name("voice-message.ogg")
                    .mime_str("audio/ogg")
                    .unwrap(),
            );
        let resp = super::http_client_for(&token)
            .post(format!("{}/channels/{channel}/messages", super::API_BASE))
            .header("Authorization", &token)
            .multipart(form)
            .send()
            .await
            .expect("posting");
        let status = resp.status();
        let body: serde_json::Value = resp.read_json().await.expect("a JSON answer");
        println!("HTTP {status}");
        assert!(status.is_success(), "Discord refused it: {body}");

        // The answer is the message Discord stored, so this is its own
        // verification: the flag it kept, and what it did with the metadata.
        println!("flags={} attachments={}", body["flags"], serde_json::to_string_pretty(&body["attachments"]).unwrap());
        assert_eq!(
            body["flags"].as_u64().unwrap_or(0) & IS_VOICE_MESSAGE,
            IS_VOICE_MESSAGE,
            "stored without the voice-message flag, so it is a sound file: {body}"
        );
        let att = &body["attachments"][0];
        assert!(att["duration_secs"].as_f64().is_some(), "no duration came back: {att}");
        assert!(att["waveform"].as_str().is_some(), "no waveform came back: {att}");
    }
}

#[cfg(test)]
mod receive_probe {
    //! The other half of the round trip: reading back what Discord stored and
    //! running it through the parser the window draws from.
    //!
    //! Read-only, and separate from the send probe so it can be pointed at any
    //! conversation that already has a voice message in it:
    //!   MOHO_DISCORD_TOKEN=… MOHO_DISCORD_CHANNEL=… \
    //!     cargo test --release -- --ignored --nocapture voice_message_read_probe

    use crate::net::body::Bounded as _;
    #[tokio::test]
    #[ignore]
    async fn voice_message_read_probe() {
        crate::tls::install_ring_default();
        let token = std::env::var("MOHO_DISCORD_TOKEN").expect("MOHO_DISCORD_TOKEN");
        let channel = std::env::var("MOHO_DISCORD_CHANNEL").expect("MOHO_DISCORD_CHANNEL");

        let messages: serde_json::Value = super::http_client_for(&token)
            .get(format!("{}/channels/{channel}/messages?limit=10", super::API_BASE))
            .header("Authorization", &token)
            .send()
            .await
            .expect("fetching")
            .read_json()
            .await
            .expect("a JSON answer");

        let spoken = messages
            .as_array()
            .expect("a list of messages")
            .iter()
            .find(|m| m["flags"].as_u64().unwrap_or(0) & (1 << 13) != 0)
            .expect("no voice message in the last ten - send one first");

        let attachments = crate::backend::discord::messages::extract_attachments(spoken);
        let att = attachments.first().expect("a voice message has an attachment");
        println!(
            "kind={} voice={} duration={:?} waveform={} bytes",
            att.kind,
            att.voice,
            att.duration_secs,
            att.waveform.as_deref().map(str::len).unwrap_or(0)
        );
        assert!(att.voice, "the parser did not read the flag off a real message");
        assert!(att.duration_secs.unwrap_or(0.0) > 0.0, "no length came through");
        assert!(att.waveform.is_some(), "no waveform came through");
        assert_eq!(att.kind, "audio");
    }
}

/// PATCH .../messages/{id} - editing your own message. Discord scopes
/// this to the message author (enforced server-side; there's no separate
/// permission check needed here).
pub async fn edit_message(state: &AppState, buffer_id: &str, token: &str, msg_id: &str, body: &str) -> Result<()> {
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    let resp = send_write(
        http_client_for(token)
        .patch(format!("{API_BASE}/channels/{channel_id}/messages/{msg_id}"))
        .header("Authorization", token)
        .json(&json!({ "content": body }))
        )
    .await
        .context("editing Discord message")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refusal_text(status, &text));
    }
    Ok(())
}

/// DELETE .../messages/{id} - deleting your own message. Same
/// author-only enforcement as edit; also works for a moderator with
/// MANAGE_MESSAGES, which Discord itself decides, not this code.
/// Says that this account is composing something.
///
/// One POST covers about ten seconds, so a caller repeats it while somebody
/// keeps typing rather than sending one per keystroke. Failure is not worth
/// reporting: a missing typing indicator is not something to interrupt
/// somebody mid-sentence about.
pub async fn send_typing(state: &AppState, buffer_id: &str, token: &str) -> Result<()> {
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    // The window repeats its notice every few seconds for every service, and
    // a Discord indicator stands for ten, so most of those would only be
    // noise on the wire: one a channel per `TYPING_EVERY` is plenty.
    if !typing_due(&channel_id) {
        return Ok(());
    }
    send_write(
        http_client_for(token)
        .post(format!("{API_BASE}/channels/{channel_id}/typing"))
        .header("Authorization", token)
        .header("Content-Length", "0")
        )
    .await
        .context("sending a Discord typing notice")?;
    Ok(())
}

/// Shortest gap between two typing notices to the same channel. Short of the
/// ten seconds an indicator lasts, so it never lapses mid-sentence.
const TYPING_EVERY: std::time::Duration = std::time::Duration::from_secs(8);

/// Whether a typing notice to this channel is due, noting it if so.
fn typing_due(channel_id: &str) -> bool {
    static LAST: std::sync::Mutex<Option<HashMap<String, std::time::Instant>>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    let last = last.get_or_insert_with(HashMap::new);
    let now = std::time::Instant::now();
    if last.get(channel_id).is_some_and(|at| now.duration_since(*at) < TYPING_EVERY) {
        return false;
    }
    last.retain(|_, at| now.duration_since(*at) < TYPING_EVERY);
    last.insert(channel_id.to_string(), now);
    true
}

/// Tells Discord this conversation has been read up to its newest message.
///
/// Unread was purely local before this, so reading a channel here did not
/// clear it on a phone and reading it there did not clear it here - the gap
/// most visible to anyone who uses Discord on more than one device.
///
/// The newest message this client actually holds is what gets acked, not the
/// newest that exists: acking past something never seen would mark it read
/// on every device on the strength of a message this one never showed.
///
/// Quietly does nothing for a buffer with no messages, which is an ordinary
/// state for a channel opened and never scrolled.
pub async fn ack_read(state: &AppState, buffer_id: &str, token: &str) -> Result<()> {
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    let Some((msg_id, own)) = state.store.newest_msg(buffer_id)? else { return Ok(()) };
    // Nothing to tell Discord about a conversation whose last word is the account's own: sending a message reads
    // everything before it, on every device, and Discord's own clients do not ack what they sent.
    if own {
        return Ok(());
    }
    // Reading a channel again with nothing new in it says nothing new.
    if !ack_due(&channel_id, &msg_id) {
        return Ok(());
    }
    let resp = send_write(
        http_client_for(token)
        .post(format!("{API_BASE}/channels/{channel_id}/messages/{msg_id}/ack"))
        .header("Authorization", token)
        .json(&json!({ "token": serde_json::Value::Null, "last_viewed": last_viewed_day() }))
        )
    .await
        .inspect_err(|_| forget_ack(&channel_id))
        .context("acking Discord read state")?;
    if !resp.status().is_success() {
        forget_ack(&channel_id);
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refusal_text(status, &text));
    }
    Ok(())
}

/// The day, counted from Discord's epoch (2015-01-01) and rounded up, that a read mark says the channel was last
/// looked at: Discord's own clients send it with every ack.
pub(super) fn last_viewed_day() -> i64 {
    last_viewed_day_at(chrono::Utc::now().timestamp())
}

pub(super) fn last_viewed_day_at(unix_secs: i64) -> i64 {
    const DISCORD_EPOCH_SECS: i64 = 1_420_070_400;
    (unix_secs - DISCORD_EPOCH_SECS + 86_399) / 86_400
}

/// The newest message each channel was last acked up to, this run.
static ACKED: std::sync::Mutex<Option<HashMap<String, String>>> = std::sync::Mutex::new(None);

/// Whether acking `msg_id` in this channel would say anything new, noting it
/// if so.
fn ack_due(channel_id: &str, msg_id: &str) -> bool {
    let mut acked = ACKED.lock().unwrap();
    let acked = acked.get_or_insert_with(HashMap::new);
    if acked.get(channel_id).is_some_and(|id| id == msg_id) {
        return false;
    }
    acked.insert(channel_id.to_string(), msg_id.to_string());
    true
}

/// Another client of the account read this far: no need to say it again from here.
pub(super) fn acked_elsewhere(channel_id: &str, msg_id: &str) {
    let mut acked = ACKED.lock().unwrap();
    // Never backwards: an ack from a device that is behind does not make this one's later ack redundant.
    let newer = match acked.get_or_insert_with(HashMap::new).get(channel_id) {
        Some(known) => match (known.parse::<u64>(), msg_id.parse::<u64>()) {
            (Ok(k), Ok(m)) => m > k,
            _ => true,
        },
        None => true,
    };
    if newer {
        acked.get_or_insert_with(HashMap::new).insert(channel_id.to_string(), msg_id.to_string());
    }
}

/// A refused ack must be tried again, not remembered as done.
fn forget_ack(channel_id: &str) {
    if let Some(acked) = ACKED.lock().unwrap().as_mut() {
        acked.remove(channel_id);
    }
}

pub async fn delete_message(state: &AppState, buffer_id: &str, token: &str, msg_id: &str) -> Result<()> {
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    let resp = send_write(
        http_client_for(token)
        .delete(format!("{API_BASE}/channels/{channel_id}/messages/{msg_id}"))
        .header("Authorization", token)
        )
    .await
        .context("deleting Discord message")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", refusal_text(status, &text));
    }
    Ok(())
}

/// Discord's reaction endpoint wants a custom emoji as `name:id` (no
/// angle brackets, no leading `a:` animated marker), but every reaction
/// this app already tracks (extract_reactions above, the live
/// MESSAGE_REACTION_ADD/REMOVE handling) stores it wrapped as `<:name:id>` -
/// that's the one place besides here needing the raw form, so it's
/// unwrapped here rather than changing the stored shape everywhere else.
/// A plain Unicode emoji (no wrapper) passes through unchanged.
pub(super) fn reaction_path_segment(emoji: &str) -> &str {
    emoji.strip_prefix("<:").or_else(|| emoji.strip_prefix("<a:")).and_then(|s| s.strip_suffix('>')).unwrap_or(emoji)
}

/// PUT/DELETE .../messages/{id}/reactions/{emoji}/@me - adding or
/// removing *our own* reaction (Discord's reaction endpoints are
/// per-reactor; there's no "set the count directly" concept). Built via
/// `Url::path_segments_mut` rather than hand-rolled string formatting so
/// the emoji segment - raw Unicode bytes for a standard emoji, a `:`
/// inside a custom one - gets properly percent-encoded rather than
/// landing in the URL unescaped.
pub async fn toggle_reaction(state: &AppState, buffer_id: &str, token: &str, msg_id: &str, emoji: &str, add: bool) -> Result<()> {
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .ok_or_else(|| anyhow!("no known Discord channel for this buffer"))?;
    let mut url = url::Url::parse(&format!("{API_BASE}/channels/{channel_id}/messages/{msg_id}/reactions")).context("building reaction URL")?;
    url.path_segments_mut().map_err(|_| anyhow!("reaction URL cannot be a base"))?.push(reaction_path_segment(emoji)).push("@me");

    let client = http_client_for(token);
    let req = if add { client.put(url) } else { client.delete(url) };
    let resp = req.header("Authorization", token).send().await.context("toggling Discord reaction")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        // Reactions are rate-limited tightly, and clicking again is exactly
        // what somebody does when one appears not to have worked - so this
        // is a refusal people meet, and "You are being rate limited" is a
        // great deal more use than the object carrying it.
        bail!("{}", discord_error_text(status, &text, "reacting"));
    }
    Ok(())
}

/// What a refused write says, with AutoMod's refusal put in words: the
/// message was not sent because a rule in this server stopped it, which is a
/// different thing to do something about than a network error.
fn refusal_text(status: reqwest::StatusCode, text: &str) -> String {
    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    match parsed["code"].as_u64() {
        // 200000 a message, 200001 a forum post's title.
        Some(200_000) | Some(200_001) => {
            let what = if parsed["code"].as_u64() == Some(200_001) { "title" } else { "message" };
            let said = parsed["message"].as_str().filter(|m| !m.is_empty() && !m.contains("blocked by AutoMod"));
            match said {
                Some(reason) => format!("AutoMod in this server blocked the {what}: {reason}"),
                None => format!("AutoMod in this server blocked the {what}"),
            }
        }
        _ => format!("Discord API error {status}: {text}"),
    }
}

/// A duration as a person says it: "10 minutes", "1 hour", "45 seconds".
pub(super) fn describe_seconds(secs: u64) -> String {
    let (n, unit) = if secs.is_multiple_of(86_400) {
        (secs / 86_400, "day")
    } else if secs.is_multiple_of(3600) {
        (secs / 3600, "hour")
    } else if secs.is_multiple_of(60) {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    #[test]
    fn an_automod_block_is_said_as_one() {
        let body = r#"{"message": "Message was blocked by AutoMod", "code": 200000}"#;
        assert_eq!(refusal_text(reqwest::StatusCode::BAD_REQUEST, body), "AutoMod in this server blocked the message");
        let other = r#"{"message": "Missing Permissions", "code": 50013}"#;
        assert!(refusal_text(reqwest::StatusCode::FORBIDDEN, other).starts_with("Discord API error 403"));
        assert_eq!(describe_seconds(600), "10 minutes");
        assert_eq!(describe_seconds(3600), "1 hour");
        assert_eq!(describe_seconds(45), "45 seconds");
    }
}

#[cfg(test)]
mod ack_tests {
    use super::*;

    #[test]
    fn an_ack_made_elsewhere_is_not_made_again_and_never_moves_backwards() {
        // Own ids for this test: the table is shared by the process.
        let channel = "ack-test-channel";
        acked_elsewhere(channel, "200");
        assert!(!ack_due(channel, "200"), "read this far on another device");
        assert!(ack_due(channel, "300"), "something newer is still to be told");
        acked_elsewhere(channel, "250");
        assert!(!ack_due(channel, "300"), "an older ack from elsewhere does not undo what was told");
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn a_reply_says_where_the_message_it_answers_is() {
        let mut payload = json!({ "content": "hi" });
        put_reply(&mut payload, Some("42"), true);
        put_reply_place(&mut payload, "7", Some("9"));
        assert_eq!(payload["message_reference"], json!({ "message_id": "42", "channel_id": "7", "guild_id": "9" }));
        let mut dm = json!({ "content": "hi" });
        put_reply(&mut dm, Some("42"), true);
        put_reply_place(&mut dm, "7", None);
        assert_eq!(dm["message_reference"], json!({ "message_id": "42", "channel_id": "7" }));
        // Not a reply: nothing is added.
        let mut plain = json!({ "content": "hi" });
        put_reply_place(&mut plain, "7", Some("9"));
        assert!(plain.get("message_reference").is_none());
    }

    #[test]
    fn a_read_mark_counts_days_from_discords_epoch_rounded_up() {
        assert_eq!(last_viewed_day_at(1_420_070_400), 0);
        assert_eq!(last_viewed_day_at(1_420_070_401), 1);
        // 2026-10-22 00:00 UTC is 4,191 days after 2015-01-01.
        assert_eq!(last_viewed_day_at(1_420_070_400 + 4_191 * 86_400), 4_191);
    }

    #[test]
    fn where_to_put_the_files_is_read_from_the_answer() {
        let body = json!({ "attachments": [
            { "id": 1, "upload_url": "https://storage.example/b?sig=2", "upload_filename": "u/b.png" },
            { "id": "0", "upload_url": "https://storage.example/a?sig=1", "upload_filename": "u/a.png" }
        ] });
        let slots = parse_slots(&body, 2).unwrap();
        assert_eq!(slots[0], ("https://storage.example/a?sig=1".to_string(), "u/a.png".to_string()));
        assert_eq!(slots[1].1, "u/b.png");
        // Anything that is not a slot for every file is not an answer to use.
        assert!(parse_slots(&body, 3).is_none(), "one missing");
        assert!(parse_slots(&json!({ "attachments": [{ "id": 0, "upload_url": "http://insecure/x", "upload_filename": "n" }] }), 1).is_none(), "plain http");
        assert!(parse_slots(&json!({ "message": "no" }), 1).is_none());
        assert!(parse_slots(&json!({ "attachments": [{ "id": 5, "upload_url": "https://x/y", "upload_filename": "n" }] }), 1).is_none(), "an id out of range");
    }

    #[test]
    fn the_message_names_each_file_and_a_voice_message_says_how_long_it_is() {
        let uploads = vec![
            Upload { path: "/a".into(), name: "a.png".into(), len: 3, voice: None },
            Upload { path: "/v".into(), name: "voice-message.ogg".into(), len: 9, voice: Some((2.5, "AAAA".into())) },
        ];
        let slots = vec![("https://s/1".to_string(), "u/a.png".to_string()), ("https://s/2".to_string(), "u/v.ogg".to_string())];
        let named = attachments_named(&uploads, &slots);
        assert_eq!(named[0], json!({ "id": "0", "filename": "a.png", "uploaded_filename": "u/a.png" }));
        assert_eq!(named[1]["id"], "1");
        assert_eq!(named[1]["uploaded_filename"], "u/v.ogg");
        assert_eq!(named[1]["duration_secs"], json!(2.5));
        assert_eq!(named[1]["waveform"], "AAAA");
    }
}

