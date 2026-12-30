//! Logging in to the forum and keeping the resulting session alive.
//!
//! Ported from sneedchat-rs's `auth/mod.rs` + `chat/session.rs`
//! (<https://gitgud.io/jcmoon/sneedchat-rs>), combined here since nobilis
//! keeps the session's cookies in the account itself rather than in the
//! reference's separate on-disk session-cache file.
//!
//! Two ways in are served here: the login form itself - username, password,
//! TOTP code, captcha and all - and the cookies a browser sign-in leaves
//! behind. An account added with a password logs itself back in whenever the
//! session runs out; one whose way in was the browser says so when that
//! session is gone (`SIGN_IN_AGAIN`).

use std::time::Duration;

use anyhow::{bail, Context, Result};
use hyper::Method;

use super::form;
use super::captcha;
use super::http::{CookieJar, HttpClient, Response};
use super::pow;
use super::totp;
#[cfg(test)]
use crate::net::tor::Transport;

/// Session cookie the forum issues. Clearing it forces a fresh one.
const SESSION_COOKIE: &str = "xf_session";
/// Identity cookie, which embeds our user ID.
const USER_COOKIE: &str = "xf_user";
/// Upper bound on chained gate challenges while authenticating.
const MAX_GATE_STEPS: usize = 8;
/// XenForo records how long the form was on screen and treats an instant
/// submission as automation. Pausing also keeps us far from any rate limit.
const FORM_DWELL: Duration = Duration::from_millis(1500);

/// What an account says when its forum session is gone and nothing here can
/// bring it back - the way in left is the browser sign-in, which is said
/// plainly because the site's own wording ("you did not complete the CAPTCHA
/// verification properly") reads like something the person did wrong.
pub const SIGN_IN_AGAIN: &str =
    "the forum session has run out - sign in again with \"Sign in with a browser\" on the account's page";

pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    /// Hand-written so the password can't reach a log through a stray `{:?}`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("username", &self.username).field("password", &"<redacted>").finish()
    }
}

/// How to answer a two-factor challenge. Unlike the reference CLI, there's
/// no interactive terminal to fall back to - a challenge this can't answer
/// is reported as an error rather than prompting (see the plan's "Open
/// Decisions": an interactive round-trip is a real feature to add later,
/// not something to fake here).
pub enum TwoFactor {
    /// Derive the code from a stored TOTP secret - no interaction needed.
    Totp(Vec<u8>),
    /// No secret configured; only usable if the account has no 2FA at all.
    None,
}

impl TwoFactor {
    /// From an account's stored secret, as pasted. A blank one is no secret
    /// at all rather than an invalid one.
    pub fn from_secret(secret: Option<&str>) -> Result<Self> {
        match secret.map(str::trim).filter(|s| !s.is_empty()) {
            Some(secret) => Ok(TwoFactor::Totp(totp::decode_secret(secret).context("the TOTP secret is not valid base32")?)),
            None => Ok(TwoFactor::None),
        }
    }

    async fn code(&self, provider: &str) -> Result<String> {
        match self {
            TwoFactor::Totp(secret) if provider == "totp" => {
                // A code about to roll over can expire in flight; wait for the
                // next window - on the runtime's clock, not by parking a worker.
                let left = totp::seconds_remaining();
                if left <= 2 {
                    tracing::info!("TOTP code expires in {left}s; waiting for the next window");
                    tokio::time::sleep(Duration::from_secs(left + 1)).await;
                }
                totp::generate_now(secret)
            }
            TwoFactor::Totp(_) => bail!(
                "the account asked for a {provider} code, but only a TOTP secret is configured - \
                 email/backup-code 2FA isn't supported yet"
            ),
            TwoFactor::None => bail!(
                "the account requires two-factor authentication but no TOTP secret is configured; \
                 add one when creating the account"
            ),
        }
    }
}

/// Cloneable so one authenticated session can be shared across a multi-room
/// account's per-room connection tasks (see backend/sneedchat/mod.rs) -
/// cheap, since `HttpClient`'s cookie jar is itself `Arc`-shared, so every
/// clone sees the same live cookies (a refresh from any one room's retry
/// loop benefits every other room's next attempt too).
#[derive(Clone)]
pub struct Session {
    pub http: HttpClient,
    base: String,
}

