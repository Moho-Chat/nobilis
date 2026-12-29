//! The Web API client: one per account, with the account's token, its `d` cookie where it has one, and its route.
//!
//! Every method is a POST of a form to `https://<workspace>.slack.com/api/<method>`, as Slack's own web app makes them.
//! The token is a field of that form - never part of an address, so it is in no log line and no proxy's list of URLs -
//! and a browser session's token (`xoxc-`) is only good beside the browser's `d` cookie, which goes as a header.
//!
//! Slack answers 200 with `{"ok": false, "error": "..."}` for a refusal, and 429 with `Retry-After` (seconds) when a
//! method's tier has been used up. A 429 is waited out and the request made again; it is never taken as an answer. The
//! refusals that mean the session is over (`invalid_auth`, `token_revoked`, `account_inactive`...) halt the client:
//! nothing more is sent with that token, so a revoked session is never asked again and again.

use crate::net::body::Bounded as _;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The longest a rate limit is waited out in one go before the request is given up.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// How many times a request is tried again after being told to wait.
const RETRIES: usize = 3;

/// Why a request did not give an answer.
#[derive(Debug)]
pub enum ApiError {
    /// The session is over (Slack's word for why): nothing more is sent with it.
    Unauthorized(String),
    /// Slack said no, with its own word for why.
    Refused { error: String, needed: String },
    /// The request never got an answer.
    Network(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Unauthorized(why) => write!(f, "{}", ended_words(why)),
            ApiError::Refused { error, needed } => write!(f, "{}", words(error, needed)),
            ApiError::Network(e) => write!(f, "could not reach Slack: {e}"),
        }
    }
}

impl std::error::Error for ApiError {}

/// The refusals that mean the token can never work again.
pub fn ends_session(error: &str) -> bool {
    matches!(error, "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" | "user_removed_from_team" | "team_disabled" | "org_login_required" | "two_factor_setup_required" | "enterprise_is_restricted")
}

/// Slack's word for a refusal. To a browser's session it says the same of one signed out and of one whose person an admin
/// took out of the workspace, and tells them apart beside it.
fn refusal(answer: &Value) -> String {
    if answer["context"].as_str().is_some_and(|c| c.contains("deactivated")) {
        return "account_inactive".to_string();
    }
    answer["error"].as_str().unwrap_or("").to_string()
}

/// Why the session ended, said so a person knows what to do.
pub fn ended_words(error: &str) -> String {
    match error {
        "token_revoked" | "token_expired" => "Slack has signed this session out".to_string(),
        "account_inactive" | "user_removed_from_team" => "This Slack account has been deactivated or removed from the workspace".to_string(),
        "team_disabled" => "This Slack workspace has been disabled".to_string(),
        "org_login_required" => "This workspace now signs in through its organisation".to_string(),
        "two_factor_setup_required" => "This workspace requires two-factor authentication to be set up first, in Slack".to_string(),
        _ => "Slack no longer accepts this session".to_string(),
    }
}

