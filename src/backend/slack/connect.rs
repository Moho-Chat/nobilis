//! An account's connection: the real-time websocket `rtm.connect` hands out, kept up with pings, made again when it
//! drops - with what was said meanwhile read back - and stopped, not retried, when Slack has ended the session (the same
//! token can never work again, and asking with it again and again is what gets a session flagged).
//!
//! `rtm.connect` answers a one-time address (`wss://wss-primary.slack.com/...`) that carries a ticket, not the token.
//! The connection says `hello` when it is ready; a ping (`{"type":"ping","id":n}`) goes every thirty seconds, answered by
//! a pong; a connection that has heard nothing for ninety is let go. Slack says `goodbye` before it moves a connection,
//! which is a reconnect, not an error.
//!
//! An account made from a Slack app's tokens connects through the app instead (Socket Mode): `apps.connections.open`, asked
//! with the app's own token, gives the address, and what happens comes in envelopes that are each acknowledged. It says
//! less - no typing, no presence, nothing of what was read on another app - because Slack tells apps less.

use super::api::{Api, ApiError, Session};
use super::world::World;
use super::{events, Handle};
use crate::accounts::SlackAccountConfig;
use crate::runtime::ConnState;
use crate::state::AppState;
use anyhow::{anyhow, Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message as Ws;

const RECONNECT_INITIAL_DELAY: Duration = Duration::from_secs(5);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(300);
const PING_EVERY: Duration = Duration::from_secs(30);
const SILENT_FOR: Duration = Duration::from_secs(90);
/// How many pings go between asking whether the session still is one (every ten minutes).
const SESSION_CHECK_PINGS: u64 = 20;
/// How many pings go between asking who is here, where Slack does not say (every three minutes).
const PRESENCE_PINGS: u64 = 6;

/// How a connection ended.
#[derive(Debug, PartialEq)]
pub enum Ending {
    /// Slack ended the session: sign in again.
    SignInAgain(String),
    /// The connection ended; try again after the usual wait (or at once, for a `goodbye`).
    Closed { at_once: bool },
}

/// Starts (or restarts) an account's connection.
pub fn spawn(state: AppState, config: SlackAccountConfig) {
    let account_id = config.account_id();
    crate::net::route::router().mark(&account_id, config.use_tor);
    state.runtime.begin_connection(&state, &account_id);
    let task = tokio::spawn({
        let account_id = account_id.clone();
        let state = state.clone();
        async move {
            run_with_retry(&state, &account_id).await;
            state.runtime.remove_task_handle(&account_id);
        }
    });
    state.runtime.insert_task_handle(&account_id, task.abort_handle());
}

async fn run_with_retry(state: &AppState, account_id: &str) {
    let mut delay = RECONNECT_INITIAL_DELAY;
    let mut world: Option<Arc<Mutex<World>>> = None;
    state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
    loop {
        // The account as it is now: removed while this slept, it is not reconnected.
        let Some(config) = state.accounts.get_slack(account_id) else { return };
        let detail = match run(state, &config, account_id, &mut world).await {
            Ok(Ending::SignInAgain(why)) => {
                if super::workspaces::no_longer_in(state, &config).await {
                    super::workspaces::take_away(state, account_id);
                    return;
                }
                tracing::info!("slack[{account_id}]: stopped: {why}");
                state.runtime.set_conn_state(state, account_id, ConnState::AuthFailed, Some(&format!("{why}. Sign in to Slack again from Accounts.")));
                return;
            }
            Ok(Ending::Closed { at_once: true }) => {
                state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Ok(Ending::Closed { at_once: false }) => "connection ended".to_string(),
            Err(e) => match e.downcast_ref::<ApiError>() {
                Some(ApiError::Unauthorized(why)) => {
                    if super::workspaces::no_longer_in(state, &config).await {
                        super::workspaces::take_away(state, account_id);
                        return;
                    }
                    let words = super::api::ended_words(why);
                    tracing::info!("slack[{account_id}]: stopped: {why}");
                    state.runtime.set_conn_state(state, account_id, ConnState::AuthFailed, Some(&format!("{words}. Sign in to Slack again from Accounts.")));
                    return;
                }
                _ => {
                    tracing::warn!("slack[{account_id}]: {e:#}");
                    format!("{e:#}")
                }
            },
        };
        state.runtime.set_conn_state(state, account_id, ConnState::Connecting, None);
        let wait = state.runtime.next_retry_delay(account_id, &mut delay, RECONNECT_INITIAL_DELAY, RECONNECT_MAX_DELAY);
        tracing::info!("slack[{account_id}]: not connected ({detail}); trying again in {}s", wait.as_secs());
        state.runtime.report_retry(state, account_id, &detail, wait);
        tokio::time::sleep(wait).await;
    }
}

/// Whether an address `rtm.connect` gave is one of Slack's websockets.
pub fn is_slack_socket(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| u.scheme() == "wss" && u.host_str().is_some_and(|h| h.ends_with(".slack.com") || h.ends_with(".slack-msgs.com")))
}

/// Where to connect: what `rtm.connect` answers, or for an app, what `apps.connections.open` answers the app's own token.
pub async fn address(api: &Api, account_id: &str, app_token: &str) -> Result<Value, ApiError> {
    if app_token.is_empty() {
        return api.call("rtm.connect", &[("batch_presence_aware", "1".into()), ("presence_sub", "true".into())]).await;
    }
    let app = Api::new(account_id, "https://slack.com", Session { token: app_token.to_string(), cookie: String::new() });
    app.call("apps.connections.open", &[]).await
}

/// What a Socket Mode frame holds: the event, and the acknowledgement Slack waits for (it sends again what it gets none for).
pub fn unwrap_envelope(frame: &Value) -> (Option<String>, Option<&Value>) {
    let ack = frame["envelope_id"].as_str().map(|id| json!({ "envelope_id": id }).to_string());
    let event = (frame["type"].as_str() == Some("events_api")).then(|| &frame["payload"]["event"]).filter(|e| e.is_object());
    (ack, event)
}

/// One go at being connected.
async fn run(state: &AppState, config: &SlackAccountConfig, account_id: &str, carried: &mut Option<Arc<Mutex<World>>>) -> Result<Ending> {
    // A routed account waits for its route: moho's Tor started, or the proxy's address read.
    let router = crate::net::route::router();
    if router.routed(account_id) {
        router.ready(|msg| state.runtime.report_progress(state, account_id, msg)).await.context("starting Tor or reaching the proxy")?;
    }
    let api = Arc::new(Api::new(account_id, &config.url, config.session()));
    // Who the session is, which also finds out whether it still is one.
    let who = api.call("auth.test", &[]).await.map_err(anyhow::Error::from)?;
    if let Some(url) = who["url"].as_str() {
        api.set_base(url);
    }
    let own_id = who["user_id"].as_str().ok_or_else(|| anyhow!("Slack did not say who this is"))?.to_string();
    let through_app = !config.app_token.is_empty();
    let connect = match address(&api, account_id, &config.app_token).await {
        // The app's token, not the person's: theirs was good a moment ago.
        Err(ApiError::Unauthorized(_)) if through_app => return Ok(Ending::SignInAgain("Slack does not accept the Slack app's own token (xapp-) any more".to_string())),
        other => other.map_err(anyhow::Error::from)?,
    };
    let address = connect["url"].as_str().ok_or_else(|| anyhow!("Slack gave no address to connect to"))?.to_string();
    if !is_slack_socket(&address) {
        return Err(anyhow!("Slack's address to connect to was not one of its own"));
    }
    let mut request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(address.as_str()).context("the websocket's address")?;
    if let Some(cookie) = api.session().cookie_header() {
        request.headers_mut().insert("Cookie", cookie.parse().context("the session's cookie")?);
    }
    request.headers_mut().insert("Origin", "https://app.slack.com".parse().expect("a fixed origin parses"));
    let (socket, _) = crate::net::route::websocket(account_id, request).await.context("connecting to the websocket")?;
    let (mut sink, mut stream) = socket.split();
    let (outgoing_tx, mut outgoing) = tokio::sync::mpsc::unbounded_channel::<String>();
    let resumed = carried.is_some();
    let world = carried.clone().unwrap_or_else(|| Arc::new(Mutex::new(World::default())));
    {
        let mut w = world.lock().unwrap_or_else(|e| e.into_inner());
        w.own_id = own_id.clone();
        if let Some(team) = super::world::parse_team(&connect["team"]) {
            if w.team.id.is_empty() {
                w.team = team;
            }
        }
    }
    let handle = Handle { account_id: account_id.to_string(), api: api.clone(), world: world.clone(), socket: outgoing_tx };
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut heard = Instant::now();
    let mut pings: u64 = 0;
    let mut next_id: u64 = 1;
    let ending = loop {
        tokio::select! {
            frame = stream.next() => {
                let Some(frame) = frame else { break Ending::Closed { at_once: false } };
                let frame = frame.context("reading the websocket")?;
                heard = Instant::now();
                let text = match frame {
                    Ws::Text(t) => t.to_string(),
                    Ws::Close(_) => break Ending::Closed { at_once: false },
                    _ => continue,
                };
                let Ok(mut event) = serde_json::from_str::<Value>(&text) else { continue };
                if through_app {
                    let (ack, inner) = unwrap_envelope(&event);
                    let inner = inner.cloned();
                    if let Some(ack) = ack {
                        sink.send(Ws::text(ack)).await.context("acknowledging an event")?;
                    }
                    if let Some(inner) = inner {
                        event = inner;
                    }
                }
                match event["type"].as_str() {
                    Some("hello") => {
                        // Everything is read again, and on a reconnect what was said meanwhile is caught up.
                        events::load(state, &handle, resumed).await;
                        *carried = Some(world.clone());
                        state.runtime.set_slack_handle(account_id, handle.clone());
                        state.runtime.set_conn_state(state, account_id, ConnState::Connected, None);
                        super::people::subscribe_presence(state, &handle);
                        super::people::fill_open(state, &handle);
                        super::people::here(state, &handle);
                        super::workspaces::keep_up(state, account_id);
                        tracing::info!("slack[{account_id}]: connected{}", if resumed { " again" } else { "" });
                    }
                    // Socket Mode's own: the connection is about to be moved, or the app's was switched off.
                    Some("disconnect") if through_app => {
                        if event["reason"].as_str() == Some("link_disabled") {
                            break Ending::SignInAgain("Socket Mode was switched off in the Slack app".to_string());
                        }
                        break Ending::Closed { at_once: true };
                    }
                    Some("goodbye") => break Ending::Closed { at_once: true },
                    Some("error") => {
                        let code = event["error"]["code"].as_i64().unwrap_or(0);
                        tracing::info!("slack[{account_id}]: the websocket said error {code}");
                        if code == 1 {
                            break Ending::Closed { at_once: false };
                        }
                    }
                    Some("pong") | None => {}
                    Some(_) => {
                        if events::handle(state, &handle, &event) == events::Outcome::SignedOut {
                            break Ending::SignInAgain("Slack has signed this session out".to_string());
                        }
                    }
                }
            }
            line = outgoing.recv() => {
                match line {
                    // Typing and presence go over a person's connection, not an app's.
                    Some(_) if through_app => {}
                    Some(line) => {
                        // Every message to the websocket is numbered by this connection.
                        let mut v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                        v["id"] = json!(next_id);
                        next_id += 1;
                        sink.send(Ws::text(v.to_string())).await.context("writing to the websocket")?;
                    }
                    None => break Ending::Closed { at_once: false },
                }
            }
            _ = ping.tick() => {
                if heard.elapsed() > SILENT_FOR {
                    break Ending::Closed { at_once: false };
                }
                pings += 1;
                if api.halted() || (pings.is_multiple_of(SESSION_CHECK_PINGS) && matches!(api.call("auth.test", &[]).await, Err(ApiError::Unauthorized(_)))) {
                    break Ending::SignInAgain("Slack has ended this session".to_string());
                }
                if through_app && pings.is_multiple_of(PRESENCE_PINGS) {
                    super::people::subscribe_presence(state, &handle);
                }
                super::people::here(state, &handle);
                super::workspaces::keep_up(state, account_id);
                let ping = if through_app { Ws::Ping(Default::default()) } else { Ws::text(json!({ "id": next_id, "type": "ping" }).to_string()) };
                sink.send(ping).await.context("pinging")?;
                next_id += 1;
            }
        }
    };
    state.runtime.clear_slack_handle(account_id);
    let _ = sink.close().await;
    // A session found ended is checked once more by asking who it is: a websocket that closed is not proof.
    if matches!(ending, Ending::Closed { .. }) && api.call("auth.test", &[]).await.is_err() && api.halted() {
        return Ok(Ending::SignInAgain("Slack has ended this session".to_string()));
    }
    Ok(ending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_apps_events_come_in_envelopes_that_are_acknowledged() {
        let frame = json!({ "type": "events_api", "envelope_id": "e1", "payload": { "event": { "type": "message", "text": "hi" } } });
        let (ack, event) = unwrap_envelope(&frame);
        assert_eq!(ack.as_deref(), Some(r#"{"envelope_id":"e1"}"#));
        assert_eq!(event.unwrap()["text"], "hi");
        assert_eq!(unwrap_envelope(&json!({ "type": "hello", "num_connections": 1 })), (None, None));
        // A button pressed in the app: acknowledged, and nothing of moho's.
        assert!(unwrap_envelope(&json!({ "type": "interactive", "envelope_id": "e2", "payload": {} })).1.is_none());
    }

    #[test]
    fn only_slacks_own_websocket_is_connected_to() {
        assert!(is_slack_socket("wss://wss-primary.slack.com/websocket/abc"));
        assert!(is_slack_socket("wss://wss-backup.slack.com/link/?ticket=x"));
        assert!(!is_slack_socket("ws://wss-primary.slack.com/websocket/abc"));
        assert!(!is_slack_socket("wss://evil.example/slack.com"));
    }
}
