//! Whether a channel is live, and who is following one that just went live.
//!
//! Kick's own site answers this by polling, and so does this - there is no
//! event for "somebody you follow started streaming" that arrives on a socket
//! nobody is subscribed to yet.

use super::*;

/// Tells the client what is on air in a channel, and remembers it so a window
/// opening later can be told the same thing.
///
/// Kick's own channel endpoint carries all of it and this backend was already
/// calling it - the numbers were parsed away and dropped.
pub(super) fn announce_stream(state: &AppState, buffer_id: &str, channel: &api::Channel, following: Option<bool>, playback: Option<&api::Playback>) {
    let stream = serde_json::json!({
        "bufferId": buffer_id,
        "live": channel.live.is_some(),
        "title": channel.live.as_ref().map(|l| l.title.clone()),
        "category": channel.live.as_ref().and_then(|l| l.category.clone()),
        // The broadcast's own id, which is not the channel's and changes every
        // time somebody goes live. Watch time is counted on it - see
        // backend/kick/watch.rs - so it rides the stream event, which is
        // already the thing that notices going live and going off.
        "livestreamId": channel.live.as_ref().and_then(|l| l.id),
        "viewers": channel.live.as_ref().and_then(|l| l.viewers),
        "startedTs": channel.live.as_ref().and_then(|l| l.started_ts),
        "followers": channel.followers,
        // Where the picture is. On the stream event rather than fetched by
        // whoever wants to watch, because every frontend that shows video
        // needs it and the refresh already running is what replaces the
        // signed token before it expires.
        "playbackUrl": playback.map(|p| p.url.clone()),
        // When that address stops being accepted, so whoever plays it can ask for a new one in time
        // rather than finding out from a segment that is refused.
        "playbackExpires": playback.and_then(|p| p.expires),
        // Absent rather than false for an account that is not signed in:
        // "not following" and "cannot say" are different, and a button that
        // offers to follow when it cannot is a button that fails when pressed.
        "following": following,
    });
    state.runtime.set_kick_stream(buffer_id, stream.clone());
    state.runtime.mark_kick_stream_fetched(buffer_id);
    state.events.emit("kickStream", stream);
    if let Some((account_id, _)) = buffer_id.split_once('|') {
        let stream_id = channel.live.as_ref().and_then(|l| l.id).map(|id| id.to_string());
        let title = channel.live.as_ref().map(|l| l.title.as_str());
        let category = channel.live.as_ref().and_then(|l| l.category.as_deref());
        let display = if channel.username.is_empty() { channel.slug.as_str() } else { channel.username.as_str() };
        state.runtime.observe_live_status(
            state,
            account_id,
            buffer_id,
            display,
            channel.live.is_some(),
            stream_id.as_deref(),
            title,
            category,
            channel.avatar_url.as_deref(),
        );
    }
}

/// How long before an address stops being accepted a new one is asked for.
const RENEW_BEFORE: i64 = 180;

/// The address of a live channel's video: the one the stream already has while it is good for a few
/// minutes yet, otherwise a new one from the call that gives only that, and failing that the one the
/// channel payload carried.
pub(super) async fn playback_for(state: &AppState, buffer_id: &str, http: &reqwest::Client, channel: &api::Channel) -> Option<api::Playback> {
    channel.live.as_ref()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default();
    if let Some(have) = state.runtime.kick_stream(buffer_id) {
        let url = have["playbackUrl"].as_str();
        let expires = have["playbackExpires"].as_i64();
        if let (Some(url), Some(expires)) = (url, expires) {
            if expires - now > RENEW_BEFORE {
                return Some(api::Playback::of(url));
            }
        }
    }
    match api::playback(http, &channel.slug).await {
        Ok(p) => {
            if p.ads_opt_out == Some(false) {
                tracing::warn!("kick: a channel's address no longer opts out of ads");
            }
            Some(p)
        }
        Err(e) => {
            tracing::debug!("kick: the address for {}: {e:#}", channel.slug);
            channel.playback_url.as_deref().map(api::Playback::of)
        }
    }
}

/// Whether this account follows the channel, where it can say.
pub(super) async fn following_now(
    state: &AppState,
    http: &reqwest::Client,
    account_id: &str,
    slug: &str,
    known: Option<bool>,
) -> Option<bool> {
    // Nothing to ask with. This is the one honest "cannot say", and the
    // client draws it as an account that is not signed in.
    let token = state.accounts.get_kick(account_id).and_then(|c| c.token).filter(|t| !t.is_empty())?;
    match api::standing(http, &token, slug).await {
        Ok(standing) => Some(standing.following),
        // A question that could not be asked is not an answer of "no idea".
        //
        // It used to be: any failure here became None, which is the value
        // that means signed out - so one rate-limited request drew the whole
        // account as logged out of Kick. Kick rate-limits this endpoint
        // readily, and every open window asking on its own minute is how that
        // happens, so this is a state the client reached routinely.
        Err(e) => {
            tracing::debug!("kick[{account_id}]: reading standing in {slug}: {e:#}");
            known
        }
    }
}

