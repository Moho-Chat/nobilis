//! Reading backwards: the parts of a conversation that happened earlier.
//!
//! Three shapes of the same thing - filling a buffer that was just opened,
//! catching up one that was open before the connection dropped, and jumping
//! to a message somebody went looking for.

use crate::net::body::Bounded as _;
use super::*;

/// Holds a conversation's place in the queue of history fetches, and gives it
/// up however the fetch ends - an error, a panic, or being dropped half way.
/// It used to be given up by a line after the fetch, which a fetch that never
/// got there left set for good: every later catch-up of that conversation
/// answered at once, having done nothing.
struct HistoryFetch<'a> {
    state: &'a AppState,
    buffer_id: &'a str,
}

impl<'a> HistoryFetch<'a> {
    fn begin(state: &'a AppState, buffer_id: &'a str) -> Option<Self> {
        state.runtime.try_start_discord_history_fetch(buffer_id).then_some(Self { state, buffer_id })
    }
}

impl Drop for HistoryFetch<'_> {
    fn drop(&mut self) {
        self.state.runtime.finish_discord_history_fetch(self.buffer_id);
    }
}

/// How many messages a conversation is first opened with. Few: the rest is a scroll away (`extend_history`), and a
/// client that asks for fifty of every conversation it is shown is asking for what nobody reads.
const FIRST_PAGE: &str = "30";

/// The time a message was sent, from its id: a snowflake's top bits are milliseconds since Discord's epoch. How a
/// conversation's last activity is known without fetching anything of it.
pub(super) fn snowflake_secs(id: &str) -> Option<i64> {
    const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
    let id: u64 = id.parse().ok()?;
    Some(((id >> 22) + DISCORD_EPOCH_MS) as i64 / 1000)
}

/// Backfills the most recent messages for a channel/DM with no scrollback
/// yet - when it is first opened, and not before. Unlike IRC (which has no server-side history at all - nobilis only
/// ever knows what it's personally seen live), Discord actually retains
/// and exposes history, so starting every buffer blank here would look
/// broken compared to Discord's own client. Seed-once, not sync: a buffer
/// that already has *any* stored messages (from an earlier backfill or
/// from live traffic already recorded) is left alone - there's no
/// per-message dedup against Discord's own message ids in this store, so
/// re-fetching on every reconnect would just duplicate rows.
///
/// Deliberately bypasses Runtime::record_message - that path also emits
/// the live "message" broadcast event and (for DMs/highlights) a
/// "notification" event, neither of which should fire for messages from
/// potentially weeks ago just because this is the first time nobilis has
/// seen the channel.
pub async fn backfill_channel_history(state: &AppState, token: &str, user_id: &str, own_display_name: Option<&str>, buffer_id: &str, channel_id: &str) {
    match state.store.has_messages(buffer_id) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            tracing::warn!("discord: checking existing history for {buffer_id}: {e}");
            return;
        }
    }

    let resp = match http_client_for(token)
        .get(format!("{API_BASE}/channels/{channel_id}/messages"))
        .query(&[("limit", FIRST_PAGE)])
        .header("Authorization", token)
        .send_paced()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("discord: fetching history for {buffer_id}: {e}");
            return;
        }
    };
    if !resp.status().is_success() {
        // Missing READ_MESSAGE_HISTORY, rate-limited, etc. - not worth
        // treating as an error, just leaves that buffer without backfill.
        return;
    }
    let messages: Vec<Value> = match resp.read_json().await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("discord: parsing history for {buffer_id}: {e}");
            return;
        }
    };
    store_history_messages(state, buffer_id, &messages, user_id, own_display_name);
    state.runtime.refresh_buffer_activity(state, buffer_id);
}