impl Session {
    #[cfg(test)]
    pub fn new(transport: Transport, base: String, user_agent: String) -> Self {
        Self { http: HttpClient::new(transport, CookieJar::for_site(&base), user_agent), base }
    }

    /// A session whose requests the web helper makes - the only kind the
    /// site's gate now admits (see net/webhelper.rs).
    pub fn via_browser(route: super::http::BrowserRoute, base: String) -> Self {
        Self { http: HttpClient::via_browser(route, CookieJar::for_site(&base), String::new()), base }
    }

    /// Whether the current session is authenticated, costing one request.
    pub async fn is_authenticated(&self) -> Result<bool> {
        let resp = self.fetch(&self.base).await?;
        Ok(logged_in_marker(&resp.body))
    }

    /// Log in if the session isn't already authenticated.
    pub async fn ensure_authenticated(&self, creds: &Credentials, two_factor: &TwoFactor) -> Result<()> {
        if self.is_authenticated().await? {
            return Ok(());
        }
        if creds.password.is_empty() {
            // An account whose way in was a browser sign-in: with the session
            // gone, the browser is the way in again - an empty password is
            // not, and posting it would only earn a refusal.
            bail!("{SIGN_IN_AGAIN}");
        }
        self.log_in(creds, two_factor).await
    }

    /// Fetch a page, solving the proof-of-work gate first if challenged.
    pub async fn fetch(&self, url: &str) -> Result<Response> {
        let resp = self.http.get(url).await?;
        if resp.status != pow::GATE_STATUS {
            return Ok(resp);
        }
        if self.http.browser_route().is_some() {
            // The gate's own script, run in a page of the helper's: the
            // clearance it leaves is good only on that network stack, which is
            // the one this session's requests already go out on.
            self.http.clear_gate_in_browser(url).await.context("getting past the site's gate")?;
        } else {
            pow::clear(&self.http, url, MAX_GATE_STEPS).await.context("solving the gate")?;
        }
        let resp = self.http.get(url).await?;
        if resp.status == pow::GATE_STATUS {
            bail!("the site's gate is still in the way after clearing it");
        }
        Ok(resp)
    }

    /// Drop the session cookie and obtain a new one, logging in again if the
    /// refreshed session comes back unauthenticated (the login itself
    /// expired, not just the session cookie).
    ///
    /// The old cookie is kept until a better one exists. Dropping it is the
    /// whole point - a chat connection downgraded to a guest is repaired by
    /// minting a fresh session from the remember-me cookie, and the forum
    /// page can say "signed in" while the chat disagrees - but dropping it
    /// with nothing to put back is how a working account becomes a locked-out
    /// one: the fallback is the login form, and a login form can be refused
    /// for reasons that have nothing to do with this account. So a failed
    /// re-login leaves the session exactly as good as it was, and the next
    /// attempt starts from there rather than from nothing.
    pub async fn refresh(&self, creds: &Credentials, two_factor: &TwoFactor) -> Result<()> {
        let previous = self.http.jar.get(SESSION_COOKIE);
        let put_back = || {
            if let Some(value) = &previous {
                self.http.jar.set(SESSION_COOKIE, value);
            }
        };

        self.http.jar.remove(SESSION_COOKIE);
        let resp = match self.fetch(&self.base).await {
            Ok(resp) => resp,
            Err(e) => {
                put_back();
                return Err(e);
            }
        };
        if !(200..400).contains(&resp.status) {
            put_back();
            bail!("session refresh got HTTP {}", resp.status);
        }
        if logged_in_marker(&resp.body) {
            return Ok(());
        }
        if creds.password.is_empty() {
            // Nothing to log in with: the browser sign-in is the way in.
            put_back();
            bail!("{SIGN_IN_AGAIN}");
        }

        tracing::info!("refreshed session is not authenticated; logging in again");
        match self.log_in(creds, two_factor).await {
            Ok(()) => Ok(()),
            Err(e) => {
                put_back();
                Err(e)
            }
        }
    }