/// Re-reads whether this account follows a channel and says so.
///
/// Its own function because following is the one thing here a person changes
/// from this client - the rest of what a channel says about itself changes
/// because the streamer did something.
pub async fn refresh_standing(state: &AppState, buffer_id: &str) {
    let Some(channel) = state.runtime.kick_channel(buffer_id) else { return };
    let Some(buffer) = state.runtime.get_buffer(buffer_id) else { return };
    let Ok(http) = api::client() else { return };
    let known = state.runtime.kick_stream(buffer_id).and_then(|s| s["following"].as_bool());
    let following = following_now(state, &http, &buffer.account_id, &channel.slug, known).await;
    if let Some(mut stream) = state.runtime.kick_stream(buffer_id) {
        stream["following"] = serde_json::json!(following);
        state.runtime.set_kick_stream(buffer_id, stream.clone());
        state.events.emit("kickStream", stream);
    }
}

/// How recently a channel must have been asked about directly for a second ask
/// to be pointless.
///
/// Opening a client with thirty Kick channels subscribes to thirty buffers at
/// once, and each subscription used to become its own channel fetch; the poll
/// above covers all of them for the price of one request.
/// Just under the minute each open window asks on, so two windows watching
/// the same channel cost what one does rather than twice what one does.
pub(super) const DIRECT_REFRESH: Duration = Duration::from_secs(50);

/// Live state for everything this account follows, in one bulk fetch.
///
/// Updates every Kick channel buffer this account holds - idle or connected -
/// so no live dot ever goes stale when chat disconnects. Returns the set of
/// normalised slugs that the follow list covered.
pub async fn refresh_followed_live_now(
    state: &AppState,
    http: &reqwest::Client,
    account_id: &str,
    token: &str,
) -> std::collections::HashSet<String> {
    refresh_followed_live(state, http, account_id, token).await
}

pub(super) async fn refresh_followed_live(
    state: &AppState,
    http: &reqwest::Client,
    account_id: &str,
    token: &str,
) -> std::collections::HashSet<String> {
    let mut covered = std::collections::HashSet::new();
    let rows = match api::followed_live(http, token).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::debug!("kick[{account_id}]: polling live channels: {e:#}");
            return covered;
        }
    };
    for row in rows {
        covered.insert(row.slug.clone());
        let buffer_id = crate::model::buffer_id(account_id, &row.slug);
        if state.runtime.get_buffer(&buffer_id).is_none() {
            continue;
        }
        if let Some(avatar) = row.avatar_url.as_deref().filter(|a| !a.is_empty()) {
            state.runtime.set_buffer_avatar(state, &buffer_id, avatar);
        }
        let mut stream = state.runtime.kick_stream(&buffer_id).unwrap_or_else(|| {
            serde_json::json!({ "bufferId": buffer_id, "live": false })
        });
        let was_live = stream["live"].as_bool().unwrap_or(false);
        let before = stream.clone();
        stream["live"] = serde_json::json!(row.live);
        stream["viewers"] = serde_json::json!(row.viewers);
        if row.live {
            if let Some(id) = row.livestream_id {
                stream["livestreamId"] = serde_json::json!(id);
            }
            // The full follow list carries no session title, so a title
            // already known from the channel itself is better than none.
            if let Some(ref title) = row.title {
                stream["title"] = serde_json::json!(title);
            }
            if let Some(ref category) = row.category {
                stream["category"] = serde_json::json!(category);
            }
        } else {
            stream["title"] = serde_json::Value::Null;
            stream["category"] = serde_json::Value::Null;
            stream["startedTs"] = serde_json::Value::Null;
            stream["livestreamId"] = serde_json::Value::Null;
            stream["playbackUrl"] = serde_json::Value::Null;
            stream["playbackExpires"] = serde_json::Value::Null;
        }
        // This list says nothing about whether the account follows the
        // channel - it is the follow list, so it does, and anything already
        // known stays as it is.
        if stream["following"].is_null() {
            stream["following"] = serde_json::json!(true);
        }
        if stream != before {
            state.runtime.set_kick_stream(&buffer_id, stream.clone());
            state.events.emit("kickStream", stream.clone());
        }
        // When a channel with live alerts just transitioned off -> live and the
        // bulk row carried no livestream id, do one paced lookup for that single
        // channel so we record the real stream id for once-per-stream dedup and
        // grab its playback URL; if that fails, still observe with what we have.
        let known_id = stream["livestreamId"].as_u64().map(|n| n.to_string());
        if row.live && !was_live && known_id.is_none() && state.accounts.is_channel_notify_live(account_id, &row.slug) {
            if let Ok(fresh) = api::channel(http, &row.slug).await {
                let playback = fresh.playback_url.as_deref().filter(|_| fresh.live.is_some()).map(api::Playback::of);
                announce_stream(state, &buffer_id, &fresh, Some(true), playback.as_ref());
                continue;
            }
        }
        state.runtime.observe_live_status(
            state,
            account_id,
            &buffer_id,
            &row.slug,
            row.live,
            known_id.as_deref(),
            stream["title"].as_str(),
            stream["category"].as_str(),
            row.avatar_url.as_deref(),
        );
    }
    covered
}

