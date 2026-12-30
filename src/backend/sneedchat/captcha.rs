//! The captcha the forum now puts on its login form.
//!
//! Not a picture of a bus. "Tartarus Captcha" is the same vendor as the
//! proof-of-work gate in `pow.rs` - the one that answers a request with HTTP
//! 203 - but a different product at a different endpoint: where the gate
//! gives a clearance cookie for the whole site, this hands back one token for
//! one form. Its widget is a checkbox that grinds a hash and ticks itself, so
//! there is nothing in it that needs eyes.
//!
//! The work is the same shape as the gate's and the numbers come off the
//! wire: several rounds, each asking for a nonce whose hash starts with some
//! number of zero bits, each answered before the next is issued. The site
//! currently asks for argon2id rather than SHA-256, which is why this can
//! not simply call into `pow.rs`.
//!
//! The widget on the page says what the challenge should be - its `data-*`
//! attributes are what the site's own script asks `/start` for - and asking
//! for the same challenge is what keeps the answer the same: a client that
//! asks without them is asked for more work than one that does. So [`solve`]
//! echoes them.
//!
//! What it cannot do is a "Monocle" browser-fingerprint check: the service
//! can decide mid-run that it wants one instead of a proof of work, and no
//! HTTP client can produce an assessment. A bandwidth check it can - the
//! same websocket check the gate uses, run here over the same stack. If
//! Monocle is ever asked for, this says so plainly rather than pretending
//! the login merely failed.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use super::form;
use super::http::HttpClient;

/// Where the captcha service lives, under the site's own host.
const API_BASE: &str = "/.ttrs/captcha";
/// The hidden input the widget fills in, and the site reads.
pub const TOKEN_FIELD: &str = "ttrs-captcha-token";
/// Argon2's salt for this proof of work: a constant of the scheme rather
/// than a per-challenge value, which is the challenge's own `salt` and goes
/// into the password instead. Taken from the widget verbatim.
const ARGON_SALT: &[u8] = b"tartarus-pow-v1!";
/// The digest length the widget asks for; the check reads the first 4 bytes.
const HASH_LEN: usize = 32;
/// Above this a solution is not guaranteed to exist in a 32-bit window, and
/// the site has no reason to ask for it - the live gate asks for 8.
const MAX_DIFFICULTY: u32 = 32;
/// The session token the service issues expires two minutes after it is
/// handed out, so there is no point grinding past that - and every round has
/// to fit inside it, round trips over Tor included.
const BUDGET: Duration = Duration::from_secs(105);

/// How a round wants its nonce hashed.
#[derive(Clone, Debug, PartialEq)]
pub enum Work {
    Sha256,
    /// Costs are the service's own: memory in KiB, then passes and lanes.
    Argon2id { m_cost: u32, t_cost: u32, p_cost: u32 },
}

impl Work {
    /// Reads the algorithm out of a `/start` or `/verify` answer.
    ///
    /// Absent means whatever the previous answer asked for - SHA-256 at the
    /// start, which is the widget's own default and the shape the gate
    /// already speaks. The costs come either as flat `argon2_*` fields
    /// beside a string name, or as an object carrying the type and the costs
    /// together, as the rewritten service sends them. An algorithm this does
    /// not know is an error: hashing with the wrong one only grinds out
    /// nonces the service will refuse.
    fn read(answer: &Value, previous: &Work) -> Result<Work> {
        let cost = |value: Option<u64>, default: u32| value.map_or(Ok(default), |v| u32::try_from(v).context("the captcha asked for an argon2 cost out of range"));
        let (name, m_cost, t_cost, p_cost) = match &answer["algorithm"] {
            Value::String(name) => (name.as_str(), answer["argon2_m_cost"].as_u64(), answer["argon2_t_cost"].as_u64(), answer["argon2_p_cost"].as_u64()),
            Value::Object(alg) => (alg["type"].as_str().unwrap_or("sha256"), alg["m_cost"].as_u64(), alg["t_cost"].as_u64(), alg["p_cost"].as_u64()),
            Value::Null => return Ok(previous.clone()),
            other => bail!("the captcha's algorithm field is neither a name nor an object: {other}"),
        };
        Ok(match name {
            "sha256" => Work::Sha256,
            "argon2id" => Work::Argon2id { m_cost: cost(m_cost, 256)?, t_cost: cost(t_cost, 1)?, p_cost: cost(p_cost, 1)? },
            other => bail!("the captcha asked for a {other} proof of work, which this client does not know"),
        })
    }

