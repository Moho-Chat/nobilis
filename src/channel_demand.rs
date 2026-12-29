//! On-demand channel connection state machine, live notification tracking,
//! join pacing, and 429 backoff with jitter for Kick and Twitch channels.
//!
//! Kept self-contained and pure over monotonic millisecond timestamps so every
//! transition - the one-hour idle grace period, multiple windows and popouts,
//! client disconnects/crashes, autojoin toggles, join pacing, and live
//! notification deduplication - can be driven deterministically with a fake
//! clock in unit tests.

use crate::model::{ChannelState, PriorChatEnd};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

/// How long an on-demand channel stays connected after the last window stops
/// showing it (and no stream player is playing it): one hour.
pub const IDLE_GRACE_MS: u64 = 60 * 60 * 1000;

/// Maximum stream IDs remembered per channel for live-notification dedup.
const MAX_REMEMBERED_STREAMS: usize = 16;

/// Side effect returned by [`DemandTracker`] for the caller to execute outside
/// the state lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemandAction {
    Connect(String),
    GoIdle(String),
}

#[derive(Debug, Clone)]
struct ChannelEntry {
    state: ChannelState,
    error: Option<String>,
    prior_chat_end: Option<PriorChatEnd>,
    autojoin: bool,
    connected_at_ms: Option<u64>,
    last_unviewed_at_ms: Option<u64>,
    idle_deadline_ms: Option<u64>,
}

impl Default for ChannelEntry {
    fn default() -> Self {
        Self {
            state: ChannelState::Idle,
            error: None,
            prior_chat_end: None,
            autojoin: false,
            connected_at_ms: None,
            last_unviewed_at_ms: None,
            idle_deadline_ms: None,
        }
    }
}

/// Tracks which Kick and Twitch channels are currently shown by any client
/// window or stream player, manages their `idle`/`connecting`/`connected`/
/// `failed` states, and schedules the one-hour idle grace period.
#[derive(Debug, Default)]
pub struct DemandTracker {
    /// `(client_id, viewer_id)` -> set of buffer IDs currently held by that viewer.
    viewers: HashMap<(u64, String), HashSet<String>>,
    /// Per-buffer state for registered on-demand channels.
    channels: HashMap<String, ChannelEntry>,
}