    /// Our forum user ID, read from the `xf_user` cookie. XenForo formats
    /// it as `<user id>,<token>`, but the separator arrives percent-encoded
    /// (`1544%2CFzO…`) - read the leading digits directly rather than
    /// guessing at the delimiter.
    pub fn user_id(&self) -> Option<u32> {
        let raw = self.http.jar.get(USER_COOKIE)?;
        let digits: String = raw.trim().chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    }

    async fn log_in(&self, creds: &Credentials, two_factor: &TwoFactor) -> Result<()> {
        let login_url = format!("{}/login/", self.base);
        let page = self.fetch(&login_url).await?;
        if logged_in_marker(&page.body) {
            return Ok(());
        }

        let section = form::form_section(&page.body, "/login/login").context("could not find the login form; the site layout may have changed")?;
        let mut fields = form::inputs(section);

        form::set(&mut fields, "login", &creds.username);
        form::set(&mut fields, "password", &creds.password);
        // "Stay logged in" - without it the session is short and nobilis
        // would be logging in again constantly.
        form::set(&mut fields, "remember", "1");
        self.answer_captcha(&page.body, &mut fields).await?;

        tokio::time::sleep(FORM_DWELL).await;

        let resp = self.post(&format!("{}/login/login", self.base), &fields).await?;
        tracing::debug!(status = resp.status, location = ?redirect_target(&resp), "login POST {}/login/login", self.base);
        match outcome(&resp)? {
            Outcome::TwoFactor(location) => {
                let url = absolute(&self.base, &location)?;
                self.two_step(&url, two_factor).await
            }
            Outcome::Success => self.confirm().await,
            Outcome::Rejected(why) => bail!("login failed: {why}"),
        }
    }

    async fn two_step(&self, url: &str, two_factor: &TwoFactor) -> Result<()> {
        let page = self.fetch(url).await?;
        let provider = two_step_provider(&page.body)?;
        tracing::info!("two-factor challenge, provider {provider}");

        let code = two_factor.code(&provider).await.context("obtaining the two-factor code")?;
        let mut fields = two_step_fields(&page.body, &code)?;
        self.answer_captcha(&page.body, &mut fields).await?;

        let resp = self.post(&format!("{}/login/two-step", self.base), &fields).await?;
        match outcome(&resp)? {
            Outcome::Success => self.confirm().await,
            Outcome::TwoFactor(_) => bail!("two-factor step failed: the code was not accepted"),
            Outcome::Rejected(why) => bail!("two-factor step failed: {why}"),
        }
    }

    /// Fills in the captcha's answer, where the page asks for one.
    ///
    /// The field is added rather than filled: the widget's own hidden input is
    /// created by its JavaScript when it solves, so it is not in the HTML this
    /// reads and there is nothing here to overwrite. A page with no widget on
    /// it needs nothing, which is every form on the site bar this one.
    async fn answer_captcha(&self, page: &str, fields: &mut Vec<(String, String)>) -> Result<()> {
        let Some(widget) = captcha::widget(page) else {
            return Ok(());
        };
        let token = captcha::solve(&self.http, &self.base, &widget)
            .await
            .context("answering the sign-in captcha")?;
        form::set(fields, captcha::TOKEN_FIELD, token);
        Ok(())
    }

    /// Verify the session really is authenticated rather than trusting a
    /// redirect.
    async fn confirm(&self) -> Result<()> {
        if self.is_authenticated().await? {
            Ok(())
        } else {
            bail!("login appeared to succeed but the session is not authenticated")
        }
    }

    /// POST form fields, following only the redirects that preserve the
    /// method. 307/308 mean "resend this exact request elsewhere" - the
    /// proxy uses a 308 to move `http` requests to `https`, and not
    /// following it means the credentials never get delivered at all.
    /// Everything else is left unfollowed, since a 303 *is* the answer
    /// being read.
    async fn post(&self, url: &str, fields: &[(String, String)]) -> Result<Response> {
        let pairs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let body = super::http::encode_form(&pairs);

        let mut url = url.to_string();
        for _ in 0..3 {
            let resp = self.http.send_no_redirect(Method::POST, &url, Some(body.clone())).await?;
            if !matches!(resp.status, 307 | 308) {
                return Ok(resp);
            }
            let Some(location) = redirect_target(&resp) else { return Ok(resp) };
            let next = absolute(&url, &location)?;
            // What is being posted is the password.
            if !self.http.jar.belongs(&url::Url::parse(&next)?) {
                bail!("the site asked for the sign-in to be sent somewhere else, and it was not");
            }
            tracing::info!("re-posting to {next} after {} redirect", resp.status);
            url = next;
        }
        bail!("too many method-preserving redirects while posting to {url}")
    }
}