    /// The hash of one candidate, of which only the first four bytes matter.
    pub fn hash(&self, password: &[u8]) -> Result<[u8; HASH_LEN]> {
        let mut out = [0u8; HASH_LEN];
        match self {
            Work::Sha256 => {
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(password);
                out.copy_from_slice(&hasher.finalize());
            }
            Work::Argon2id { m_cost, t_cost, p_cost } => {
                let params = argon2::Params::new(*m_cost, *t_cost, *p_cost, Some(HASH_LEN))
                    .map_err(|e| anyhow::anyhow!("the captcha asked for argon2 settings that are not usable: {e}"))?;
                argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
                    .hash_password_into(password, ARGON_SALT, &mut out)
                    .map_err(|e| anyhow::anyhow!("hashing the captcha's challenge: {e}"))?;
            }
        }
        Ok(out)
    }
}

/// Whether a hash clears the bar: `difficulty` zero bits at the front.
///
/// The widget reads the first four bytes as one big-endian number and counts
/// its leading zeros, so that is what this counts - the same answer as
/// counting across the whole digest for any difficulty that fits in 32 bits,
/// and the same arithmetic as the widget for the ones that do not.
fn clears(hash: &[u8; HASH_LEN], difficulty: u32) -> bool {
    u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]).leading_zeros() >= difficulty
}

/// Grinds one round: the nonce that, appended to the salt, hashes small
/// enough.
///
/// The candidate is the salt and the nonce written out in decimal and joined
/// with nothing between them, which is what `salt + nonce` means in the
/// widget's JavaScript.
pub fn find_nonce(salt: &str, difficulty: u32, work: &Work, deadline: Instant) -> Result<u64> {
    if difficulty > MAX_DIFFICULTY {
        bail!("the captcha asked for {difficulty} zero bits, which is more work than it can be owed");
    }
    let mut nonce: u64 = 0;
    loop {
        let hash = work.hash(format!("{salt}{nonce}").as_bytes())?;
        if clears(&hash, difficulty) {
            return Ok(nonce);
        }
        nonce += 1;
        // Checked rarely: a difficulty of 8 is answered in a few hundred
        // tries, and the clock is here for the case where the site raises it
        // far enough that finishing would outlive the session anyway.
        if nonce.is_multiple_of(512) && Instant::now() > deadline {
            bail!("ran out of time answering the captcha ({difficulty} zero bits, {nonce} tries)");
        }
    }
}

/// The widget on a page that carries one: the site key, and the settings the
/// site's own script would ask `/start` for.
#[derive(Clone, Debug)]
pub struct Widget {
    /// Names this form's captcha; every round starts by asking with it.
    pub site_key: String,
    /// The widget's `data-*` attributes as `/start` query parameters -
    /// `rounds`, `difficulty`, `difficulty_step`, `algorithm`, `monocle`,
    /// `spur`, `bandwidth`, `bandwidth_size`, each present only where the
    /// widget has one, exactly as the site's client sends them.
    pub hints: Vec<(String, String)>,
}

impl Widget {
    /// The `/start` query: the key first, then the widget's own settings.
    pub fn start_query(&self) -> String {
        let mut query = format!("key={}", super::http::percent_encode(&self.site_key));
        for (name, value) in &self.hints {
            query.push('&');
            query.push_str(&super::http::percent_encode(name));
            query.push('=');
            query.push_str(&super::http::percent_encode(value));
        }
        query
    }
}

