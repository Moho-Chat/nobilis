//! The workspaces of one sign-in, kept as the person has them: one they join or make is added, one they are taken out of
//! is removed, and one they removed here stays removed until they sign in again.
//!
//! Slack's sign-in page knows somebody by the email they confirmed (a cookie it leaves beside the session's), lists every
//! workspace that email is in (`signin.findWorkspaces`) and opens each without asking again. What is open is listed, with
//! a session for each, by the page Slack's web app starts from. moho keeps the sign-in's cookies and asks both, every few
//! minutes: Slack sends nothing when somebody is added to a workspace they are not connected to. Slack takes an email as
//! confirmed for about an hour; after that a workspace joined elsewhere is found by signing in again.

use crate::net::body::Bounded as _;
use super::api::{Api, ApiError};
use crate::accounts::SlackAccountConfig;
use crate::state::AppState;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const EVERY: Duration = Duration::from_secs(300);
const MOST_REDIRECTS: usize = 8;

/// The cookies that are the sign-in: the session's, the browser's own id, and the emails confirmed (`oi`). The rest is
/// measurement, and is not kept.
const KEPT: [&str; 5] = ["b", "d", "d-s", "lc", "oi"];

/// When each sign-in was last asked about, and the workspaces tried (once each while moho runs).
static ASKED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
static TRIED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// A sign-in's cookies.
#[derive(Clone, Default, PartialEq)]
pub struct Jar(BTreeMap<String, String>);

impl Jar {
    pub fn parse(header: &str) -> Self {
        Self(header.split(';').filter_map(|p| p.trim().split_once('=')).filter(|(k, _)| KEPT.contains(k)).map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    /// Takes in a `Set-Cookie`.
    pub fn absorb(&mut self, set: &str) {
        let mut parts = set.split(';');
        let Some((name, value)) = parts.next().and_then(|p| p.trim().split_once('=')) else { return };
        let over = value.is_empty() || value == "deleted" || parts.any(|p| p.trim().eq_ignore_ascii_case("max-age=0"));
        if over {
            self.0.remove(name);
        } else if KEPT.contains(&name) {
            self.0.insert(name.to_string(), value.to_string());
        }
    }

    /// Takes in what an answer set, as a browser does.
    fn take_in(&mut self, answer: &reqwest::Response) {
        for set in answer.headers().get_all(reqwest::header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()) {
            self.absorb(set);
        }
    }

    pub fn header(&self) -> String {
        self.0.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
    }

    /// Whether it still says which emails were confirmed.
    fn knows_email(&self) -> bool {
        self.0.contains_key("oi")
    }

    /// What tells one sign-in from another.
    fn d(&self) -> String {
        self.0.get("d").cloned().unwrap_or_default()
    }
}

fn sign_in_of(config: &SlackAccountConfig) -> String {
    Jar::parse(&config.cookie).d()
}

/// The accounts of the same sign-in, this one among them.
fn together(state: &AppState, d: &str) -> Vec<SlackAccountConfig> {
    if d.is_empty() {
        return Vec::new();
    }
    state.accounts.all_slack().into_iter().filter(|a| sign_in_of(a) == d).collect()
}

/// What Slack's web app starts from: the workspaces open in this sign-in, each with its session.
fn incoming(page: &str) -> Option<Value> {
    let from = page.split_once("incomingConfig = JSON.stringify(")?.1;
    serde_json::Deserializer::from_str(from).into_iter::<Value>().next()?.ok()
}

/// The workspaces somebody is in, and the address that opens each, wherever the answer nests them.
fn joined(answer: &Value) -> HashMap<String, Option<String>> {
    fn walk(v: &Value, out: &mut HashMap<String, Option<String>>) {
        match v {
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => {
                if let Some(id) = o.get("id").and_then(Value::as_str).filter(|i| i.starts_with('T') || i.starts_with('E')) {
                    out.insert(id.to_string(), o.get("magic_login_url").and_then(Value::as_str).map(str::to_string));
                }
                o.values().for_each(|x| walk(x, out));
            }
            _ => {}
        }
    }
    let mut out = HashMap::new();
    walk(&answer["current_teams"], &mut out);
    walk(&answer["current_orgs"], &mut out);
    out
}

fn slacks_own(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| h == "slack.com" || h.ends_with(".slack.com")))
}