/// XenForo marks the `<html>` element of every page it renders, which is a
/// more reliable signal than a cookie's mere presence: a stale `xf_user`
/// looks identical to a live one from the client side.
fn logged_in_marker(html: &str) -> bool {
    html.contains("data-logged-in=\"true\"")
}

enum Outcome {
    Success,
    TwoFactor(String),
    Rejected(String),
}

/// Interpret a login or two-step response. Being strict matters here: an
/// overly permissive version might treat any 3xx as success, which would
/// silently accept the `http`-to-`https` upgrade redirect as a completed
/// login even though the credentials never reached XenForo.
fn outcome(resp: &Response) -> Result<Outcome> {
    let status = resp.status;
    let location = redirect_target(resp);

    // The web helper follows redirects, so a completed login comes back as the
    // page it landed on - the forum front, signed in - rather than the 303
    // that pointed there.
    if (200..300).contains(&status) && logged_in_marker(&resp.body) {
        return Ok(Outcome::Success);
    }

    let Some(location) = location else {
        return Ok(Outcome::Rejected(form_error(&resp.body).unwrap_or_else(|| format!("the server returned {status} without redirecting"))));
    };

    if location.contains("two-step") {
        return Ok(Outcome::TwoFactor(location));
    }
    if location.contains("/login") {
        return Ok(Outcome::Rejected(form_error(&resp.body).unwrap_or_else(|| format!("redirected back to {location}"))));
    }
    if (300..400).contains(&status) {
        return Ok(Outcome::Success);
    }
    Ok(Outcome::Rejected(format!("unexpected status {status}")))
}

/// Which second factor the server is asking for. Defaults to TOTP, which is
/// what the form uses when it doesn't say.
fn two_step_provider(html: &str) -> Result<String> {
    let section = form::form_section(html, "two-step").context("could not find the two-step form")?;
    Ok(form::inputs(section).into_iter().find(|(n, _)| n == "provider").map(|(_, v)| v).filter(|v| !v.is_empty()).unwrap_or_else(|| "totp".to_string()))
}

fn two_step_fields(html: &str, code: &str) -> Result<Vec<(String, String)>> {
    let section = form::form_section(html, "two-step").context("could not find the two-step form")?;
    let mut fields = form::inputs(section);
    form::set(&mut fields, "code", code.trim());
    // Trusting this client makes the server issue xf_tfa_trust and stop
    // asking on subsequent logins, so 2FA costs one prompt per machine
    // rather than one per login.
    form::set(&mut fields, "trust", "1");
    form::set(&mut fields, "remember", "1");
    Ok(fields)
}

fn redirect_target(resp: &Response) -> Option<String> {
    resp.headers.get(hyper::header::LOCATION).and_then(|v| v.to_str().ok()).map(str::to_string)
}

fn absolute(base: &str, location: &str) -> Result<String> {
    Ok(url::Url::parse(base)?.join(location)?.to_string())
}