/// How many unfollowed/signed-out Kick channels to check in one slow background
/// pass so live dots stay honest without triggering rate limits.
pub(super) const UNCOVERED_LIVE_BATCH: usize = 3;

/// Slowly polls live status for saved Kick channels not covered by the bulk
/// follow list (signed-out accounts or channels the user does not follow).
pub(super) async fn refresh_uncovered_live(
    state: &AppState,
    http: &reqwest::Client,
    account_id: &str,
    slugs: &[String],
) {
    for slug in slugs {
        let buffer_id = crate::model::buffer_id(account_id, slug);
        if state.runtime.get_buffer(&buffer_id).is_none() {
            continue;
        }
        match api::channel_in_background(http, slug).await {
            Ok(fresh) => {
                if let Some(avatar) = fresh.avatar_url.as_deref().filter(|a| !a.is_empty()) {
                    state.runtime.set_buffer_avatar(state, &buffer_id, avatar);
                }
                let known_following = state.runtime.kick_stream(&buffer_id).and_then(|s| s["following"].as_bool());
                let playback = fresh.playback_url.as_deref().filter(|_| fresh.live.is_some()).map(api::Playback::of);
                announce_stream(state, &buffer_id, &fresh, known_following, playback.as_ref());
            }
            Err(e) => tracing::debug!("kick[{account_id}]: live check for {slug}: {e:#}"),
        }
    }
}

/// Asks Kick what a channel is doing now and says so.
///
/// Used when the answer has just changed - a stream starting or ending - and
/// when somebody opens the channel, since a viewer count from an hour ago is
/// worse than none.
pub async fn refresh_stream(state: &AppState, buffer_id: &str) {
    if !state.runtime.kick_stream_due(buffer_id, DIRECT_REFRESH) {
        return;
    }
    refresh_stream_now(state, buffer_id).await
}

/// The same, for a caller that has already decided the answer is stale - a
/// stream going on or off air, or the channel somebody is looking at.
pub async fn refresh_stream_now(state: &AppState, buffer_id: &str) {
    let slug = match state.runtime.kick_channel(buffer_id) {
        Some(ch) => ch.slug,
        None => match state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("kick:")) {
            Some(b) => b.name,
            None => return,
        },
    };
    let Ok(http) = api::client() else { return };
    let account_id = state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default();
    let known = state.runtime.kick_stream(buffer_id).and_then(|s| s["following"].as_bool());
    match api::channel(&http, &slug).await {
        Ok(fresh) => {
            let following = following_now(state, &http, &account_id, &slug, known).await;
            let playback = playback_for(state, buffer_id, &http, &fresh).await;
            announce_stream(state, buffer_id, &fresh, following, playback.as_ref());
        }
        Err(e) => tracing::debug!("kick: refreshing {slug}: {e:#}"),
    }
}

/// One line that keeps being rewritten rather than repeated.
///
/// A poll or a prediction is one thing happening over a minute or two, not a
/// stream of events - so it gets one message that changes, the way an edited
/// message does, and the chat around it stays readable.
pub(super) fn live_line(state: &AppState, account_id: &str, slug: &str, msg_id: &str, what: &str, kind: &str) {
    let buffer_id = crate::model::buffer_id(account_id, slug);
    if state.runtime.update_message(state, &buffer_id, msg_id, what, &[], &[]) {
        return;
    }
    state.runtime.record_message(
        state, account_id, slug, "channel", slug, what, false, kind, None, Some(msg_id.to_string()),
        false, None, Vec::new(), Vec::new(), None,
    );
}