/// One of Slack's pages, as the sign-in's browser would see it; its redirects are followed only within Slack.
async fn page(account_id: &str, jar: &mut Jar, url: &str) -> Result<String> {
    let router = crate::net::route::router();
    let http = router.client_if("slack-pages", router.routed(account_id), |b| b.user_agent(concat!("moho/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(60)).redirect(reqwest::redirect::Policy::none()));
    let mut url = url.to_string();
    for _ in 0..MOST_REDIRECTS {
        if !slacks_own(&url) {
            return Err(anyhow!("Slack sent the sign-in somewhere else"));
        }
        // The address may hold a code that signs somebody in: an error must not repeat it.
        let answer = http.get(&url).header(reqwest::header::COOKIE, jar.header()).send().await.map_err(|e| anyhow!("{}", e.without_url()))?;
        jar.take_in(&answer);
        let next = answer.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()).filter(|_| answer.status().is_redirection()).and_then(|l| answer.url().join(l).ok());
        match next {
            Some(n) => url = n.to_string(),
            None => return answer.read_text().await.map_err(|e| anyhow!("{}", e)),
        }
    }
    Err(anyhow!("too many redirects"))
}

/// The workspaces the sign-in's email is in; None where Slack no longer knows the email.
async fn find(account_id: &str, jar: &mut Jar) -> Result<Option<HashMap<String, Option<String>>>> {
    let router = crate::net::route::router();
    let http = router.client_if("slack-pages", router.routed(account_id), |b| b.user_agent(concat!("moho/", env!("CARGO_PKG_VERSION"))).timeout(Duration::from_secs(60)).redirect(reqwest::redirect::Policy::none()));
    let answer = http.post("https://slack.com/api/signin.findWorkspaces").header(reqwest::header::COOKIE, jar.header()).form(&[("_x_reason", "fetchGetStartedTeams")]).send().await?;
    jar.take_in(&answer);
    let answer: Value = answer.read_json().await?;
    if answer["ok"].as_bool() == Some(true) {
        return Ok(Some(joined(&answer)));
    }
    match answer["error"].as_str().unwrap_or("") {
        "cookie_error" => Ok(None),
        other => Err(anyhow!("{other}")),
    }
}

/// Asks, if it has been a while.
pub fn keep_up(state: &AppState, account_id: &str) {
    let Some(config) = state.accounts.get_slack(account_id).filter(|a| a.method == "browser") else { return };
    let d = sign_in_of(&config);
    {
        let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        if asked.get(&d).is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        asked.insert(d, Instant::now());
    }
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = sync(&state, &config).await {
            tracing::info!("slack[{}]: looking for other workspaces: {e:#}", config.account_id());
        }
    });
}

async fn sync(state: &AppState, config: &SlackAccountConfig) -> Result<()> {
    let id = config.account_id();
    let d = sign_in_of(config);
    let held = together(state, &d);
    let has = |team: &str| held.iter().any(|a| a.team_id == team || a.enterprise_id == team);
    let left = |team: &str| held.iter().any(|a| a.left_out.iter().any(|t| t == team));
    let mut jar = Jar::parse(held.iter().map(|a| a.jar.as_str()).find(|j| !j.is_empty()).unwrap_or(&config.cookie));
    let mut listed = HashSet::new();
    if jar.knows_email() {
        match find(&id, &mut jar).await? {
            Some(found) => {
                listed.extend(found.keys().cloned());
                for a in held.iter().filter(|a| !a.listed && found.contains_key(&a.team_id)) {
                    state.accounts.mutate_slack(&a.account_id(), |a| a.listed = true)?;
                }
                for (team, open) in found.iter().filter(|(t, _)| !has(t) && !left(t)) {
                    let Some(open) = open else { continue };
                    if TRIED.lock().unwrap_or_else(|e| e.into_inner()).insert(format!("{d}{team}")) {
                        if let Err(e) = page(&id, &mut jar, open).await {
                            tracing::info!("slack: opening another workspace: {e:#}");
                        }
                    }
                }
            }
            // The email has to be confirmed again, which signing in does: not asked until then.
            None => {
                tracing::info!("slack: Slack no longer lists this sign-in's workspaces; signing in again brings that back");
                jar.0.remove("oi");
            }
        }
    }
    let html = page(&id, &mut jar, "https://app.slack.com/auth?app=client&teams=").await?;
    let open = incoming(&html).ok_or_else(|| anyhow!("Slack did not list the sign-in's workspaces"))?;
    // Opening a workspace may renew the cookie every workspace's session is good beside.
    let renewed = jar.d() != d;
    let cookie = super::login::normalize_cookie(&jar.header());
    let mut changed = false;
    for (team, w) in open["teams"].as_object().into_iter().flatten() {
        let (Some(token), true) = (w["token"].as_str(), (renewed || !has(team)) && !left(team)) else { continue };
        let route = crate::net::route::SignInRoute::capture("slack-workspace", config.use_tor, config.use_tor);
        let saved = super::login::add(state, token, &cookie, "", w["url"].as_str(), &route).await?;
        let jar = if config.jar.is_empty() { String::new() } else { jar.header() };
        state.accounts.mutate_slack(&saved.account_id(), |a| {
            a.jar = jar;
            a.listed |= listed.contains(team);
            a.left_out.extend(held.iter().flat_map(|h| h.left_out.clone()));
            a.left_out.sort();
            a.left_out.dedup();
        })?;
        if !has(team) {
            tracing::info!("slack: another of this sign-in's workspaces was added");
        }
        // A renewed cookie restarts the workspaces on it, but not one that was disconnected.
        if !state.accounts.is_disconnected(&saved.account_id()) {
            super::spawn(state.clone(), saved);
        }
        changed = true;
    }
    // Kept as renewed, beside the same sign-in's session.
    if !renewed && held.iter().any(|a| !a.jar.is_empty() && a.jar != jar.header()) {
        for a in &held {
            state.accounts.mutate_slack(&a.account_id(), |a| a.jar = jar.header())?;
        }
    }
    for gone in open["deleted_teams"].as_array().into_iter().flatten().filter_map(|t| t.as_str().or(t["id"].as_str())) {
        for a in held.iter().filter(|a| a.team_id == gone) {
            take_away(state, &a.account_id());
        }
    }
    if changed {
        state.events.emit("accountsChanged", json!({}));
    }
    Ok(())
}