/// Extends a buffer's history further back using Discord's own message
/// pagination (`before=<oldest known message id>`) - the initial backfill
/// (see backfill_channel_history) only ever seeds the most recent 50, so
/// this is what lets scrolling all the way up in a long-lived channel/DM
/// keep going instead of hitting a wall. A no-op if nothing is stored yet
/// (the initial backfill owns that case - there's no "oldest" to page
/// before) or if a request for this same buffer is already in flight
/// (getBacklog can be called concurrently by more than one connected
/// client - see the multi-screen-instance lesson from the QR login bug).
/// Re-reads a channel's recent history and stores only what is missing.
///
/// Unlike extend_history this deliberately re-reads a range already stored,
/// so it exists to repair scrollback rather than to deepen it: a message that
/// Discord sent but that was never written locally (dropped by a storage bug,
/// or missed while the daemon was down) has no other way back. Everything
/// already present is left untouched, so it is safe to run repeatedly.
///
/// Returns how many messages were recovered.
pub async fn refill_history(state: &AppState, buffer_id: &str, limit: u32) -> Result<usize> {
    let buffer = state.runtime.get_buffer(buffer_id).context("no such buffer")?;
    let config = state.accounts.get_discord(&buffer.account_id).context("account not connected")?;
    let channel_id = state.runtime.get_discord_channel(buffer_id).context("no known Discord channel for this buffer")?;

    let resp = http_client_for(&config.token)
        .get(format!("{API_BASE}/channels/{channel_id}/messages"))
        .query(&[("limit", limit.clamp(1, 100).to_string().as_str())])
        .header("Authorization", &config.token)
        .send_paced()
        .await
        .context("re-reading history")?;
    if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        // Honour Discord's own pacing rather than guessing at a backoff.
        let wait = resp
            .read_json::<Value>()
            .await
            .ok()
            .and_then(|v| v["retry_after"].as_f64())
            .unwrap_or(5.0);
        bail!("rate limited, retry after {wait:.1}s");
    }
    if !resp.status().is_success() {
        // No READ_MESSAGE_HISTORY on this channel is a normal outcome for a
        // sweep across every buffer, not a failure worth stopping for.
        bail!("Discord refused the request ({})", resp.status());
    }
    let messages: Vec<Value> = resp.read_json().await.context("parsing re-read history")?;

    let ids: Vec<&str> = messages.iter().filter_map(|m| m["id"].as_str()).collect();
    let known = state.store.existing_msg_ids(buffer_id, &ids)?;
    let missing: Vec<Value> = messages
        .into_iter()
        .filter(|m| m["id"].as_str().is_some_and(|id| !known.contains(id)))
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }

    // Same storage path as any other history read, so recovered messages get
    // the current guard and preview caching rather than a parallel copy.
    store_history_messages(state, buffer_id, &missing, &config.user_id, config.display_name.as_deref());
    state.runtime.refresh_buffer_activity(state, buffer_id);
    Ok(missing.len())
}

/// What has been asked of Discord about each conversation's history this connection, so it is not asked again for what
/// it has already said. A conversation is caught up once in a while, not at every opening of it (its messages arrive
/// live); older history is asked for until its start is reached and never after; a failed ask waits before the next.
#[derive(Default)]
pub struct Asked {
    caught_up: HashMap<String, std::time::Instant>,
    exhausted: std::collections::HashSet<String>,
    failed: HashMap<String, std::time::Instant>,
}

/// How long after a catch-up another is not made for the same conversation.
const CATCH_UP_EVERY: Duration = Duration::from_secs(10 * 60);
/// How long after a failed request for older history the next one waits.
const FAILED_WAIT: Duration = Duration::from_secs(60);

impl Asked {
    pub fn catch_up_due(&mut self, buffer: &str, now: std::time::Instant) -> bool {
        if self.caught_up.get(buffer).is_some_and(|at| now.duration_since(*at) < CATCH_UP_EVERY) {
            return false;
        }
        self.caught_up.insert(buffer.to_string(), now);
        true
    }

    /// The catch-up did not come to anything: the next opening asks again.
    pub fn catch_up_failed(&mut self, buffer: &str) {
        self.caught_up.remove(buffer);
    }

    pub fn older_due(&mut self, buffer: &str, now: std::time::Instant) -> bool {
        !self.exhausted.contains(buffer) && !self.failed.get(buffer).is_some_and(|at| now.duration_since(*at) < FAILED_WAIT)
    }

    /// Asked for `limit` and got `got`: fewer than asked for is the start of the conversation.
    pub fn older_answered(&mut self, buffer: &str, got: usize, limit: usize) {
        self.failed.remove(buffer);
        if got < limit {
            self.exhausted.insert(buffer.to_string());
        }
    }

    pub fn older_failed(&mut self, buffer: &str, now: std::time::Instant) {
        self.failed.insert(buffer.to_string(), now);
    }

    /// A new login has missed what the last one did not: everything of the account's is asked about afresh.
    pub fn forget_account(&mut self, account: &str) {
        let prefix = format!("{account}|");
        self.caught_up.retain(|b, _| !b.starts_with(&prefix));
        self.failed.retain(|b, _| !b.starts_with(&prefix));
    }
}

static ASKED: std::sync::Mutex<Option<Asked>> = std::sync::Mutex::new(None);

fn asked<R>(f: impl FnOnce(&mut Asked) -> R) -> R {
    f(ASKED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Asked::default))
}

pub(super) fn forget_asked(account: &str) {
    asked(|a| a.forget_account(account));
}