impl DemandTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many distinct `(client_id, viewer_id)` holders are currently showing
    /// or playing `buffer_id`.
    pub fn viewer_count(&self, buffer_id: &str) -> usize {
        self.viewers.values().filter(|set| set.contains(buffer_id)).count()
    }

    pub fn state_of(&self, buffer_id: &str) -> Option<ChannelState> {
        self.channels.get(buffer_id).map(|e| e.state)
    }

    #[cfg(test)]
    pub fn prior_chat_end_of(&self, buffer_id: &str) -> Option<PriorChatEnd> {
        self.channels.get(buffer_id).and_then(|e| e.prior_chat_end.clone())
    }

    #[cfg(test)]
    pub fn idle_deadline_of(&self, buffer_id: &str) -> Option<u64> {
        self.channels.get(buffer_id).and_then(|e| e.idle_deadline_ms)
    }

    /// Registers a channel (e.g. when an account connects or a channel is added).
    /// Returns `Some(DemandAction::Connect)` if it should connect now (because
    /// autojoin is on or a window is already showing it).
    pub fn register(&mut self, buffer_id: &str, effective_autojoin: bool, _now_ms: u64) -> Option<DemandAction> {
        let viewed = self.viewer_count(buffer_id) > 0;
        let entry = self.channels.entry(buffer_id.to_string()).or_default();
        entry.autojoin = effective_autojoin;
        if effective_autojoin || viewed {
            entry.idle_deadline_ms = None;
            if matches!(entry.state, ChannelState::Idle | ChannelState::Failed) {
                return Some(DemandAction::Connect(buffer_id.to_string()));
            }
        }
        None
    }

    /// Updates the exact set of buffers shown/played by `(client_id, viewer_id)`.
    pub fn set_viewer(
        &mut self,
        client_id: u64,
        viewer_id: &str,
        next: HashSet<String>,
        now_ms: u64,
    ) -> Vec<DemandAction> {
        let key = (client_id, viewer_id.to_string());
        let prev = if next.is_empty() {
            self.viewers.remove(&key).unwrap_or_default()
        } else {
            self.viewers.insert(key, next.clone()).unwrap_or_default()
        };

        let mut actions = Vec::new();
        for id in next.difference(&prev) {
            if let Some(entry) = self.channels.get_mut(id) {
                entry.idle_deadline_ms = None;
                if matches!(entry.state, ChannelState::Idle | ChannelState::Failed) {
                    actions.push(DemandAction::Connect(id.clone()));
                }
            }
        }
        for id in prev.difference(&next) {
            if self.viewer_count(id) == 0 {
                if let Some(entry) = self.channels.get_mut(id) {
                    entry.last_unviewed_at_ms = Some(now_ms);
                    if !entry.autojoin && matches!(entry.state, ChannelState::Connected | ChannelState::Connecting) {
                        entry.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_GRACE_MS));
                    }
                }
            }
        }
        actions
    }

    /// Releases every viewer registered by `client_id` (called when an IPC
    /// client disconnects or crashes).
    pub fn release_client(&mut self, client_id: u64, now_ms: u64) -> Vec<DemandAction> {
        let mut affected: HashSet<String> = HashSet::new();
        self.viewers.retain(|(cid, _), buffers| {
            if *cid == client_id {
                affected.extend(buffers.iter().cloned());
                false
            } else {
                true
            }
        });
        for id in affected {
            if self.viewer_count(&id) == 0 {
                if let Some(entry) = self.channels.get_mut(&id) {
                    entry.last_unviewed_at_ms = Some(now_ms);
                    if !entry.autojoin && matches!(entry.state, ChannelState::Connected | ChannelState::Connecting) {
                        entry.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_GRACE_MS));
                    }
                }
            }
        }
        Vec::new()
    }

    /// Updates effective autojoin (per-channel OR service autojoin-all) for a channel.
    ///
    /// Turning autojoin on connects an idle/failed channel and cancels any grace
    /// timer. Turning it off starts the one-hour grace timer - or goes idle
    /// immediately if nobody is showing the channel and an hour has already
    /// passed since it was last viewed (or since it connected without being viewed).
    pub fn set_autojoin(&mut self, buffer_id: &str, effective_autojoin: bool, now_ms: u64) -> Option<DemandAction> {
        let viewed = self.viewer_count(buffer_id) > 0;
        let entry = self.channels.get_mut(buffer_id)?;
        entry.autojoin = effective_autojoin;
        if effective_autojoin {
            entry.idle_deadline_ms = None;
            if matches!(entry.state, ChannelState::Idle | ChannelState::Failed) {
                return Some(DemandAction::Connect(buffer_id.to_string()));
            }
            return None;
        }
        if viewed {
            entry.idle_deadline_ms = None;
            return None;
        }
        if matches!(entry.state, ChannelState::Connected | ChannelState::Connecting) {
            if let Some(unviewed) = entry.last_unviewed_at_ms {
                let deadline = unviewed.saturating_add(IDLE_GRACE_MS);
                if now_ms >= deadline {
                    entry.idle_deadline_ms = None;
                    return Some(DemandAction::GoIdle(buffer_id.to_string()));
                }
                entry.idle_deadline_ms = Some(deadline);
            } else if let Some(connected) = entry.connected_at_ms {
                let elapsed = now_ms.saturating_sub(connected);
                if elapsed >= IDLE_GRACE_MS {
                    entry.idle_deadline_ms = None;
                    return Some(DemandAction::GoIdle(buffer_id.to_string()));
                }
                entry.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_GRACE_MS));
            } else {
                entry.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_GRACE_MS));
            }
        }
        None
    }

    /// Ensures a channel connects (or refreshes its grace timer) when sending a
    /// message into it.
    pub fn touch_for_send(&mut self, buffer_id: &str, now_ms: u64) -> Option<DemandAction> {
        let viewed = self.viewer_count(buffer_id) > 0;
        let entry = self.channels.get_mut(buffer_id)?;
        if !viewed {
            entry.last_unviewed_at_ms = Some(now_ms);
            if !entry.autojoin {
                entry.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_GRACE_MS));
            }
        }
        if matches!(entry.state, ChannelState::Idle | ChannelState::Failed) {
            return Some(DemandAction::Connect(buffer_id.to_string()));
        }
        None
    }

    /// Transitions a channel to `Connecting`. Captures `prior_chat_end` only
    /// when coming from `Idle` (or when none is held yet), so retries never
    /// overwrite or pile up markers.
    pub fn mark_connecting(&mut self, buffer_id: &str, prior_chat_end: Option<PriorChatEnd>) -> (ChannelState, Option<PriorChatEnd>) {
        let entry = self.channels.entry(buffer_id.to_string()).or_default();
        if entry.state == ChannelState::Idle || entry.prior_chat_end.is_none() {
            entry.prior_chat_end = prior_chat_end;
        }
        entry.state = ChannelState::Connecting;
        entry.error = None;
        (entry.state, entry.prior_chat_end.clone())
    }

    /// Transitions a channel to `Connected`.
    pub fn mark_connected(&mut self, buffer_id: &str, now_ms: u64) -> Option<PriorChatEnd> {
        let viewed = self.viewer_count(buffer_id) > 0;
        let entry = self.channels.entry(buffer_id.to_string()).or_default();
        entry.state = ChannelState::Connected;
        entry.error = None;
        entry.connected_at_ms = Some(now_ms);
        if !entry.autojoin && !viewed && entry.idle_deadline_ms.is_none() {
            entry.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_GRACE_MS));
        }
        entry.prior_chat_end.clone()
    }

    /// Transitions a channel to `Failed`.
    pub fn mark_failed(&mut self, buffer_id: &str, error: String) -> Option<PriorChatEnd> {
        let entry = self.channels.entry(buffer_id.to_string()).or_default();
        entry.state = ChannelState::Failed;
        entry.error = Some(error);
        entry.idle_deadline_ms = None;
        entry.prior_chat_end.clone()
    }

    /// Transitions a channel to `Idle`, clearing transient connection metadata.
    pub fn mark_idle(&mut self, buffer_id: &str) {
        if let Some(entry) = self.channels.get_mut(buffer_id) {
            entry.state = ChannelState::Idle;
            entry.error = None;
            entry.prior_chat_end = None;
            entry.connected_at_ms = None;
            entry.idle_deadline_ms = None;
        }
    }

    /// Collects every channel whose one-hour idle grace period has expired.
    pub fn collect_due_idle(&mut self, now_ms: u64) -> Vec<String> {
        let mut due = Vec::new();
        for (id, entry) in &self.channels {
            if entry.autojoin {
                continue;
            }
            if !matches!(entry.state, ChannelState::Connected | ChannelState::Connecting) {
                continue;
            }
            if self.viewer_count(id) > 0 {
                continue;
            }
            if entry.idle_deadline_ms.is_some_and(|d| now_ms >= d) {
                due.push(id.clone());
            }
        }
        for id in &due {
            if let Some(entry) = self.channels.get_mut(id) {
                entry.idle_deadline_ms = None;
            }
        }
        due
    }

    /// Returns all channels belonging to `account_id` that should be connected
    /// right now (e.g. after a socket reconnect): autojoined channels, viewed
    /// channels, or channels still within their one-hour grace period.
    pub fn should_be_connected(&self, account_id: &str, now_ms: u64) -> Vec<String> {
        let prefix = format!("{account_id}|");
        let mut out = Vec::new();
        for (id, entry) in &self.channels {
            if !id.starts_with(&prefix) {
                continue;
            }
            let in_grace = matches!(entry.state, ChannelState::Connected | ChannelState::Connecting)
                && entry.idle_deadline_ms.is_some_and(|d| now_ms < d);
            if entry.autojoin || self.viewer_count(id) > 0 || in_grace {
                out.push(id.clone());
            }
        }
        out
    }

    /// Removes a closed/parted channel from tracking.
    pub fn forget(&mut self, buffer_id: &str) {
        self.channels.remove(buffer_id);
        for set in self.viewers.values_mut() {
            set.remove(buffer_id);
        }
    }

    /// Removes every channel belonging to an account being deleted.
    pub fn forget_account(&mut self, account_id: &str) {
        let prefix = format!("{account_id}|");
        self.channels.retain(|id, _| !id.starts_with(&prefix));
        for set in self.viewers.values_mut() {
            set.retain(|id| !id.starts_with(&prefix));
        }
    }

    /// Lists all registered buffer IDs for `account_id` (or all if prefix matches).
    pub fn buffers_with_prefix(&self, prefix: &str) -> Vec<String> {
        self.channels.keys().filter(|id| id.starts_with(prefix)).cloned().collect()
    }
}