/// Whether an account whose session ended ended because its person is no longer in the workspace, rather than signed out.
pub async fn no_longer_in(state: &AppState, config: &SlackAccountConfig) -> bool {
    let id = config.account_id();
    let why = match Api::new(&id, &config.url, config.session()).call("auth.test", &[]).await {
        Err(ApiError::Unauthorized(why)) => why,
        _ => return false,
    };
    if matches!(why.as_str(), "account_inactive" | "user_removed_from_team") {
        return true;
    }
    // Slack says the same of a session signed out and one whose workspace is gone; its list of workspaces tells them apart,
    // where this one was on it before.
    let jar = together(state, &sign_in_of(config)).into_iter().map(|a| a.jar).find(|j| !j.is_empty()).unwrap_or_default();
    config.listed && !jar.is_empty() && matches!(find(&id, &mut Jar::parse(&jar)).await, Ok(Some(found)) if !found.contains_key(&config.team_id) && !found.contains_key(&config.enterprise_id))
}

/// Removes an account its person no longer has, as removing it by hand does.
pub fn take_away(state: &AppState, account_id: &str) {
    tracing::info!("slack[{account_id}]: no longer in this workspace; removed");
    let (state, id) = (state.clone(), account_id.to_string());
    // Apart from the account's own connection, which removing it stops.
    tokio::spawn(async move {
        crate::rpc::methods::dispatch(&state, "removeAccount", &json!({ "accountId": id, "gone": true }), &Default::default()).await;
        state.events.emit("accountsChanged", json!({}));
    });
}

/// The person signed in: what they removed before is theirs again, and the sign-in's cookies are kept for its other workspaces.
pub fn signed_in(state: &AppState, saved: &SlackAccountConfig, jar: &str) -> Result<()> {
    let d = sign_in_of(saved);
    if !jar.is_empty() {
        ASKED.lock().unwrap_or_else(|e| e.into_inner()).remove(&d);
    }
    for a in together(state, &d) {
        state.accounts.mutate_slack(&a.account_id(), |a| {
            a.left_out.retain(|t| *t != saved.team_id);
            if !jar.is_empty() {
                a.jar = Jar::parse(jar).header();
            }
        })?;
    }
    Ok(())
}

/// The person removed this account here: it does not come back by itself.
pub fn removed(state: &AppState, account_id: &str) {
    let Some(config) = state.accounts.get_slack(account_id) else { return };
    for a in together(state, &sign_in_of(&config)).iter().filter(|a| a.account_id() != account_id) {
        let _ = state.accounts.mutate_slack(&a.account_id(), |a| a.left_out.push(config.team_id.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_are_kept_as_a_browser_keeps_them() {
        let mut jar = Jar::parse("d=xoxd-a%2F; d-s=1; oi=confirmed; _ga=1");
        jar.absorb("d=xoxd-b; path=/; domain=.slack.com; secure");
        jar.absorb("oi=deleted; expires=Thu, 01-Jan-1970 00:00:01 GMT; Max-Age=0");
        assert_eq!(jar.header(), "d=xoxd-b; d-s=1");
        assert_eq!(jar.d(), "xoxd-b");
    }

    #[test]
    fn the_open_workspaces_are_read_from_the_page() {
        let page = r#"<script>sessionStorage.incomingConfig = JSON.stringify({"teams":{"T1":{"id":"T1","url":"https:\/\/a.slack.com\/","token":"xoxc-1"}},"deleted_teams":[]}); location = "x";</script>"#;
        assert_eq!(incoming(page).unwrap()["teams"]["T1"]["url"], "https://a.slack.com/");
        assert!(incoming("<html>Sign in</html>").is_none());
    }

    #[test]
    fn the_workspaces_joined_are_found_and_not_those_only_offered() {
        let v = json!({ "current_teams": [{ "email": "a", "teams": [{ "id": "T1", "magic_login_url": "https://a.slack.com/z-app-1" }, { "id": "T2" }] }], "current_orgs": [{ "org": { "id": "E1", "magic_login_url": "u" }, "teams": [{ "id": "T3" }] }], "invited_teams": [{ "teams": [{ "id": "T9" }] }] });
        let found = joined(&v);
        assert_eq!(found["T1"].as_deref(), Some("https://a.slack.com/z-app-1"));
        assert!(found.contains_key("T2") && found.contains_key("E1") && found.contains_key("T3") && !found.contains_key("T9"));
    }

    #[test]
    fn a_sign_in_is_taken_only_to_slack() {
        assert!(slacks_own("https://acme.slack.com/z-app-1"));
        assert!(!slacks_own("http://acme.slack.com/") && !slacks_own("https://slack.com.evil.example/"));
    }
}