/// Slack's refusals, said so a person can act on them; the rest are its own word, which is at least searchable.
pub fn words(error: &str, needed: &str) -> String {
    match error {
        "channel_not_found" => "Slack says that conversation is not there, or this account cannot see it".to_string(),
        "not_in_channel" => "You are not in that channel".to_string(),
        "is_archived" => "That channel is archived".to_string(),
        "restricted_action" | "restricted_action_read_only_channel" => "This workspace does not let you do that here".to_string(),
        "msg_too_long" => "That message is too long for Slack".to_string(),
        "no_text" => "There is nothing to send".to_string(),
        "cant_update_message" | "edit_window_closed" => "Slack does not let you edit that message".to_string(),
        "cant_delete_message" | "compliance_exports_prevent_deletion" => "Slack does not let you delete that message".to_string(),
        "message_not_found" => "Slack says that message is not there any more".to_string(),
        "already_reacted" => "You have already reacted with that".to_string(),
        "no_reaction" => "You had not reacted with that".to_string(),
        "invalid_name" => "Slack does not know that emoji".to_string(),
        "too_many_reactions" => "That message has as many reactions as Slack allows".to_string(),
        "missing_scope" => format!("This token is not allowed to do that (it needs the {} scope)", if needed.is_empty() { "right" } else { needed }),
        "not_allowed_token_type" => "Slack does not accept this kind of token for that".to_string(),
        "ratelimited" => "Slack says too many requests were made. Wait a moment".to_string(),
        "user_not_found" | "users_not_found" => "Slack does not know that person".to_string(),
        "name_taken" => "A channel already has that name".to_string(),
        "invalid_name_specials" | "invalid_name_punctuation" | "invalid_name_maxlength" | "invalid_name_required" => "Slack does not take that as a channel's name (lowercase letters, numbers, - and _; at most 80)".to_string(),
        "cant_invite_self" => "You cannot invite yourself".to_string(),
        "cant_kick_self" => "Leave the channel instead".to_string(),
        "cant_leave_general" => "Nobody can leave the workspace's general channel".to_string(),
        "method_deprecated" | "unknown_method" => "Slack no longer offers that".to_string(),
        "paid_only" | "paid_teams_only" => "That is only on Slack's paid plans".to_string(),
        "inviter_email_not_verified" | "accepter_email_not_verified" => "Slack wants your email verified first. Open the invitation in Slack itself and choose to verify it".to_string(),
        "" => "Slack refused that".to_string(),
        other => format!("Slack refused that ({other})"),
    }
}

/// What a failure to reach Slack says: the request's own words, and - since a refused certificate is the failure a
/// person can act on - that in plain words.
pub fn network_words(e: &reqwest::Error) -> String {
    let mut causes = Vec::new();
    let mut source: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = source {
        causes.push(s.to_string());
        source = s.source();
    }
    let all = causes.join(": ");
    if all.contains("certificate") || all.contains("UnknownIssuer") || all.contains("NotValidForName") {
        return format!("Slack's certificate is not trusted ({}). moho accepts only certificates the system trusts", causes.last().cloned().unwrap_or_default());
    }
    match causes.last() {
        Some(cause) => format!("{e} ({cause})"),
        None => e.to_string(),
    }
}

/// The session's secrets: the token, and the browser's `d` (and `d-s`) cookie a browser session needs beside it.
#[derive(Clone, Default)]
pub struct Session {
    pub token: String,
    pub cookie: String,
}

impl Session {
    /// The `Cookie` header: the `d` cookie as Slack's page set it (already encoded), never anything else.
    pub fn cookie_header(&self) -> Option<String> {
        let c = self.cookie.trim();
        if c.is_empty() {
            return None;
        }
        // Either just the value of `d`, or `d=...; d-s=...` as the window read it.
        Some(if c.contains('=') { c.to_string() } else { format!("d={c}") })
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the secrets themselves, even in a debug print.
        write!(f, "Session {{ token: {}, cookie: {} }}", redact(&self.token), if self.cookie.is_empty() { "none" } else { "[redacted]" })
    }
}

/// A token as a log line may show it: its kind, never its value.
pub fn redact(token: &str) -> String {
    match token.get(..5) {
        Some(kind) if kind.starts_with("xox") => format!("{kind}[redacted]"),
        _ if token.is_empty() => "none".to_string(),
        _ => "[redacted]".to_string(),
    }
}

pub struct Api {
    http: reqwest::Client,
    /// `https://<workspace>.slack.com`, or `https://slack.com` before the workspace is known.
    base: Mutex<String>,
    session: Session,
    /// When a method may next be asked, after Slack said to wait.
    held: Mutex<std::collections::HashMap<String, Instant>>,
    halted: AtomicBool,
}