/// Tracks offline -> live transitions per channel so live notifications fire:
/// - only when a channel changes from off to live (never on startup for
///   channels already live),
/// - at most once per stream ID (even if the API briefly flickers or both a
///   push event and a poll observe the same broadcast).
#[derive(Debug, Default)]
pub struct LiveNotifier {
    entries: HashMap<String, LiveEntry>,
}

#[derive(Debug, Default)]
struct LiveEntry {
    initialized: bool,
    was_live: bool,
    notified_ids: VecDeque<String>,
}

impl LiveEntry {
    fn remember_stream(&mut self, id: &str) {
        if id.is_empty() || self.notified_ids.iter().any(|s| s == id) {
            return;
        }
        self.notified_ids.push_back(id.to_string());
        while self.notified_ids.len() > MAX_REMEMBERED_STREAMS {
            self.notified_ids.pop_front();
        }
    }

    fn already_notified(&self, id: &str) -> bool {
        !id.is_empty() && self.notified_ids.iter().any(|s| s == id)
    }
}

impl LiveNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the latest live state for `buffer_id`. Returns `true` iff a live
    /// notification should be emitted right now.
    pub fn observe(
        &mut self,
        buffer_id: &str,
        live: bool,
        stream_id: Option<&str>,
        notify_enabled: bool,
    ) -> bool {
        let entry = self.entries.entry(buffer_id.to_string()).or_default();
        if !entry.initialized {
            entry.initialized = true;
            entry.was_live = live;
            if live {
                if let Some(sid) = stream_id {
                    entry.remember_stream(sid);
                }
            }
            return false;
        }

        if live {
            if !entry.was_live {
                entry.was_live = true;
                if let Some(sid) = stream_id {
                    if entry.already_notified(sid) {
                        return false;
                    }
                    entry.remember_stream(sid);
                }
                return notify_enabled;
            }
            // Already live: still remember the stream id if it just became known
            // (e.g. a channel lookup supplying the id after followed_live).
            if let Some(sid) = stream_id {
                entry.remember_stream(sid);
            }
            false
        } else {
            entry.was_live = false;
            false
        }
    }

    /// Marks an already-live channel as seen when the user turns "Notify me
    /// when live" on mid-stream, so toggling the switch never fires a spurious
    /// notification for the broadcast already on air.
    pub fn seed_already_live(&mut self, buffer_id: &str, stream_id: Option<&str>) {
        let entry = self.entries.entry(buffer_id.to_string()).or_default();
        entry.initialized = true;
        entry.was_live = true;
        if let Some(sid) = stream_id {
            entry.remember_stream(sid);
        }
    }

    pub fn forget(&mut self, buffer_id: &str) {
        self.entries.remove(buffer_id);
    }

    pub fn forget_account(&mut self, account_id: &str) {
        let prefix = format!("{account_id}|");
        self.entries.retain(|id, _| !id.starts_with(&prefix));
    }
}

