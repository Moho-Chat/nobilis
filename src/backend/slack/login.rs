//! Adding an account: a session somebody already has, checked and kept.
//!
//! Two ways, and neither types a password into moho:
//!
//! - Slack's own sign-in page, in a window of its own (`src/main/browser-login.ts`): email and code, password, single
//!   sign-on, SAML, two-factor - whatever the workspace asks - on Slack's page. Once signed in, the page keeps a session
//!   token per workspace (`xoxc-`) and the browser holds the `d` cookie that token is only good beside. The window
//!   hands both over for each workspace signed in to, and is thrown away.
//! - A user token (`xoxp-`) the person made for a Slack app of their own (OAuth, user scopes) and pasted, with the app's
//!   own token (`xapp-`): Slack connects an app made today live through the app (Socket Mode, `connect.rs`), and lets only
//!   the old kind of token open a live connection itself.
//!
//! Either is checked with `auth.test`, which says who and where it is, before anything is kept. moho never registers
//! an account, and never answers a captcha.

use super::api::{Api, ApiError, Session};
use crate::accounts::SlackAccountConfig;
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};

/// What kind of token this is, by its prefix.
pub fn token_kind(token: &str) -> Option<&'static str> {
    match token.get(..5) {
        Some("xoxc-") => Some("browser"),
        Some("xoxp-") => Some("token"),
        Some("xoxb-") => Some("bot"),
        Some("xapp-") => Some("app"),
        Some("xoxa-") | Some("xoxe-") | Some("xoxr-") => Some("other"),
        _ => None,
    }
}

/// The `d` cookie as the window read it, made into what is sent: `d=...` and, if there is one, `d-s=...`. A bare value is
/// taken as `d`'s.
pub fn normalize_cookie(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if !raw.contains('=') {
        return format!("d={raw}");
    }
    let wanted: Vec<String> = raw.split(';').map(str::trim).filter(|p| p.starts_with("d=") || p.starts_with("d-s=")).map(str::to_string).collect();
    wanted.join("; ")
}

/// Checks a session and keeps it as an account. `url` is the workspace's address where the window knew it.
pub async fn add(state: &AppState, token: &str, cookie: &str, app_token: &str, url: Option<&str>, use_tor: bool) -> Result<SlackAccountConfig> {
    let token = token.trim().to_string();
    let kind = token_kind(&token).ok_or_else(|| anyhow!("that does not look like a Slack token (they begin xoxc- or xoxp-)"))?;
    match kind {
        "bot" => bail!("that is a bot token; moho signs in as a person, with a user token (xoxp-) or Slack's sign-in page"),
        "app" => bail!("that is the app's own token; the user token (xoxp-) goes first, and this one beside it"),
        "other" => bail!("moho takes a user token (xoxp-), or the session Slack's sign-in page gives"),
        _ => {}
    }
    let cookie = normalize_cookie(cookie);
    if kind == "browser" && cookie.is_empty() {
        bail!("a browser session's token needs the d cookie beside it; sign in through Slack's page instead");
    }
    let app_token = if kind == "token" { app_token.trim() } else { "" };
    if !app_token.is_empty() && token_kind(app_token) != Some("app") {
        bail!("that does not look like an app-level token (they begin xapp-)");
    }
    let key = crate::net::route::pending_key("slack");
    let router = crate::net::route::router();
    router.mark(&key, use_tor);
    if router.routed(&key) {
        router.ready(|_| {}).await.map_err(|e| anyhow!("starting Tor or reaching the proxy: {e:#}"))?;
    }
    let api = Api::new(&key, url.unwrap_or("https://slack.com"), Session { token: token.clone(), cookie: cookie.clone() });
    let who = api.call("auth.test", &[]).await.map_err(|e| match e {
        ApiError::Unauthorized(_) => anyhow!("Slack did not accept that session"),
        other => anyhow!("{other}"),
    })?;
    let (team_id, user_id) = match (who["team_id"].as_str(), who["user_id"].as_str()) {
        (Some(t), Some(u)) => (t.to_string(), u.to_string()),
        _ => bail!("Slack did not say who this is"),
    };
    let base = who["url"].as_str().map(super::api::normalize_base).unwrap_or_else(|| api.base());
    api.set_base(&base);
    // An account that could never hear anything is not kept: the live connection is asked for now.
    if kind == "token" {
        super::connect::address(&api, &key, app_token).await.map_err(|e| match e {
            ApiError::Refused { error, .. } if app_token.is_empty() && matches!(error.as_str(), "missing_scope" | "not_allowed_token_type") => {
                anyhow!("Slack lets this token read and write but not hear new messages. Give its app's own token (xapp-) beside it, with Socket Mode on")
            }
            ApiError::Unauthorized(_) if !app_token.is_empty() => anyhow!("Slack did not accept the app-level token"),
            ApiError::Refused { error, .. } if error == "missing_scope" => anyhow!("The app-level token needs the connections:write scope"),
            other => anyhow!("{other}"),
        })?;
    }
    let team_name = match api.call("team.info", &[]).await {
        Ok(t) => t["team"]["name"].as_str().unwrap_or("").to_string(),
        Err(_) => who["team"].as_str().unwrap_or("").to_string(),
    };
    let config = SlackAccountConfig {
        team_id,
        user_id,
        url: base,
        team_name,
        enterprise_id: who["enterprise_id"].as_str().unwrap_or("").to_string(),
        username: who["user"].as_str().unwrap_or("").to_string(),
        token,
        cookie,
        app_token: app_token.to_string(),
        method: kind.to_string(),
        use_tor,
        unfurl: true,
        ..Default::default()
    };
    let saved = state.accounts.add_slack(config)?;
    tracing::info!("slack: signed in to a workspace ({})", if kind == "browser" { "the sign-in page" } else { "a user token" });
    Ok(saved)
}

/// What ends a session: a browser's is signed out as Slack's own app signs one out (it refuses `auth.revoke`), and a
/// pasted token is revoked.
fn ending(token: &str) -> &'static str {
    if token_kind(token) == Some("browser") { "auth.signout" } else { "auth.revoke" }
}

/// Signs the session out at Slack: asked for by the person, never done behind their back. A pasted token is revoked only
/// when they say so, since it belongs to their app. A session Slack has already ended is signed out already.
pub async fn sign_out(config: &SlackAccountConfig) -> Result<()> {
    let api = Api::new(&config.account_id(), &config.url, config.session());
    match api.call(ending(&config.token), &[]).await {
        Ok(_) | Err(ApiError::Unauthorized(_)) => Ok(()),
        Err(e) => Err(anyhow!("{e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_told_by_its_prefix() {
        assert_eq!(token_kind("xoxc-123"), Some("browser"));
        assert_eq!(token_kind("xoxp-123"), Some("token"));
        assert_eq!(token_kind("xoxb-123"), Some("bot"));
        assert_eq!(token_kind("xapp-1-A1-2-3"), Some("app"));
        assert_eq!(token_kind("hello"), None);
    }

    #[test]
    fn each_kind_of_session_is_ended_its_own_way() {
        assert_eq!(ending("xoxc-1"), "auth.signout");
        assert_eq!(ending("xoxp-1"), "auth.revoke");
    }

    #[test]
    fn only_the_d_cookies_are_kept() {
        assert_eq!(normalize_cookie("xoxd-abc%2F"), "d=xoxd-abc%2F");
        assert_eq!(normalize_cookie("b=1; d=xoxd-a; x=2; d-s=1700000000"), "d=xoxd-a; d-s=1700000000");
        assert_eq!(normalize_cookie(" "), "");
    }
}