/// Notes what a channel object says its newest message is: `None` for a
/// conversation with no messages, nothing at all when it does not say.
pub(super) fn note_newest(into: &mut HashMap<String, Option<String>>, channel: &Value) {
    let (Some(id), Some(last)) = (channel["id"].as_str(), channel.get("last_message_id")) else { return };
    into.insert(id.to_string(), last.as_str().map(String::from));
}

/// Whether Discord's newest message is newer than the newest stored. Ids are
/// snowflakes, which grow with time; one that will not parse is taken as
/// newer, since asking is the safe answer.
fn has_newer(theirs: Option<&str>, ours: Option<&str>) -> bool {
    let Some(theirs) = theirs else { return false };
    let Some(ours) = ours else { return true };
    match (theirs.parse::<u64>(), ours.parse::<u64>()) {
        (Ok(t), Ok(o)) => t > o,
        _ => true,
    }
}

/// Asks the open conversations that moved on what they missed, one at a time.
///
/// Spaced out deliberately: this runs right after connecting, alongside
/// everything else a fresh connection does, and a burst of requests is the
/// quickest way to be rate-limited by a service that has just let us in.
pub(super) fn spawn_dm_catch_up(
    state: AppState,
    config: DiscordAccountConfig,
    channels: HashMap<String, (String, String)>,
    newest_in: HashMap<String, Option<String>>,
) {
    tokio::spawn(async move {
        let account_id = config.account_id();
        let dms: Vec<(String, String)> = channels
            .iter()
            .filter(|(_, (_, kind))| kind == "dm")
            .filter_map(|(channel_id, (name, _))| {
                let buffer = state.runtime.list_buffers().into_iter().find(|b| b.account_id == account_id && &b.name == name)?;
                // Discord's word for the newest message, when it gave one:
                // nothing newer than what is stored means nothing missed.
                if let Some(theirs) = newest_in.get(channel_id) {
                    let ours = state.store.newest_msg_id(&buffer.id).ok().flatten();
                    if !has_newer(theirs.as_deref(), ours.as_deref()) {
                        return None;
                    }
                }
                Some((buffer.id, channel_id.clone()))
            })
            .collect();

        for (buffer_id, channel_id) in dms {
            catch_up_channel(&state, &config.token, &config.user_id, config.display_name.as_deref(), &buffer_id, &channel_id).await;
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
    });
}

/// Fetches what was said in a channel while nobody was listening.
///
/// The daemon only runs while the client does, so every exit is a gap: the
/// gateway replays nothing on reconnect, and the existing backfill deliberately
/// skips any channel that already has scrollback. Without this, messages that
/// arrived overnight simply never appeared - the channel looked exactly as it
/// did when the app was closed.
///
/// Asks for what came *after* the newest message already stored, which is
/// bounded by how long the gap was rather than by how much history exists.
pub async fn catch_up_channel(
    state: &AppState,
    token: &str,
    user_id: &str,
    own_display_name: Option<&str>,
    buffer_id: &str,
    channel_id: &str,
) {
    if !asked(|a| a.catch_up_due(buffer_id, std::time::Instant::now())) {
        return;
    }
    let Some(_fetch) = HistoryFetch::begin(state, buffer_id) else {
        tracing::info!("discord: catching up {buffer_id} skipped - a fetch for it is already under way");
        asked(|a| a.catch_up_failed(buffer_id));
        return;
    };
    let result: Result<()> = async {
        // Nothing stored means this is a first sight, which the initial
        // backfill already covers.
        let Some(after_id) = state.store.newest_msg_id(buffer_id)? else { return Ok(()) };
        let resp = http_client_for(token)
            .get(format!("{API_BASE}/channels/{channel_id}/messages"))
            .query(&[("limit", "50"), ("after", after_id.as_str())])
            .header("Authorization", token)
            .send_paced()
            .await
            .context("fetching missed messages")?;
        if resp.status().is_success() {
            let messages: Vec<Value> = resp.read_json().await.context("parsing missed messages")?;
            if !messages.is_empty() {
                tracing::info!("discord: {} message(s) missed in {buffer_id}", messages.len());
            }
            store_history_messages(state, buffer_id, &messages, user_id, own_display_name);
            announce_caught_up(state, buffer_id, &messages);
        } else {
            tracing::info!("discord: catching up {buffer_id}: Discord answered {}", resp.status());
            asked(|a| a.catch_up_failed(buffer_id));
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!("discord: catching up {buffer_id}: {e}");
        asked(|a| a.catch_up_failed(buffer_id));
    }
}

/// Tells the window of the messages that were caught up. They are kept in the scrollback like any other, but a window that
/// opened the conversation a moment before (one restarted with moho does, a second ahead of the account's connection) read
/// the scrollback before they were in it, and nothing said they had come: the message was in the store and not on the screen
/// until the conversation was opened again. Said as a message arriving, which is what it is; one the window already holds is
/// not drawn twice.
fn announce_caught_up(state: &AppState, buffer_id: &str, messages: &[Value]) {
    for msg in messages.iter().rev() {
        let Some(id) = msg["id"].as_str() else { continue };
        if let Ok(Some(kept)) = state.store.get_message(buffer_id, id) {
            if let Ok(wire) = serde_json::to_value(&kept) {
                state.events.emit("message", wire);
            }
        }
    }
}

pub async fn extend_history(state: &AppState, token: &str, user_id: &str, own_display_name: Option<&str>, buffer_id: &str, channel_id: &str) {
    // The start of a conversation is asked for once: after it is reached, nothing is older.
    if !asked(|a| a.older_due(buffer_id, std::time::Instant::now())) {
        return;
    }
    let Some(_fetch) = HistoryFetch::begin(state, buffer_id) else { return };
    let result: Result<()> = async {
        let Some(before_id) = state.store.oldest_msg_id(buffer_id)? else { return Ok(()) };
        let resp = http_client_for(token)
            .get(format!("{API_BASE}/channels/{channel_id}/messages"))
            .query(&[("limit", "50"), ("before", before_id.as_str())])
            .header("Authorization", token)
            .send_paced()
            .await
            .context("fetching more history")?;
        if resp.status().is_success() {
            let messages: Vec<Value> = resp.read_json().await.context("parsing more history")?;
            asked(|a| a.older_answered(buffer_id, messages.len(), 50));
            store_history_messages(state, buffer_id, &messages, user_id, own_display_name);
        } else {
            asked(|a| a.older_failed(buffer_id, std::time::Instant::now()));
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!("discord: extending history for {buffer_id}: {e}");
        asked(|a| a.older_failed(buffer_id, std::time::Instant::now()));
    }
}

/// Reads forward from a message, for a reader who arrived in the middle of a
/// conversation and is now working their way back towards the present.
///
/// The counterpart of `extend_history`, which only ever reads the other way.
/// Both exist because a jump leaves a hole: what was fetched around the
/// message ends somewhere, the recent conversation begins somewhere later,
/// and scrolling down from the first to the second used to cross that hole
/// without saying so and without filling it.
///
/// Returns how many messages were stored, so a caller can tell the difference
/// between "here is more" and "there is no more".
pub async fn load_newer(state: &AppState, account_id: &str, buffer_id: &str, message_id: &str) -> Result<usize> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let channel_id = state.runtime.get_discord_channel(buffer_id).context("no known Discord channel for this conversation")?;
    let resp = http_client_for(&cfg.token)
        .get(format!("{API_BASE}/channels/{channel_id}/messages"))
        .query(&[("limit", "50"), ("after", message_id)])
        .header("Authorization", &cfg.token)
        .send_paced()
        .await
        .context("reading the rest of the channel")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, "reading the rest of the channel"));
    }
    let messages: Vec<Value> = resp.read_json().await.context("reading the rest of the channel")?;
    store_history_messages(state, buffer_id, &messages, &cfg.user_id, cfg.display_name.as_deref());
    Ok(messages.len())
}