/// Pull the human-readable error out of a re-rendered form, so a rejection
/// reports "incorrect password" rather than just "HTTP 200".
fn form_error(html: &str) -> Option<String> {
    for marker in ["blockMessage--error", "js-errorMessage", "formRow-explain--error"] {
        let Some(i) = html.find(marker) else { continue };
        let after = &html[i..];
        let Some(start) = after.find('>') else { continue };
        let Some(end) = after[start..].find('<') else { continue };
        let text = strip_tags(&after[start + 1..start + end]);
        if !text.is_empty() {
            return Some(text);
        }
    }
    None
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in s.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = (depth as i32 - 1).max(0) as u32,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_debug_print_the_password() {
        let c = Credentials { username: "Null Test Account".into(), password: "hunter2".into() };
        let rendered = format!("{c:?}");
        assert!(rendered.contains("Null Test Account"));
        assert!(!rendered.contains("hunter2"), "password leaked: {rendered}");
        assert!(rendered.contains("redacted"));
    }

    #[test]
    fn detects_the_logged_in_marker() {
        assert!(logged_in_marker(r#"<html id="XF" data-logged-in="true" data-xf="2.3">"#));
        assert!(!logged_in_marker(r#"<html id="XF" data-logged-in="false" data-xf="2.3">"#));
        assert!(!logged_in_marker("<html>"));
    }

    #[test]
    fn extracts_the_error_text_from_a_rejected_login() {
        let html = r#"<div class="blockMessage blockMessage--error">
            The requested user could not be found.</div>"#;
        assert_eq!(form_error(html).unwrap(), "The requested user could not be found.");
    }

    #[test]
    fn missing_error_block_yields_none() {
        assert!(form_error("<html><body>fine</body></html>").is_none());
    }

    #[test]
    fn strip_tags_flattens_markup_and_whitespace() {
        assert_eq!(strip_tags("a <b>bold</b>  word"), "a bold word");
        assert_eq!(strip_tags("  spaced   out  "), "spaced out");
    }

    const TWO_STEP_PAGE: &str = r#"
<form action="/login/two-step" method="post" class="block">
  <input type="hidden" name="_xfToken" value="1785255424,abcdef" />
  <input type="hidden" name="provider" value="totp" />
  <input type="hidden" name="remember" value="1" />
  <input type="hidden" name="_xfRedirect" value="https://example.onion/" />
  <input type="text" name="code" autocomplete="one-time-code" />
  <label><input type="checkbox" name="trust" value="1" /></label>
  <input type="submit" name="go" value="Confirm" />
</form>"#;

    #[test]
    fn two_step_submission_echoes_the_form_and_sets_our_fields() {
        let fields = two_step_fields(TWO_STEP_PAGE, "123456").unwrap();
        let get = |n: &str| fields.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str()).unwrap_or_default();

        assert_eq!(get("_xfToken"), "1785255424,abcdef");
        assert_eq!(get("_xfRedirect"), "https://example.onion/");
        assert_eq!(get("code"), "123456");
        assert_eq!(get("trust"), "1");
        assert_eq!(get("remember"), "1");
        assert!(!fields.iter().any(|(k, _)| k == "go"));
    }

    #[test]
    fn two_step_reads_the_provider_and_defaults_to_totp() {
        assert_eq!(two_step_provider(TWO_STEP_PAGE).unwrap(), "totp");
        let email = TWO_STEP_PAGE.replace(r#"name="provider" value="totp""#, r#"name="provider" value="email""#);
        assert_eq!(two_step_provider(&email).unwrap(), "email");
        let none = TWO_STEP_PAGE.replace(r#"<input type="hidden" name="provider" value="totp" />"#, "");
        assert_eq!(two_step_provider(&none).unwrap(), "totp");
        assert!(two_step_provider("<html><body>nope</body></html>").is_err());
    }

    #[test]
    fn a_checkbox_trust_field_is_set_even_though_it_starts_unchecked() {
        let section = form::form_section(TWO_STEP_PAGE, "two-step").unwrap();
        assert!(!form::inputs(section).iter().any(|(k, _)| k == "trust"));
        let fields = two_step_fields(TWO_STEP_PAGE, "000000").unwrap();
        assert!(fields.iter().any(|(k, v)| k == "trust" && v == "1"));
    }

    #[test]
    fn relative_redirects_resolve_against_the_base() {
        assert_eq!(absolute("https://h.onion", "/login/two-step?remember=1").unwrap(), "https://h.onion/login/two-step?remember=1");
    }

    #[tokio::test]
    async fn a_stored_totp_secret_still_errors_for_other_providers() {
        // An email or backup-code challenge cannot be answered from a TOTP
        // seed - the code path must error rather than produce a wrong code.
        let secret = totp::decode_secret("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap();
        let tfa = TwoFactor::Totp(secret);
        assert!(tfa.code("email").await.is_err());
        let code = tfa.code("totp").await.unwrap();
        assert_eq!(code.len(), 6);
    }
}