/// The widget on a page that carries one, if it carries one.
///
/// A page without one needs no token, which is the ordinary case for every
/// form on the site that is not the login.
pub fn widget(html: &str) -> Option<Widget> {
    let marker = "tartarus-captcha";
    let mut from = 0;
    while let Some(rel) = html[from..].find(marker) {
        let at = from + rel;
        // The name belongs to the widget where it is an attribute's value -
        // followed by the quote that closes it. The page also names the
        // widget's script and lists it among its assets, and the name there
        // is followed by a path, not a quote.
        if !html[at + marker.len()..].starts_with('"') {
            from = at + 1;
            continue;
        }
        // The widget's own tag, whatever order its attributes sit in.
        let Some(start) = html[..at].rfind('<') else { from = at + 1; continue };
        let Some(end) = html[at..].find('>') else { break };
        let tag = &html[start..at + end + 1];
        let Some(site_key) = form::attr(tag, "data-sitekey") else { from = at + 1; continue };
        if site_key.trim().is_empty() {
            from = at + 1;
            continue;
        }
        return Some(Widget { site_key, hints: hints_in(tag) });
    }
    None
}

/// The widget's settings as `/start` parameters, each sent the way the
/// site's own script would send it: numbers as numbers, the flags as
/// `true`/`false`, and only where the widget has one at all.
fn hints_in(tag: &str) -> Vec<(String, String)> {
    let mut hints = Vec::new();
    for (attribute, parameter) in [("data-rounds", "rounds"), ("data-difficulty", "difficulty"), ("data-difficulty-step", "difficulty_step")] {
        if let Some(value) = form::attr(tag, attribute).and_then(|v| v.trim().parse::<u64>().ok()) {
            hints.push((parameter.to_string(), value.to_string()));
        }
    }
    if let Some(value) = form::attr(tag, "data-algorithm").filter(|v| !v.trim().is_empty()) {
        hints.push(("algorithm".to_string(), value));
    }
    for (attribute, parameter) in [("data-monocle", "monocle"), ("data-spur", "spur"), ("data-bandwidth", "bandwidth")] {
        let truth = match form::attr(tag, attribute).map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if matches!(v.as_str(), "true" | "1" | "yes") => Some("true"),
            Some(v) if matches!(v.as_str(), "false" | "0" | "no") => Some("false"),
            _ => None,
        };
        if let Some(value) = truth {
            hints.push((parameter.to_string(), value.to_string()));
        }
    }
    if let Some(value) = form::attr(tag, "data-bandwidth-size").filter(|v| !v.trim().is_empty()) {
        hints.push(("bandwidth_size".to_string(), value));
    }
    hints
}