pub async fn load_context(state: &AppState, account_id: &str, buffer_id: &str, message_id: &str) -> Result<i64> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let channel_id = state.runtime.get_discord_channel(buffer_id).context("no known Discord channel for this conversation")?;
    let resp = http_client_for(&cfg.token)
        .get(format!("{API_BASE}/channels/{channel_id}/messages"))
        .query(&[("limit", "50"), ("around", message_id)])
        .header("Authorization", &cfg.token)
        .send_paced()
        .await
        .context("reading that part of the channel")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, "reading that part of the channel"));
    }
    let messages: Vec<Value> = resp.read_json().await.context("reading that part of the channel")?;
    store_history_messages(state, buffer_id, &messages, &cfg.user_id, cfg.display_name.as_deref());

    messages
        .iter()
        .find(|m| m["id"].as_str() == Some(message_id))
        .and_then(|m| m["timestamp"].as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp())
        .context("Discord did not return that message")
}

#[cfg(test)]
mod catch_up_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_was_caught_up_is_said_to_the_window_oldest_first_and_only_if_it_was_kept() {
        let state = crate::backend::kick::testkit::simulated_daemon("discord-caught-up");
        let buffer = "discord:1|Alex";
        let mut heard = state.events.subscribe();
        // Discord answers newest first. The second has nothing in it, which is not kept.
        let answer = vec![
            json!({ "id": "30", "author": { "id": "2", "username": "alex" }, "content": "newer", "timestamp": "2026-10-30T19:12:51Z" }),
            json!({ "id": "20", "author": { "id": "2", "username": "alex" }, "content": "", "timestamp": "2026-10-30T19:12:50Z" }),
            json!({ "id": "10", "author": { "id": "2", "username": "alex" }, "content": "older", "timestamp": "2026-10-30T19:12:49Z" }),
        ];
        store_history_messages(&state, buffer, &answer, "1", None);
        announce_caught_up(&state, buffer, &answer);
        let mut said = Vec::new();
        while let Ok(event) = heard.try_recv() {
            if event.name == "message" {
                said.push(event.data["body"].as_str().unwrap_or_default().to_string());
            }
        }
        assert_eq!(said, vec!["older", "newer"]);
    }

    /// Discord's own documentation's example: 175928847299117063 was made at 2016-04-30 11:18:25.796 UTC.
    #[test]
    fn the_time_of_a_message_is_read_from_its_id() {
        assert_eq!(snowflake_secs("175928847299117063"), Some(1_462_015_105));
        assert_eq!(snowflake_secs("not a number"), None);
        // What `search::snowflake_at` makes of a time reads back as that time.
        assert_eq!(snowflake_secs(&super::search::snowflake_at(1_700_000_000)), Some(1_700_000_000));
    }

    #[test]
    fn a_conversation_is_asked_about_only_when_discord_has_a_newer_message() {
        assert!(has_newer(Some("200"), Some("100")));
        assert!(!has_newer(Some("100"), Some("100")));
        assert!(!has_newer(Some("99"), Some("100")));
        // Nothing stored, but something said: a first sight is the backfill's, yet asking is harmless.
        assert!(has_newer(Some("5"), None));
        // An empty conversation has nothing to miss.
        assert!(!has_newer(None, Some("100")));
        // Ids that are not numbers are not compared.
        assert!(has_newer(Some("abc"), Some("100")));
        // Snowflakes outgrow 32 bits.
        assert!(has_newer(Some("1500000000000000001"), Some("1500000000000000000")));
    }

    #[test]
    fn what_a_channel_says_of_its_newest_message_is_noted_as_it_says_it() {
        let mut into = HashMap::new();
        note_newest(&mut into, &json!({ "id": "1", "last_message_id": "10" }));
        note_newest(&mut into, &json!({ "id": "2", "last_message_id": null }));
        note_newest(&mut into, &json!({ "id": "3" }));
        assert_eq!(into.get("1"), Some(&Some("10".to_string())));
        assert_eq!(into.get("2"), Some(&None));
        assert!(!into.contains_key("3"));
    }
}