/// Sliding-window rate limiter for IRC JOIN commands.
///
/// Twitch documents a JOIN limit of 20 join attempts per 10 seconds per user
/// (<https://dev.twitch.tv/docs/chat/irc/#rate-limits>). Allowing a small
/// immediate burst keeps single on-demand clicks instant while pacing larger
/// batches (such as enabling "Join every channel automatically") cleanly inside
/// the 20/10s budget.
#[derive(Debug, Clone)]
pub struct JoinPacer {
    max_joins: usize,
    window_ms: u64,
    min_spacing_ms: u64,
    burst: usize,
    sent_ms: VecDeque<u64>,
}

impl JoinPacer {
    /// Twitch's documented 20 joins per 10 seconds, allowing up to 3 immediate
    /// clicks before pacing every 550 ms.
    #[cfg(test)]
    pub fn twitch() -> Self {
        Self::new(20, 10_000, 550, 3)
    }

    pub fn new(max_joins: usize, window_ms: u64, min_spacing_ms: u64, burst: usize) -> Self {
        Self {
            max_joins: max_joins.max(1),
            window_ms: window_ms.max(1),
            min_spacing_ms,
            burst: burst.max(1),
            sent_ms: VecDeque::new(),
        }
    }

    fn prune(&mut self, now_ms: u64) {
        while self.sent_ms.front().is_some_and(|&t| now_ms.saturating_sub(t) >= self.window_ms) {
            self.sent_ms.pop_front();
        }
    }

    /// How long to wait before the next JOIN may be sent (0 when ready now).
    pub fn wait_ms(&mut self, now_ms: u64) -> u64 {
        self.prune(now_ms);
        let mut ready_at = now_ms;
        if self.sent_ms.len() >= self.max_joins {
            if let Some(&oldest) = self.sent_ms.front() {
                ready_at = ready_at.max(oldest.saturating_add(self.window_ms));
            }
        }
        if self.sent_ms.len() >= self.burst {
            if let Some(&last) = self.sent_ms.back() {
                ready_at = ready_at.max(last.saturating_add(self.min_spacing_ms));
            }
        }
        ready_at.saturating_sub(now_ms)
    }

    /// Records that a JOIN was sent at `now_ms`.
    pub fn record(&mut self, now_ms: u64) {
        self.prune(now_ms);
        self.sent_ms.push_back(now_ms);
    }
}

/// Generous upper bound for `Retry-After` waits (15 minutes), so we honour
/// what the server asks for without stalling indefinitely on a bogus header.
pub const MAX_RETRY_AFTER_SECS: u64 = 15 * 60;

/// Computes a 429 retry wait honouring `Retry-After` (in seconds), with an
/// exponential floor and up to +30% jitter added on top (never below what the
/// server asked for, capped at [`MAX_RETRY_AFTER_SECS`]).
///
/// `jitter_unit` is a value in `[0.0, 1.0]` (supplied deterministically by
/// tests or from subsecond clock noise in production).
pub fn backoff_with_jitter(attempt: u32, retry_after_secs: Option<u64>, jitter_unit: f64) -> Duration {
    let exp = attempt.saturating_sub(1).min(5);
    let floor_secs = (2u64 << exp).min(60);
    let base_secs = retry_after_secs.map_or(floor_secs, |ra| ra.min(MAX_RETRY_AFTER_SECS).max(floor_secs));
    let unit = jitter_unit.clamp(0.0, 1.0);
    let base_ms = base_secs.saturating_mul(1000);
    let jitter_ms = ((base_ms as f64) * 0.30 * unit).round() as u64;
    Duration::from_millis(base_ms.saturating_add(jitter_ms))
}

