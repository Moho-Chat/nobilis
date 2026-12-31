//! Keeping a forum session alive.
//!
//! Ported from sneedchat-rs's `auth/mod.rs` + `chat/session.rs`
//! (<https://gitgud.io/jcmoon/sneedchat-rs>), combined here since nobilis
//! keeps the session's cookies in the account itself rather than in the
//! reference's separate on-disk session-cache file.
//!
//! There is one way in: the cookies a browser sign-in leaves behind. The
//! daemon takes no password - when the session is gone the account says so
//! (`SIGN_IN_AGAIN`).

use anyhow::{bail, Context, Result};

use super::http::{CookieJar, HttpClient, Response, GATE_STATUS};

/// Session cookie the forum issues. Clearing it forces a fresh one.
const SESSION_COOKIE: &str = "xf_session";
/// The chat's page on the forum.
pub(super) const CHAT_PAGE: &str = "/ephyra-chat/";
/// Identity cookie, which embeds our user ID.
const USER_COOKIE: &str = "xf_user";
/// What an account says when its forum session is gone and nothing here can
/// bring it back - the way in left is the browser sign-in, which is said
/// plainly because the site's own wording ("you did not complete the CAPTCHA
/// verification properly") reads like something the person did wrong.
pub const SIGN_IN_AGAIN: &str =
    "the forum session has run out - sign in again with \"Sign in with a browser\" on the account's page";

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

    /// Fails with [`SIGN_IN_AGAIN`] unless the session is signed in.
    pub async fn ensure_authenticated(&self) -> Result<()> {
        if self.is_authenticated().await? {
            return Ok(());
        }
        bail!("{SIGN_IN_AGAIN}")
    }

    /// Whether this session is signed in, asked of the chat's own page, and
    /// that page where it is: connecting reads the same page next, so one
    /// request does for both. `None` where only the forum's front page could
    /// say - the chat's was not to be had - and it says yes.
    pub async fn open_chat_page(&self) -> Result<Option<Response>> {
        let page = self.fetch(&format!("{}{CHAT_PAGE}", self.base)).await?;
        if logged_in_marker(&page.body) {
            return Ok(Some(page));
        }
        self.ensure_authenticated().await?;
        Ok(None)
    }

    /// Fetch a page, letting the site's gate run in the browser first if
    /// challenged.
    pub async fn fetch(&self, url: &str) -> Result<Response> {
        let resp = self.http.get(url).await?;
        if resp.status != GATE_STATUS {
            return Ok(resp);
        }
        // The gate's own script, run in a page of the helper's: the clearance
        // it leaves is good only on that network stack, which is the one this
        // session's requests already go out on.
        let started = std::time::Instant::now();
        self.http.clear_gate_in_browser(url).await.context("getting past the site's gate")?;
        tracing::info!("sneedchat: the site's gate took {} ms", started.elapsed().as_millis());
        let resp = self.http.get(url).await?;
        if resp.status == GATE_STATUS {
            bail!("the site's gate is still in the way after clearing it");
        }
        Ok(resp)
    }

    /// Drop the session cookie and obtain a new one from the remember-me
    /// cookie.
    ///
    /// The old cookie is kept until a better one exists. Dropping it is the
    /// whole point - a chat connection downgraded to a guest is repaired by
    /// minting a fresh session, and the forum page can say "signed in" while
    /// the chat disagrees - but a failed attempt leaves the session exactly
    /// as good as it was, and the next one starts from there.
    pub async fn refresh(&self) -> Result<()> {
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
        put_back();
        bail!("{SIGN_IN_AGAIN}")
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
}

/// XenForo marks the `<html>` element of every page it renders, which is a
/// more reliable signal than a cookie's mere presence: a stale `xf_user`
/// looks identical to a live one from the client side.
fn logged_in_marker(html: &str) -> bool {
    html.contains("data-logged-in=\"true\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_logged_in_marker() {
        assert!(logged_in_marker(r#"<html id="XF" data-logged-in="true" data-xf="2.3">"#));
        assert!(!logged_in_marker(r#"<html id="XF" data-logged-in="false" data-xf="2.3">"#));
        assert!(!logged_in_marker("<html>"));
    }
}