impl Api {
    /// A client for a workspace. `key` names the route (the account's id, or a sign-in's pending key).
    pub fn new(key: &str, base: &str, session: Session) -> Self {
        let router = crate::net::route::router();
        let http = router.client_if("slack", router.routed(key), |b| b.user_agent(concat!("moho/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(60)));
        Self { http, base: Mutex::new(normalize_base(base)), session, held: Mutex::new(Default::default()), halted: AtomicBool::new(false) }
    }

    /// The workspace's address.
    pub fn base(&self) -> String {
        self.base.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Learns the workspace's own address (from `auth.test`'s `url`).
    pub fn set_base(&self, base: &str) {
        *self.base.lock().unwrap_or_else(|e| e.into_inner()) = normalize_base(base);
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Whether the session was refused.
    pub fn halted(&self) -> bool {
        self.halted.load(Ordering::Relaxed)
    }

    /// Calls a method with its arguments, and answers Slack's reply when it says `ok`.
    pub async fn call(&self, method: &str, args: &[(&str, String)]) -> Result<Value, ApiError> {
        for attempt in 0..=RETRIES {
            if self.halted() {
                return Err(ApiError::Unauthorized("invalid_auth".into()));
            }
            self.pace(method).await;
            // An app's own token is taken only in the header.
            let header = self.session.token.starts_with("xapp-");
            let mut form: Vec<(&str, &str)> = if header { Vec::new() } else { vec![("token", self.session.token.as_str())] };
            form.extend(args.iter().map(|(k, v)| (*k, v.as_str())));
            let mut request = self.http.post(format!("{}/api/{method}", self.base())).form(&form);
            if header {
                request = request.bearer_auth(&self.session.token);
            }
            if let Some(cookie) = self.session.cookie_header() {
                request = request.header(reqwest::header::COOKIE, cookie);
            }
            let response = request.send().await.map_err(|e| ApiError::Network(network_words(&e)))?;
            let status = response.status().as_u16();
            let retry = retry_after(response.headers());
            let text = response.read_text().await.map_err(|e| ApiError::Network(e.to_string()))?;
            let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if status == 429 || json["error"].as_str() == Some("ratelimited") {
                let wait = retry.unwrap_or(Duration::from_secs(1)).min(LONGEST_WAIT);
                tracing::info!("slack: told to wait {} s on {method}", wait.as_secs());
                self.hold(method, wait);
                if attempt == RETRIES {
                    return Err(ApiError::Refused { error: "ratelimited".into(), needed: String::new() });
                }
                continue;
            }
            if json["ok"].as_bool() == Some(true) {
                return Ok(json);
            }
            if status >= 500 || json.is_null() {
                if attempt < RETRIES && status >= 500 {
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                    continue;
                }
                return Err(ApiError::Network(format!("{method} answered {status}")));
            }
            let error = refusal(&json);
            if ends_session(&error) {
                self.halted.store(true, Ordering::Relaxed);
                return Err(ApiError::Unauthorized(error));
            }
            return Err(ApiError::Refused { error, needed: json["needed"].as_str().unwrap_or("").to_string() });
        }
        Err(ApiError::Network("gave up waiting".into()))
    }

    /// Calls a method that takes a file (`users.setPhoto`), as a multipart form with the token beside it.
    pub async fn call_with_file(&self, method: &str, args: &[(&str, String)], field: &str, name: &str, bytes: Vec<u8>) -> Result<Value, ApiError> {
        if self.halted() {
            return Err(ApiError::Unauthorized("invalid_auth".into()));
        }
        let part = reqwest::multipart::Part::bytes(bytes).file_name(name.to_string());
        let mut form = reqwest::multipart::Form::new().text("token", self.session.token.clone()).part(field.to_string(), part);
        for (k, v) in args {
            form = form.text(k.to_string(), v.clone());
        }
        let mut request = self.http.post(format!("{}/api/{method}", self.base())).multipart(form);
        if let Some(cookie) = self.session.cookie_header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().await.map_err(|e| ApiError::Network(network_words(&e)))?;
        let json: Value = response.read_json().await.unwrap_or(Value::Null);
        if json["ok"].as_bool() == Some(true) {
            return Ok(json);
        }
        let error = refusal(&json);
        if ends_session(&error) {
            self.halted.store(true, Ordering::Relaxed);
            return Err(ApiError::Unauthorized(error));
        }
        Err(ApiError::Refused { error, needed: json["needed"].as_str().unwrap_or("").to_string() })
    }

    /// Calls a paged method (`response_metadata.next_cursor`) to its end, or to `most` items under `key`.
    pub async fn paged(&self, method: &str, args: &[(&str, String)], key: &str, most: usize) -> Result<Vec<Value>, ApiError> {
        let mut out = Vec::new();
        let mut cursor = String::new();
        loop {
            let mut with: Vec<(&str, String)> = args.to_vec();
            if !cursor.is_empty() {
                with.push(("cursor", cursor.clone()));
            }
            let page = self.call(method, &with).await?;
            out.extend(page[key].as_array().cloned().unwrap_or_default());
            cursor = page["response_metadata"]["next_cursor"].as_str().unwrap_or("").to_string();
            if cursor.is_empty() || out.len() >= most {
                return Ok(out);
            }
        }
    }

    /// Waits until a method Slack said to wait on may be asked again.
    async fn pace(&self, method: &str) {
        let until = self.held.lock().unwrap_or_else(|e| e.into_inner()).get(method).copied();
        if let Some(until) = until {
            let now = Instant::now();
            if until > now {
                tokio::time::sleep((until - now).min(LONGEST_WAIT)).await;
            }
        }
    }

    fn hold(&self, method: &str, wait: Duration) {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(method.to_string(), Instant::now() + wait + Duration::from_millis(100));
    }

    /// Saves a file the workspace keeps (`url_private`, a thumbnail) to `to`, with the session: Slack serves none of
    /// them to a stranger. Only Slack's own hosts are asked, so a message cannot send the session elsewhere.
    pub async fn save(&self, url: &str, to: &std::path::Path) -> Result<(), ApiError> {
        let (response, content_type) = self.fetch(url).await?;
        // A session Slack does not take is answered with its sign-in page rather than the file.
        if content_type.as_deref().is_some_and(|t| t.starts_with("text/html")) {
            return Err(ApiError::Network("Slack answered with a web page, not the file".into()));
        }
        response.read_to_file(to, crate::media_cache::limit_for(to)).await.map_err(|e| ApiError::Network(e.to_string()))?;
        Ok(())
    }

    /// A canvas's content, which is itself HTML: told from a sign-in page by the block Slack puts every canvas in.
    pub async fn canvas(&self, url: &str) -> Result<String, ApiError> {
        let (response, _) = self.fetch(url).await?;
        let html = response.read_text().await.map_err(|e| ApiError::Network(e.to_string()))?;
        if !is_canvas(&html) {
            return Err(ApiError::Network("Slack answered with a web page, not the canvas".into()));
        }
        Ok(html)
    }

    async fn fetch(&self, url: &str) -> Result<(reqwest::Response, Option<String>), ApiError> {
        if self.halted() {
            return Err(ApiError::Unauthorized("invalid_auth".into()));
        }
        if !is_slack_file_host(url) {
            return Err(ApiError::Refused { error: "not_a_slack_file".into(), needed: String::new() });
        }
        let mut request = self.http.get(url).bearer_auth(&self.session.token);
        if let Some(cookie) = self.session.cookie_header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = crate::net::body::begin(request).await.map_err(|e| ApiError::Network(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ApiError::Network(format!("the file answered {}", status.as_u16())));
        }
        let content_type = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        Ok((response, content_type))
    }

    /// Sends a file's bytes to the address `files.getUploadURLExternal` gave (the upload's own, which carries no token).
    pub async fn put_upload(&self, url: &str, name: &str, bytes: Vec<u8>) -> Result<(), ApiError> {
        if !url.starts_with("https://") {
            return Err(ApiError::Refused { error: "bad_upload_url".into(), needed: String::new() });
        }
        let part = reqwest::multipart::Part::bytes(bytes).file_name(name.to_string());
        let form = reqwest::multipart::Form::new().part("file", part);
        let mut request = self.http.post(url).multipart(form);
        if let Some(cookie) = self.session.cookie_header() {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        let response = request.send().await.map_err(|e| ApiError::Network(network_words(&e)))?;
        if !response.status().is_success() {
            return Err(ApiError::Network(format!("the upload answered {}", response.status().as_u16())));
        }
        Ok(())
    }
}

/// Whether a page is a canvas's content (Slack wraps each in this block) rather than some other page of Slack's.
pub fn is_canvas(html: &str) -> bool {
    html.trim_start().starts_with("<div class=\"quip-canvas-content\"")
}

/// `Retry-After`, in seconds.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers.get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok()).map(Duration::from_secs)
}

/// A workspace's address with nothing after its host (`https://acme.slack.com`).
pub fn normalize_base(base: &str) -> String {
    let text = base.trim().trim_end_matches('/');
    let with_scheme = if text.contains("://") { text.to_string() } else { format!("https://{text}") };
    match url::Url::parse(&with_scheme) {
        Ok(u) if u.host_str().is_some() => format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), u.port().map(|p| format!(":{p}")).unwrap_or_default()),
        _ => "https://slack.com".to_string(),
    }
}

/// Whether an address is one of Slack's file hosts, which are the only ones the session is shown to.
pub fn is_slack_file_host(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if u.scheme() != "https" {
        return false;
    }
    let host = u.host_str().unwrap_or("");
    host == "files.slack.com" || host.ends_with(".slack.com") || host == "slack.com" || host == "files-edge.slack.com" || host.ends_with(".slack-edge.com")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn being_taken_out_of_a_workspace_is_told_from_being_signed_out() {
        assert_eq!(refusal(&serde_json::json!({ "ok": false, "error": "invalid_auth", "context": "admin_deactivated_account" })), "account_inactive");
        assert_eq!(refusal(&serde_json::json!({ "ok": false, "error": "invalid_auth" })), "invalid_auth");
    }

    #[test]
    fn a_session_that_has_ended_is_told_from_a_refusal() {
        for e in ["invalid_auth", "not_authed", "token_revoked", "account_inactive"] {
            assert!(ends_session(e), "{e}");
        }
        assert!(!ends_session("channel_not_found"));
        assert!(!ends_session("ratelimited"));
        assert!(ended_words("token_revoked").contains("signed this session out"));
        assert!(words("missing_scope", "chat:write").contains("chat:write"));
        assert_eq!(words("something_new", ""), "Slack refused that (something_new)");
    }

    #[test]
    fn secrets_are_never_printed() {
        let s = Session { token: "xoxc-1234-5678-abcdef".into(), cookie: "xoxd-secret".into() };
        let printed = format!("{s:?}");
        assert!(!printed.contains("1234") && !printed.contains("secret"), "{printed}");
        assert!(printed.contains("xoxc-[redacted]"));
        assert_eq!(s.cookie_header().as_deref(), Some("d=xoxd-secret"));
        let both = Session { token: "xoxc-1".into(), cookie: "d=xoxd-a; d-s=123".into() };
        assert_eq!(both.cookie_header().as_deref(), Some("d=xoxd-a; d-s=123"));
        assert_eq!(Session { token: "xoxp-1".into(), cookie: String::new() }.cookie_header(), None);
    }

    #[test]
    fn a_canvas_is_told_from_a_sign_in_page() {
        assert!(is_canvas("<div class=\"quip-canvas-content\"><h1>Plan</h1></div>"));
        assert!(!is_canvas("<!DOCTYPE html><html><title>Sign in | Slack</title></html>"));
    }

    #[test]
    fn a_workspace_address_is_its_host() {
        assert_eq!(normalize_base("https://acme.slack.com/"), "https://acme.slack.com");
        assert_eq!(normalize_base("acme.slack.com"), "https://acme.slack.com");
        assert_eq!(normalize_base("https://acme.slack.com/client/T1/C1"), "https://acme.slack.com");
        assert_eq!(normalize_base("http://127.0.0.1:9000"), "http://127.0.0.1:9000");
    }

    #[test]
    fn the_session_is_shown_only_to_slacks_file_hosts() {
        assert!(is_slack_file_host("https://files.slack.com/files-pri/T1-F1/a.png"));
        assert!(is_slack_file_host("https://acme.slack.com/files-pri/T1-F1/a.png"));
        assert!(!is_slack_file_host("https://evil.example/slack.com/a.png"));
        assert!(!is_slack_file_host("https://slack.com.evil.example/a.png"));
        assert!(!is_slack_file_host("http://files.slack.com/a.png"));
    }

    /// A made-up Slack that answers every request with this status, headers and body, and counts the requests.
    async fn serving(status: u16, extra: &'static str, body: &'static str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>, std::sync::Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let (c, s) = (count.clone(), seen.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let (c, s) = (c.clone(), s.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    s.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let first = c.fetch_add(1, Ordering::SeqCst) == 0;
                    // The first answer is the one given; after it, every request is answered ok.
                    let (status, extra, body) = if first { (status, extra, body) } else { (200, "", r#"{"ok":true,"after":1}"#) };
                    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n", body.len());
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(body.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (address, count, seen)
    }

    #[tokio::test]
    async fn a_rate_limit_is_waited_out_and_the_request_made_again() {
        let (server, count, _) = serving(429, "Retry-After: 1\r\n", r#"{"ok":false,"error":"ratelimited"}"#).await;
        let api = Api::new("slack:test-429", &server, Session { token: "xoxp-t".into(), cookie: String::new() });
        let started = Instant::now();
        let got = api.call("conversations.history", &[("channel", "C1".into())]).await.unwrap();
        assert_eq!(got["after"], 1, "the answer after the wait is the one returned");
        assert!(started.elapsed() >= Duration::from_secs(1), "Retry-After was kept to");
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_revoked_session_halts_the_client_and_the_token_is_never_in_the_address() {
        let (server, count, seen) = serving(200, "", r#"{"ok":false,"error":"token_revoked"}"#).await;
        let api = Api::new("slack:test-revoked", &server, Session { token: "xoxc-secret-token".into(), cookie: "xoxd-cookie".into() });
        assert!(matches!(api.call("auth.test", &[]).await, Err(ApiError::Unauthorized(e)) if e == "token_revoked"));
        assert!(api.halted());
        // Nothing more goes out with it.
        assert!(api.call("auth.test", &[]).await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let request = seen.lock().unwrap()[0].clone();
        let first_line = request.lines().next().unwrap_or("");
        assert!(first_line.starts_with("POST /api/auth.test ") && !first_line.contains("xox"), "{first_line}");
        assert!(request.contains("token=xoxc-secret-token"), "the token goes in the form");
        assert!(request.to_lowercase().contains("cookie: d=xoxd-cookie"));
    }

    /// On the network (badssl.com), so not run by default: `cargo test -- --ignored slack::api`.
    #[tokio::test]
    #[ignore]
    async fn a_certificate_the_system_does_not_trust_is_refused() {
        for host in ["https://self-signed.badssl.com", "https://expired.badssl.com", "https://wrong.host.badssl.com"] {
            let api = Api::new("slack:test-tls", host, Session { token: "xoxp-t".into(), cookie: String::new() });
            match api.call("auth.test", &[]).await {
                Err(ApiError::Network(words)) => assert!(words.contains("certificate"), "{host}: {words}"),
                other => panic!("{host}: expected the certificate refused, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_refusal_is_said_and_does_not_halt() {
        let (server, _, _) = serving(200, "", r#"{"ok":false,"error":"channel_not_found"}"#).await;
        let api = Api::new("slack:test-refused", &server, Session { token: "xoxp-t".into(), cookie: String::new() });
        match api.call("conversations.info", &[]).await {
            Err(ApiError::Refused { error, .. }) => assert_eq!(error, "channel_not_found"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(!api.halted());
    }
}