/// Parses an HTTP `Retry-After` header value as either delta-seconds (`"12"`)
/// or an RFC 2822 HTTP-date (`"Mon, 28 Dec 2026 20:00:15 GMT"`).
pub fn parse_retry_after(header_value: &str, now_unix_secs: i64) -> Option<u64> {
    let trimmed = header_value.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    let dt = chrono::DateTime::parse_from_rfc2822(trimmed).ok()?;
    let delta = dt.timestamp().saturating_sub(now_unix_secs);
    Some(delta.max(0) as u64)
}

/// Monotonic millisecond clock anchored at process start, for production calls
/// into [`DemandTracker`].
pub fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let origin = START.get_or_init(std::time::Instant::now);
    origin.elapsed().as_millis() as u64
}

/// Cheap pseudo-random jitter in `[0.0, 1.0]` derived from monotonic clock
/// nanoseconds mixed with a counter so concurrent callers diverge.
pub fn jitter_unit() -> f64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos.wrapping_mul(6364136223846793005).wrapping_add(seq.wrapping_mul(1442695040888963407));
    ((mixed >> 32) % 10_000) as f64 / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn opens_on_demand_and_goes_idle_after_one_hour_with_fake_clock() {
        let mut d = DemandTracker::new();
        let ch = "kick:alice|streamer";
        assert_eq!(d.register(ch, false, 0), None, "starts idle when autojoin is off");
        assert_eq!(d.state_of(ch), Some(ChannelState::Idle));

        // Window opens channel -> connects immediately.
        let actions = d.set_viewer(1, "main", set(&[ch]), 1_000);
        assert_eq!(actions, vec![DemandAction::Connect(ch.into())]);
        d.mark_connecting(ch, Some(PriorChatEnd { message_id: "m1".into(), ts: 500 }));
        d.mark_connected(ch, 1_500);
        assert_eq!(d.state_of(ch), Some(ChannelState::Connected));

        // Window switches away at t = 10_000 -> 1-hour timer starts.
        assert!(d.set_viewer(1, "main", set(&[]), 10_000).is_empty());
        assert_eq!(d.idle_deadline_of(ch), Some(10_000 + IDLE_GRACE_MS));

        // 59m59s later: still connected, not due yet.
        assert!(d.collect_due_idle(10_000 + IDLE_GRACE_MS - 1).is_empty());
        assert_eq!(d.state_of(ch), Some(ChannelState::Connected));

        // At exactly 1 hour: due to go idle.
        assert_eq!(d.collect_due_idle(10_000 + IDLE_GRACE_MS), vec![ch.to_string()]);
        d.mark_idle(ch);
        assert_eq!(d.state_of(ch), Some(ChannelState::Idle));
        assert_eq!(d.prior_chat_end_of(ch), None, "prior marker clears on idle");
    }

    #[test]
    fn multiple_viewers_popout_stream_and_client_crash_count_correctly() {
        let mut d = DemandTracker::new();
        let ch = "twitch:alice|bob";
        d.register(ch, false, 0);

        // Client 1 main window + Client 1 popout + Client 1 stream player + Client 2 window.
        assert_eq!(d.set_viewer(1, "main", set(&[ch]), 1_000), vec![DemandAction::Connect(ch.into())]);
        d.mark_connecting(ch, None);
        d.mark_connected(ch, 1_100);
        assert!(d.set_viewer(1, "popout:bob", set(&[ch]), 2_000).is_empty());
        assert!(d.set_viewer(1, "stream:main", set(&[ch]), 3_000).is_empty());
        assert!(d.set_viewer(2, "main", set(&[ch]), 4_000).is_empty());
        assert_eq!(d.viewer_count(ch), 4);

        // Client 1 main window leaves -> 3 holders left, no idle timer.
        d.set_viewer(1, "main", set(&[]), 5_000);
        assert_eq!(d.viewer_count(ch), 3);
        assert_eq!(d.idle_deadline_of(ch), None);

        // Client 1 crashes (all of its remaining viewers - popout + stream - drop at once).
        d.release_client(1, 6_000);
        assert_eq!(d.viewer_count(ch), 1, "Client 2 still holds it");
        assert_eq!(d.idle_deadline_of(ch), None, "still shown by Client 2");

        // Client 2 crashes too -> now shown by nobody, 1-hour timer starts.
        d.release_client(2, 7_000);
        assert_eq!(d.viewer_count(ch), 0);
        assert_eq!(d.idle_deadline_of(ch), Some(7_000 + IDLE_GRACE_MS));

        // Stream player opens again at 30m -> cancels the timer, stays connected without reconnecting.
        let half_hour = 7_000 + IDLE_GRACE_MS / 2;
        assert!(d.set_viewer(3, "stream:main", set(&[ch]), half_hour).is_empty());
        assert_eq!(d.idle_deadline_of(ch), None);
        assert!(d.collect_due_idle(7_000 + IDLE_GRACE_MS + 10_000).is_empty());
    }

    #[test]
    fn autojoin_toggles_connect_start_hour_or_go_idle_when_hour_is_past() {
        let mut d = DemandTracker::new();
        let ch = "kick:alice|auto";
        d.register(ch, false, 0);

        // Turning autojoin ON connects an idle channel.
        assert_eq!(d.set_autojoin(ch, true, 1_000), Some(DemandAction::Connect(ch.into())));
        d.mark_connecting(ch, None);
        d.mark_connected(ch, 1_500);
        assert_eq!(d.idle_deadline_of(ch), None);

        // Viewed and left while autojoin is ON -> stays connected forever.
        d.set_viewer(1, "main", set(&[ch]), 2_000);
        d.set_viewer(1, "main", set(&[]), 3_000);
        assert_eq!(d.idle_deadline_of(ch), None);

        // Turning autojoin OFF 20 minutes after last unviewed -> 40 minutes left in the hour.
        let twenty_min = 3_000 + 20 * 60 * 1000;
        assert_eq!(d.set_autojoin(ch, false, twenty_min), None);
        assert_eq!(d.idle_deadline_of(ch), Some(3_000 + IDLE_GRACE_MS));

        // Turn back ON, wait > 1 hour past last_unviewed, then turn OFF -> goes idle immediately.
        assert_eq!(d.set_autojoin(ch, true, twenty_min + 1_000), None);
        let two_hours = 3_000 + 2 * IDLE_GRACE_MS;
        assert_eq!(d.set_autojoin(ch, false, two_hours), Some(DemandAction::GoIdle(ch.into())));
    }

    #[test]
    fn autojoin_never_viewed_starts_hour_within_first_hour_and_idles_after() {
        let mut d = DemandTracker::new();
        let ch = "twitch:alice|neverviewed";
        assert_eq!(d.register(ch, true, 0), Some(DemandAction::Connect(ch.into())));
        d.mark_connecting(ch, None);
        d.mark_connected(ch, 1_000);

        // Turned off 5 minutes later (never viewed) -> starts the hour.
        let five_min = 1_000 + 5 * 60 * 1000;
        assert_eq!(d.set_autojoin(ch, false, five_min), None);
        assert_eq!(d.idle_deadline_of(ch), Some(five_min + IDLE_GRACE_MS));

        // Turned back on, then turned off after 2 hours without ever being viewed -> goes idle immediately.
        d.set_autojoin(ch, true, five_min + 1_000);
        assert_eq!(d.set_autojoin(ch, false, 1_000 + 2 * IDLE_GRACE_MS), Some(DemandAction::GoIdle(ch.into())));
    }

    #[test]
    fn prior_chat_end_is_captured_once_per_visit_and_not_overwritten_on_retry() {
        let mut d = DemandTracker::new();
        let ch = "kick:alice|room";
        d.register(ch, false, 0);

        let first = PriorChatEnd { message_id: "m10".into(), ts: 1000 };
        d.mark_connecting(ch, Some(first.clone()));
        assert_eq!(d.prior_chat_end_of(ch), Some(first.clone()));

        // Failure + retry preserves the original prior_chat_end instead of stacking or replacing.
        d.mark_failed(ch, "timeout".into());
        d.mark_connecting(ch, Some(PriorChatEnd { message_id: "m11".into(), ts: 1050 }));
        assert_eq!(d.prior_chat_end_of(ch), Some(first.clone()));

        d.mark_connected(ch, 2_000);
        assert_eq!(d.prior_chat_end_of(ch), Some(first));

        // After going idle, the next visit captures a fresh marker.
        d.mark_idle(ch);
        assert_eq!(d.prior_chat_end_of(ch), None);
        let second = PriorChatEnd { message_id: "m25".into(), ts: 5000 };
        d.mark_connecting(ch, Some(second.clone()));
        assert_eq!(d.prior_chat_end_of(ch), Some(second));
    }

    #[test]
    fn live_notifier_fires_once_per_stream_and_never_on_startup() {
        let mut n = LiveNotifier::new();
        let ch = "twitch:alice|streamer";

        // Already live at startup -> never notifies.
        assert!(!n.observe(ch, true, Some("stream-1"), true));
        // Still live on next poll -> does not notify.
        assert!(!n.observe(ch, true, Some("stream-1"), true));
        // Brief API flicker offline then back online with SAME stream id -> does not double-notify.
        assert!(!n.observe(ch, false, None, true));
        assert!(!n.observe(ch, true, Some("stream-1"), true));

        // Goes offline, then starts a brand-new stream -> notifies ONCE.
        assert!(!n.observe(ch, false, None, true));
        assert!(n.observe(ch, true, Some("stream-2"), true));
        // Repeated poll / push for the same stream -> does not notify again.
        assert!(!n.observe(ch, true, Some("stream-2"), true));
        assert!(!n.observe(ch, false, None, true));
        assert!(!n.observe(ch, true, Some("stream-2"), true));

        // Disabled channel never notifies, even on a new stream.
        assert!(!n.observe(ch, false, None, false));
        assert!(!n.observe(ch, true, Some("stream-3"), false));

        // Channel offline at startup, then goes live -> notifies once.
        let ch2 = "kick:alice|other";
        assert!(!n.observe(ch2, false, None, true));
        assert!(n.observe(ch2, true, Some("9001"), true));
        assert!(!n.observe(ch2, true, Some("9001"), true));
    }

    #[test]
    fn twitch_join_pacer_allows_quick_clicks_and_never_exceeds_twenty_in_ten_seconds() {
        let mut pacer = JoinPacer::twitch();
        let mut now = 0u64;
        let mut sent = Vec::new();
        for _ in 0..35 {
            let wait = pacer.wait_ms(now);
            now += wait;
            pacer.record(now);
            sent.push(now);
        }
        // First 3 clicks are immediate.
        assert_eq!(&sent[0..3], &[0, 0, 0]);
        // Never more than 20 joins in any 10-second sliding window.
        for (i, &t) in sent.iter().enumerate() {
            let in_window = sent[..=i].iter().filter(|&&prev| t.saturating_sub(prev) < 10_000).count();
            assert!(in_window <= 20, "exceeded 20 joins in 10s at index {i} (t={t}): {in_window}");
        }
    }

    #[test]
    fn backoff_honours_retry_after_and_adds_bounded_jitter() {
        // Without Retry-After: attempt 1 floor = 2s, attempt 2 = 4s, attempt 3 = 8s.
        assert_eq!(backoff_with_jitter(1, None, 0.0), Duration::from_secs(2));
        assert_eq!(backoff_with_jitter(1, None, 1.0), Duration::from_millis(2600));
        assert_eq!(backoff_with_jitter(2, None, 0.5), Duration::from_millis(4600));
        assert_eq!(backoff_with_jitter(3, None, 0.0), Duration::from_secs(8));

        // With Retry-After larger than floor: honours Retry-After + jitter.
        assert_eq!(backoff_with_jitter(1, Some(15), 0.0), Duration::from_secs(15));
        assert_eq!(backoff_with_jitter(1, Some(15), 1.0), Duration::from_millis(19_500));

        // With Retry-After of 0: still respects exponential floor.
        assert_eq!(backoff_with_jitter(1, Some(0), 0.0), Duration::from_secs(2));

        // With Retry-After larger than 60s: still honoured (never cut below server value), with jitter on top.
        assert_eq!(backoff_with_jitter(1, Some(120), 0.0), Duration::from_secs(120));
        assert_eq!(backoff_with_jitter(1, Some(120), 1.0), Duration::from_secs(156));

        // With huge Retry-After: capped at 15 minutes (MAX_RETRY_AFTER_SECS) base.
        assert_eq!(backoff_with_jitter(1, Some(3600), 0.0), Duration::from_secs(MAX_RETRY_AFTER_SECS));

        // Parses both delta-seconds and HTTP-date.
        assert_eq!(parse_retry_after("12", 1000), Some(12));
        assert_eq!(parse_retry_after("Mon, 28 Dec 2026 20:00:15 GMT", 1798488000), Some(15));
    }

    #[test]
    fn channel_prefs_and_flags_persist_and_existing_profiles_default_autojoin_off() {
        let dir = std::env::temp_dir().join(format!("nobilis-demand-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("accounts.toml");

        // Existing profile written before this feature: no autojoin fields at all.
        let store = crate::accounts::AccountStore::open(path.clone()).unwrap();
        store
            .add_kick(crate::accounts::KickAccountConfig {
                username: "alice".into(),
                channels: vec!["streamer".into()],
                ..Default::default()
            })
            .unwrap();
        store
            .add_twitch(crate::accounts::TwitchAccountConfig {
                login: "alice".into(),
                channels: vec!["bob".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.channel_prefs(), crate::accounts::ChannelPrefs::default());
        assert!(!store.is_effective_autojoin("kick:alice", "streamer"));
        assert!(!store.is_effective_autojoin("twitch:alice", "bob"));

        // Persist per-channel autojoin, notify-live, and per-service autojoin-all.
        store.set_channel_autojoin("kick:alice", "streamer", true).unwrap();
        store.set_channel_notify_live("twitch:alice", "bob", true).unwrap();
        store.set_channel_prefs(Some(true), Some(false)).unwrap();

        let reopened = crate::accounts::AccountStore::open(path).unwrap();
        assert!(reopened.channel_prefs().kick_autojoin_all);
        assert!(!reopened.channel_prefs().twitch_autojoin_all);
        assert!(reopened.is_channel_autojoin("kick:alice", "streamer"));
        assert!(reopened.is_channel_notify_live("twitch:alice", "bob"));
        assert!(!reopened.is_channel_autojoin("twitch:alice", "bob"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn marker_does_not_pile_up_in_scrollback_and_stays_at_earlier_chat_end() {
        let state = crate::backend::kick::testkit::simulated_daemon("demand-marker-scrollback");
        state
            .accounts
            .add_kick(crate::accounts::KickAccountConfig {
                username: "alice".into(),
                channels: vec!["room".into()],
                ..Default::default()
            })
            .unwrap();
        let buffer_id = crate::model::buffer_id("kick:alice", "room");
        state.runtime.ensure_buffer(&state, "kick:alice", "room", "channel");
        state.runtime.demand_register(&state, "kick:alice", "room");

        // Prior stored message from earlier visit.
        state.runtime.record_message_at(
            &state, "kick:alice", "room", "channel", "bob", "earlier line", false, "chat",
            None, Some("m1".into()), false, None, vec![], vec![], None, Some(1000), None, None,
        );
        let before_count = state.store.get_backlog(&buffer_id, 0, 50).unwrap().len();
        assert_eq!(before_count, 1);

        // Visit 1: idle -> connecting -> connected -> idle (repeated 3 times).
        for _ in 0..3 {
            state.runtime.demand_mark_connecting(&state, &buffer_id);
            let b = state.runtime.get_buffer(&buffer_id).unwrap();
            assert_eq!(b.channel_state, Some(ChannelState::Connecting));
            assert_eq!(b.prior_chat_end, Some(PriorChatEnd { message_id: "m1".into(), ts: 1000 }));
            state.runtime.demand_mark_connected(&state, &buffer_id);
            state.runtime.demand_mark_idle(&state, &buffer_id);
        }
        // Stored scrollback still has ONLY the 1 real message: no connecting lines or markers piled up.
        let rows = state.store.get_backlog(&buffer_id, 0, 50).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "m1");

        // Visit 4: connect and backfill a newer message + duplicate of m1; marker still points to m1 (1000).
        state.runtime.demand_mark_connecting(&state, &buffer_id);
        state.runtime.demand_mark_connected(&state, &buffer_id);
        state.runtime.record_message_at(
            &state, "kick:alice", "room", "channel", "bob", "earlier line", false, "chat",
            None, Some("m1".into()), false, None, vec![], vec![], None, Some(1000), None, None,
        );
        state.runtime.record_message_at(
            &state, "kick:alice", "room", "channel", "carol", "gap fill line", false, "chat",
            None, Some("m2".into()), false, None, vec![], vec![], None, Some(1500), None, None,
        );
        let rows = state.store.get_backlog(&buffer_id, 0, 50).unwrap();
        assert_eq!(rows.len(), 2, "duplicate m1 not inserted twice");
        assert_eq!(
            state.runtime.get_buffer(&buffer_id).unwrap().prior_chat_end,
            Some(PriorChatEnd { message_id: "m1".into(), ts: 1000 }),
            "marker still anchors to where earlier chat ended"
        );
    }

    #[tokio::test]
    async fn live_notification_emits_once_per_stream_through_existing_notification_event() {
        let state = crate::backend::kick::testkit::simulated_daemon("demand-live-notify");
        state
            .accounts
            .add_twitch(crate::accounts::TwitchAccountConfig {
                login: "alice".into(),
                channels: vec!["bob".into(), "carol".into()],
                notify_live_channels: vec!["bob".into(), "carol".into()],
                ..Default::default()
            })
            .unwrap();
        let bob = crate::model::buffer_id("twitch:alice", "bob");
        let carol = crate::model::buffer_id("twitch:alice", "carol");
        state.runtime.ensure_buffer(&state, "twitch:alice", "bob", "channel");
        state.runtime.ensure_buffer(&state, "twitch:alice", "carol", "channel");
        let mut rx = state.events.subscribe();

        // Startup: bob is already live, carol is offline -> ZERO notifications.
        state.runtime.observe_live_status(&state, "twitch:alice", &bob, "Bob", true, Some("s1"), Some("Live at boot"), Some("Chess"), None);
        state.runtime.observe_live_status(&state, "twitch:alice", &carol, "Carol", false, None, None, None, None);

        // Carol goes live with stream s2 -> ONE notification.
        state.runtime.observe_live_status(&state, "twitch:alice", &carol, "Carol", true, Some("s2"), Some("Morning Stream"), Some("Art"), None);
        // Same stream s2 observed again (even after a flicker) -> NO second notification.
        state.runtime.observe_live_status(&state, "twitch:alice", &carol, "Carol", false, None, None, None, None);
        state.runtime.observe_live_status(&state, "twitch:alice", &carol, "Carol", true, Some("s2"), Some("Morning Stream"), Some("Art"), None);

        let mut notes = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.name == "notification" {
                notes.push(ev.data);
            }
        }
        assert_eq!(notes.len(), 1, "only carol's off->live transition should notify: {notes:?}");
        assert_eq!(notes[0]["bufferId"], carol);
        assert_eq!(notes[0]["title"], "Carol is live");
        assert_eq!(notes[0]["body"], "Morning Stream · Art");
    }
}