/// Answers the captcha, handing back the token its form field wants.
pub async fn solve(http: &HttpClient, base: &str, widget: &Widget) -> Result<String> {
    let deadline = Instant::now() + BUDGET;

    let start = http
        .get(&format!("{base}{API_BASE}/start?{}", widget.start_query()))
        .await
        .context("asking the captcha for a challenge")?;
    let answer: Value = serde_json::from_str(&start.body)
        .with_context(|| format!("the captcha answered with something that is not JSON (HTTP {})", start.status))?;
    if answer["status"].as_str() != Some("challenge") {
        bail!("the captcha would not start: {}", message(&answer));
    }

    let rounds = answer["total_rounds"].as_u64().unwrap_or(1);
    let mut work = Work::read(&answer, &Work::Sha256)?;
    let mut session = string(&answer, "session_token");
    let mut salt = string(&answer, "salt");
    let mut difficulty = answer["difficulty"].as_u64().unwrap_or(0) as u32;
    tracing::info!("sneedchat: answering the login captcha, {rounds} round(s) at {difficulty} bits of {work:?}");

    // One more than the site said, because the count is what it advertised
    // rather than a promise - the loop ends on the answer that carries a
    // token, and this only stops it running forever if one never comes. The
    // bandwidth check can interpose a whole extra step, so it gets room too.
    for _ in 0..rounds + 3 {
        // CPU-bound, and argon2 at the live costs is a few hundred
        // milliseconds a round at best - off the async workers, as the gate's
        // own solver is.
        let nonce = {
            let (salt, work) = (salt.clone(), work.clone());
            tokio::task::spawn_blocking(move || find_nonce(&salt, difficulty, &work, deadline))
                .await
                .context("captcha solver task panicked")??
        };
        let resp = http
            .post_form(
                &format!("{base}{API_BASE}/verify"),
                &[
                    ("session_token", session.as_str()),
                    ("salt", salt.as_str()),
                    ("nonce", &nonce.to_string()),
                    ("difficulty", &difficulty.to_string()),
                ],
            )
            .await
            .context("handing the captcha a solved round")?;
        let answer: Value = serde_json::from_str(&resp.body)
            .with_context(|| format!("the captcha answered a round with something that is not JSON (HTTP {})", resp.status))?;

        match answer["status"].as_str() {
            Some("complete") | Some("verified") => {
                let token = string(&answer, "verification_token");
                if token.is_empty() {
                    bail!("the captcha said it was satisfied but handed over no token");
                }
                return Ok(token);
            }
            Some("next_round") => {
                session = string(&answer, "session_token");
                salt = string(&answer, "salt");
                difficulty = answer["difficulty"].as_u64().unwrap_or(difficulty as u64) as u32;
                work = Work::read(&answer, &work)?;
            }
            // The bandwidth check: the same websocket the gate uses. The
            // answer's session token is what the socket is opened with, and
            // when it ends with `next: complete` its token is the answer's
            // token; otherwise the receipt goes back to `/complete`.
            Some("bandwidth") => {
                let host = url::Url::parse(base)?.host_str().context("the captcha's base is not a URL")?.to_string();
                let size = answer["bandwidth_size"].as_u64().unwrap_or(0);
                let timeout = answer["bandwidth_timeout_secs"].as_u64();
                tracing::info!(bytes = size, "the captcha wants a bandwidth check");
                let (receipt, next) = super::bandwidth::receipt(http, &host, &string(&answer, "session_token"), size, timeout).await?;
                if next == "complete" {
                    return Ok(receipt);
                }
                let resp = http
                    .post_form(
                        &format!("{base}{API_BASE}/complete"),
                        &[("session_token", receipt.as_str()), ("monocle", "")],
                    )
                    .await
                    .context("handing the captcha its bandwidth receipt")?;
                let answer: Value = serde_json::from_str(&resp.body)
                    .with_context(|| format!("the captcha answered the bandwidth check with something that is not JSON (HTTP {})", resp.status))?;
                match answer["status"].as_str() {
                    Some("complete") | Some("verified") => {
                        let token = string(&answer, "verification_token");
                        if token.is_empty() {
                            bail!("the captcha said it was satisfied but handed over no token");
                        }
                        return Ok(token);
                    }
                    _ => bail!("the captcha rejected the bandwidth receipt: {}", message(&answer)),
                }
            }
            // The branch nothing headless can take: the Monocle SDK's
            // fingerprint assessment. Said plainly: this is not a wrong
            // password and not a broken client, it is the site asking for
            // something only a browser can give it.
            Some("monocle") => bail!(
                "the captcha asked for a browser fingerprint check (Monocle), which nothing but a real browser can produce"
            ),
            _ => bail!("the captcha rejected a round: {}", message(&answer)),
        }
        if Instant::now() > deadline {
            bail!("the captcha's challenge expired before its rounds were finished");
        }
    }
    bail!("the captcha never finished: it kept asking for more rounds")
}

fn string(value: &Value, field: &str) -> String {
    value[field].as_str().unwrap_or_default().to_string()
}