#[cfg(test)]
mod asked_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_conversation_is_caught_up_once_in_a_while_and_again_after_a_failure() {
        let mut a = Asked::default();
        let t = Instant::now();
        assert!(a.catch_up_due("b", t));
        assert!(!a.catch_up_due("b", t + Duration::from_secs(60)), "opened again a minute later");
        assert!(a.catch_up_due("other", t));
        assert!(a.catch_up_due("b", t + Duration::from_secs(601)), "ten minutes on");
        a.catch_up_failed("b");
        assert!(a.catch_up_due("b", t + Duration::from_secs(602)), "a failed one is asked again");
    }

    #[test]
    fn older_history_is_asked_for_until_the_start_is_reached_and_not_after() {
        let mut a = Asked::default();
        let t = Instant::now();
        assert!(a.older_due("b", t));
        a.older_answered("b", 50, 50);
        assert!(a.older_due("b", t), "a full page means more");
        a.older_answered("b", 12, 50);
        assert!(!a.older_due("b", t + Duration::from_secs(9999)), "the start was reached");
        assert!(a.older_due("c", t));
        a.older_failed("c", t);
        assert!(!a.older_due("c", t + Duration::from_secs(30)));
        assert!(a.older_due("c", t + Duration::from_secs(61)));
    }

    #[test]
    fn a_new_login_asks_about_its_own_conversations_afresh() {
        let mut a = Asked::default();
        let t = Instant::now();
        a.catch_up_due("discord:1|chat", t);
        a.catch_up_due("discord:2|chat", t);
        a.forget_account("discord:1");
        assert!(a.catch_up_due("discord:1|chat", t));
        assert!(!a.catch_up_due("discord:2|chat", t));
    }
}