/// Whatever the service said about itself, for an error a person will read.
fn message(answer: &Value) -> String {
    answer["message"]
        .as_str()
        .or_else(|| answer["status"].as_str())
        .unwrap_or("no reason given")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_clears_the_bar_by_its_leading_zeros() {
        let mut hash = [0xffu8; HASH_LEN];
        hash[0] = 0x00;
        hash[1] = 0x7f;
        // 0x007f… is nine leading zeros: eight from the first byte and one more.
        assert!(clears(&hash, 9));
        assert!(!clears(&hash, 10));
        assert!(clears(&[0u8; HASH_LEN], 32));
    }

    #[test]
    fn a_nonce_is_found_for_a_real_challenge() {
        // SHA-256 at a difficulty the test can afford, checked by hashing the
        // answer again the way the site would.
        let deadline = Instant::now() + Duration::from_secs(30);
        let nonce = find_nonce("some-salt_abcd", 12, &Work::Sha256, deadline).expect("should find a nonce");
        let hash = Work::Sha256.hash(format!("some-salt_abcd{nonce}").as_bytes()).unwrap();
        assert!(clears(&hash, 12), "the nonce it found does not actually clear the bar");
    }

    #[test]
    fn argon2_answers_the_shape_the_site_asks_for() {
        // The live settings, at a difficulty low enough to stay quick: this
        // is here to catch the parameters being rejected outright, which is
        // what a wrong m_cost/p_cost pairing does.
        let work = Work::Argon2id { m_cost: 256, t_cost: 1, p_cost: 1 };
        let deadline = Instant::now() + Duration::from_secs(60);
        let nonce = find_nonce("5ef58a71decaea9a_6aa099c3", 8, &work, deadline).expect("should find a nonce");
        let hash = work.hash(format!("5ef58a71decaea9a_6aa099c3{nonce}").as_bytes()).unwrap();
        assert!(clears(&hash, 8));
    }

    #[test]
    fn the_algorithm_comes_off_the_wire_and_defaults_to_what_came_before() {
        let start = serde_json::json!({ "algorithm": "argon2id", "argon2_m_cost": 512, "argon2_t_cost": 2, "argon2_p_cost": 1 });
        assert_eq!(Work::read(&start, &Work::Sha256).unwrap(), Work::Argon2id { m_cost: 512, t_cost: 2, p_cost: 1 });
        // A round that says nothing keeps whatever the last one asked for.
        let quiet = serde_json::json!({ "status": "next_round" });
        assert_eq!(Work::read(&quiet, &Work::Argon2id { m_cost: 256, t_cost: 1, p_cost: 1 }).unwrap(), Work::Argon2id { m_cost: 256, t_cost: 1, p_cost: 1 });
        assert_eq!(Work::read(&serde_json::json!({ "algorithm": "sha256" }), &Work::Sha256).unwrap(), Work::Sha256);
        // One it does not know is said, not guessed at.
        assert!(Work::read(&serde_json::json!({ "algorithm": "scrypt" }), &Work::Sha256).is_err());
        assert!(Work::read(&serde_json::json!({ "algorithm": "argon2id", "argon2_m_cost": 1u64 << 40 }), &Work::Sha256).is_err());
    }

    /// The widget as the login page carries it: the settings spread over
    /// several lines, with the slots for the ones this site does not use
    /// left blank by the template.
    const WIDGET_PAGE: &str = r#"<div data-xf-init="tartarus-captcha"
     data-sitekey="09a19d2b-a47f-4917-af9a-d0f007a1deef"
     data-captcha-host=""
     data-rounds="1"
     data-difficulty="1"
     data-difficulty-step="0"
     
     
     
     data-bandwidth="false"
     data-bandwidth-size="0"></div>"#;

    #[test]
    fn a_widget_is_found_only_where_one_is() {
        assert!(widget(WIDGET_PAGE).is_some());
        // The name alone, in a script URL or an asset manifest, is not a
        // widget - and the page lists those before the widget itself.
        assert!(widget(r#"<script src="//h/js/usips/tartarus-captcha/captcha.js"></script>"#).is_none());
        assert!(widget("<form><input name=\"login\"></form>").is_none());
    }

    #[test]
    fn the_widget_says_what_the_challenge_should_be() {
        let w = widget(WIDGET_PAGE).expect("the widget");
        assert_eq!(w.site_key, "09a19d2b-a47f-4917-af9a-d0f007a1deef");
        assert_eq!(
            w.hints,
            vec![
                ("rounds".to_string(), "1".to_string()),
                ("difficulty".to_string(), "1".to_string()),
                ("difficulty_step".to_string(), "0".to_string()),
                ("bandwidth".to_string(), "false".to_string()),
                ("bandwidth_size".to_string(), "0".to_string()),
            ]
        );
        // The query the site's own script would ask with.
        assert_eq!(
            w.start_query(),
            "key=09a19d2b-a47f-4917-af9a-d0f007a1deef&rounds=1&difficulty=1&difficulty_step=0&bandwidth=false&bandwidth_size=0"
        );
    }

    #[test]
    fn the_widget_is_read_whatever_order_its_attributes_sit_in() {
        let swapped = r#"<div data-sitekey="abc-123" data-rounds="3" data-xf-init="tartarus-captcha"></div>"#;
        let w = widget(swapped).expect("the widget");
        assert_eq!(w.site_key, "abc-123");
        assert_eq!(w.hints, vec![("rounds".to_string(), "3".to_string())]);
    }
}
