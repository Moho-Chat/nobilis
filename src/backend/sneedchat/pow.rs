//! KiwiFlare / Tartarus proof-of-work gate.
//!
//! Ported from sneedchat-rs's `net/kiwiflare.rs`
//! (<https://gitgud.io/jcmoon/sneedchat-rs>). The proxy in front of the
//! service answers a gated request with HTTP 203 and a challenge page whose
//! `<html>` element carries `data-ttrs-*` attributes. The client finds a
//! nonce such that `hash(salt ++ nonce)` has some number of leading zero
//! bits, then POSTs it to `/.ttrs/challenge` to receive a clearance cookie.
//!
//! Since the site's rewrite of 2026-12-26 the gate speaks JSON: the solution
//! POST carries `salt` and `nonce` and comes back as `{"success":true}` or,
//! when the gate wants proof of the connection's worth, `{"next":
//! "bandwidth","token":...,"bandwidth_size":...}` - the bandwidth check of
//! [`super::bandwidth`], answered with a receipt that goes back in the same
//! POST as `bandwidth_receipt`. Pages that still carry the old manual forms
//! are handled the old way, form for form.
//!
//! The gate may be multi-step: after a solution is accepted the next
//! request can be met with a fresh challenge. Callers loop until a request
//! is no longer answered with 203 rather than trusting the advertised step
//! count.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::captcha::Work;
use super::form;
use super::http::HttpClient;

/// Status code the proxy uses to signal "solve a challenge first".
pub const GATE_STATUS: u16 = 203;
/// Path that accepts solutions.
pub const SUBMIT_PATH: &str = "/.ttrs/challenge";
/// Hard ceiling on difficulty. The nonce is a `u32`, so above 32 bits a
/// solution is not guaranteed to exist at all - grinding would be pointless
/// as well as slow. A live gate asks for ~17 bits.
const MAX_DIFFICULTY: u32 = 32;

#[derive(Clone, Debug)]
pub struct Challenge {
    pub salt: String,
    /// Required leading zero bits.
    pub difficulty: u32,
    /// Steps the server says remain. Advisory only.
    pub steps: i8,
    /// How each candidate is hashed.
    pub work: Work,
    /// Whether the page offered an attestation receipt, which the solution
    /// POST then carries.
    pub attest: bool,
}

#[derive(Clone, Debug)]
pub struct Solution {
    pub salt: String,
    pub nonce: u32,
    pub hash: [u8; 32],
}

/// Does `hash` begin with `diff` zero bits?
fn check_zeros(diff: u32, hash: &[u8]) -> bool {
    let whole = (diff / 8) as usize;
    let rem = diff % 8;
    if hash.len() < whole || (rem > 0 && hash.len() < whole + 1) {
        return false;
    }
    if hash[..whole].iter().any(|&b| b != 0) {
        return false;
    }
    if rem == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rem);
    hash[whole] & mask == 0
}

/// Hash one candidate. The preimage is the salt followed by the nonce in
/// decimal ASCII, with no separator.
fn hash_candidate(buf: &mut Vec<u8>, salt_len: usize, nonce: u32, work: &Work) -> [u8; 32] {
    buf.truncate(salt_len);
    let mut digits = [0u8; 10];
    let mut n = nonce;
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    buf.extend_from_slice(&digits[i..]);
    work.hash(&buf[..]).unwrap_or([0u8; 32])
}

/// The arguments of the page's `ttrs_challenge("<salt>", <difficulty>,
/// <steps>)` call: the salt, and the two numbers where they parse.
fn script_challenge(html: &str) -> Option<(String, Option<u32>, Option<i8>)> {
    let start = html.find("ttrs_challenge(\"")? + "ttrs_challenge(\"".len();
    let rest = &html[start..];
    let salt = &rest[..rest.find('"')?];
    let args_end = rest.find(')')?;
    let mut numbers = rest[salt.len() + 1..args_end].split(',').map(str::trim).filter(|a| !a.is_empty());
    let difficulty = numbers.next().and_then(|d| d.parse().ok());
    let steps = numbers.next().and_then(|s| s.parse().ok());
    Some((salt.to_string(), difficulty, steps))
}

impl Challenge {
    /// Extract a challenge from a gate page.
    pub fn parse(html: &str) -> Result<Challenge> {
        // The page used to carry the challenge as an attribute and now hands
        // it to its script instead, as `window.ttrs_challenge("<salt>",
        // <difficulty>, <steps>)`. Either is read; the attribute first, since
        // it is what the page said for longest.
        let call = script_challenge(html);
        let salt = attr(html, "data-ttrs-challenge")
            .or_else(|| call.as_ref().map(|c| c.0.clone()))
            .context("challenge page carries no challenge - neither data-ttrs-challenge nor a ttrs_challenge(...) call")?;
        let difficulty = match attr(html, "data-ttrs-difficulty") {
            Some(d) => d.trim().parse::<u32>().context("data-ttrs-difficulty is not a number")?,
            None => call.as_ref().and_then(|c| c.1).context("challenge page gives no difficulty")?,
        };
        // Absent step count means a single step.
        let steps = attr(html, "data-ttrs-steps")
            .and_then(|s| s.trim().parse::<i8>().ok())
            .or_else(|| call.as_ref().and_then(|c| c.2))
            .unwrap_or(1);

        // The algorithm, with argon2's costs where the page states them.
        let algorithm = attr(html, "data-ttrs-algorithm").map(|a| a.to_ascii_lowercase().replace(['-', '_'], ""));
        let cost = |name: &str, default: u32| attr(html, name).and_then(|v| v.trim().parse().ok()).unwrap_or(default);
        let work = match algorithm.as_deref() {
            None | Some("sha256") => Work::Sha256,
            Some("argon2id") => Work::Argon2id { m_cost: cost("data-ttrs-argon2-m-cost", 256), t_cost: cost("data-ttrs-argon2-t-cost", 1), p_cost: cost("data-ttrs-argon2-p-cost", 1) },
            Some(other) => bail!("gate wants unsupported algorithm {other:?}; this client only implements sha256 and argon2id"),
        };

        if salt.is_empty() {
            bail!("challenge salt is empty");
        }
        if difficulty > MAX_DIFFICULTY {
            bail!("challenge difficulty {difficulty} exceeds the {MAX_DIFFICULTY}-bit nonce space, so no solution need exist");
        }
        Ok(Challenge { salt, difficulty, steps, work, attest: html.contains("data-ttrs-attest") })
    }

    /// Brute-force a nonce. CPU-bound; call from `spawn_blocking`.
    ///
    /// Returns `None` when the whole nonce space is exhausted without a
    /// hit - the server can multiply difficulty when it believes it's under
    /// attack, and that multiplier applies to the bit count, so a base of
    /// 18 becomes 72: far beyond what any 32-bit nonce can satisfy.
    pub fn solve(&self) -> Option<Solution> {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(16);
        let found = Arc::new(AtomicBool::new(false));
        let answer = Arc::new(AtomicU32::new(0));
        // Start somewhere unpredictable so repeated challenges with the
        // same salt don't all replay the same nonce sequence.
        let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let total_budget = u32::MAX as u64 + 1;

        std::thread::scope(|scope| {
            for t in 0..threads {
                let (found, answer) = (Arc::clone(&found), Arc::clone(&answer));
                let salt = self.salt.as_bytes().to_vec();
                let diff = self.difficulty;
                let work = self.work.clone();
                scope.spawn(move || {
                    let salt_len = salt.len();
                    let mut buf = salt;
                    let mut nonce = start.wrapping_add(t as u32);
                    let stride = threads as u32;
                    let budget = total_budget.div_ceil(stride as u64);
                    for checked in 0..budget {
                        if checked.is_multiple_of(4096) && found.load(Ordering::Relaxed) {
                            return;
                        }
                        let hash = hash_candidate(&mut buf, salt_len, nonce, &work);
                        if check_zeros(diff, &hash) {
                            if !found.swap(true, Ordering::AcqRel) {
                                answer.store(nonce, Ordering::Release);
                            }
                            return;
                        }
                        nonce = nonce.wrapping_add(stride);
                    }
                });
            }
        });

        if !found.load(Ordering::Acquire) {
            return None;
        }
        let nonce = answer.load(Ordering::Acquire);
        let mut buf = self.salt.as_bytes().to_vec();
        let salt_len = buf.len();
        Some(Solution { salt: self.salt.clone(), nonce, hash: hash_candidate(&mut buf, salt_len, nonce, &self.work) })
    }
}

/// Read an HTML attribute value, handling double, single and unquoted
/// forms. A dependency-free scan is enough here: three attributes off one
/// known element, not a conformant parser.
fn attr(html: &str, name: &str) -> Option<String> {
    let mut offset = 0;
    while let Some(rel) = html[offset..].find(name) {
        let start = offset + rel;
        let end = start + name.len();
        offset = end;

        let starts_cleanly = html[..start].chars().next_back().is_none_or(|c| !c.is_alphanumeric() && c != '-' && c != '_');
        if !starts_cleanly {
            continue;
        }

        let Some(value) = html[end..].trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let extracted = if let Some(v) = value.strip_prefix('"') {
            v.split('"').next()
        } else if let Some(v) = value.strip_prefix('\'') {
            v.split('\'').next()
        } else {
            value.split([' ', '>', '\n', '\t', '\r']).next()
        };
        return extracted.map(str::to_string);
    }
    None
}

/// Solve the gate if the given URL is gated, repeating for multi-step
/// gates. Returns the number of challenges solved; zero means the URL
/// wasn't gated.
pub async fn clear(http: &HttpClient, url: &str, max_steps: usize) -> Result<usize> {
    let submit_url = submit_endpoint(url)?;
    let redirect = redirect_field(url)?;
    let host = url::Url::parse(url)?.host_str().unwrap_or_default().to_string();
    let mut solved = 0;
    for _ in 0..max_steps {
        let resp = http.get(url).await?;
        tracing::debug!(status = resp.status, bytes = resp.body.len(), "gate GET {url}");
        if resp.status != GATE_STATUS {
            return Ok(solved);
        }

        let challenge = Challenge::parse(&resp.body)?;
        tracing::info!(salt = %challenge.salt, difficulty = challenge.difficulty, steps = challenge.steps, "solving Tartarus gate challenge");

        let c = challenge.clone();
        let solution = tokio::task::spawn_blocking(move || c.solve())
            .await
            .context("solver task panicked")?
            .with_context(|| format!("no nonce in the 32-bit space satisfies a difficulty-{} challenge; the server may have raised difficulty under attack", challenge.difficulty))?;

        // The page's own shape decides the protocol: the rewritten gate has
        // no forms and answers in JSON, the older one carries manual forms
        // and answers in HTML.
        if form::form_section(&resp.body, SUBMIT_PATH).is_some() {
            let resp = submit(http, &submit_url, &resp.body, &redirect, &challenge, &solution).await?;
            solved += 1;

            // The bandwidth check, when the gate asks for it: the solution alone
            // clears nothing, and re-fetching would only meet a fresh challenge.
            if form::form_section(&resp.body, "manual-download").is_some() {
                bandwidth_stage(http, &submit_url, &resp.body).await?;
            }
        } else {
            json_submit(http, &submit_url, &host, &challenge, &solution).await?;
            solved += 1;
        }

        if challenge.steps <= 1 {
            let resp = http.get(url).await?;
            if resp.status != GATE_STATUS {
                return Ok(solved);
            }
        }
    }
    bail!("gate still challenging us after {max_steps} solutions")
}

/// Where solutions go: the gate's own endpoint on the URL's origin.
fn submit_endpoint(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url)?;
    let host = parsed.host_str().context("URL has no host")?;
    Ok(format!("{}://{}{SUBMIT_PATH}", parsed.scheme(), host))
}

/// The `redirect` field's value: the path (query and all) of the page being
/// fetched, which is where the gate sends the client once cleared.
fn redirect_field(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url)?;
    Ok(match parsed.query() {
        Some(q) => format!("{}?{}", parsed.path(), q),
        None => parsed.path().to_string(),
    })
}

/// The fields of a solution POST: the challenge page's own form, field for
/// field, with the solved nonce filled in.
///
/// The shape is the page's, not a fixed list: the clearnet's gate form carries
/// `manual_action` (which opens the bandwidth check), the onion's does not -
/// it is the "run the command in a terminal, enter the number it prints" form -
/// and an endpoint refuses a field its form does not carry. The nonce is the one
/// field the page leaves to be filled in; the rest echoes back verbatim.
fn submit_fields(page: &str, redirect: &str, challenge: &Challenge, sol: &Solution) -> Vec<(String, String)> {
    let mut fields = form::form_section(page, SUBMIT_PATH).map(form::inputs).unwrap_or_default();
    if fields.is_empty() {
        // No form to mirror - the shape this client has always sent.
        form::set(&mut fields, "manual_action", "solve");
        form::set(&mut fields, "salt", sol.salt.clone());
        form::set(&mut fields, "difficulty", challenge.difficulty.to_string());
        form::set(&mut fields, "redirect", redirect);
    }
    form::set(&mut fields, "nonce", sol.nonce.to_string());
    fields
}

/// POST a solution, field for field as the challenge page's own form does
/// ([`submit_fields`]). The clearance cookie arrives via `Set-Cookie` and is
/// absorbed into the caller's cookie jar. The answer is either the page the
/// gate follows the solution with - possibly the bandwidth check's - or, once
/// redirects are followed, the page being fetched.
async fn submit(http: &HttpClient, submit_url: &str, page: &str, redirect: &str, challenge: &Challenge, sol: &Solution) -> Result<super::http::Response> {
    tracing::debug!(nonce = sol.nonce, hash = %hex::encode(sol.hash), "submitting gate solution");
    let fields = submit_fields(page, redirect, challenge, sol);
    let resp = http.post_form(submit_url, &as_refs(&fields)).await?;
    tracing::debug!(status = resp.status, fields = ?fields.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), "gate solution POST {submit_url}");
    if !(200..300).contains(&resp.status) {
        bail!("gate solution rejected with HTTP {}: {}", resp.status, problem_text(&resp.body));
    }
    Ok(resp)
}

/// The rewritten gate's solution POST: `salt` and `nonce` and nothing else,
/// answered in JSON. A bandwidth offer is answered with the check of
/// [`super::bandwidth`] and its receipt sent back in the same POST; an
/// attestation the page offered rides along. HTTP 400 means the challenge
/// expired, which the caller's loop answers with a fresh one.
async fn json_submit(http: &HttpClient, submit_url: &str, host: &str, challenge: &Challenge, sol: &Solution) -> Result<()> {
    let mut fields = vec![("salt".to_string(), sol.salt.clone()), ("nonce".to_string(), sol.nonce.to_string())];
    if challenge.attest {
        let attest = http.get(&format!("{submit_url}/attest?salt={}", super::http::percent_encode(&sol.salt))).await?;
        if attest.status == 200 {
            fields.push(("attestation_receipt".to_string(), attest.body.clone()));
        }
    }

    let answer = post_json(http, submit_url, &fields).await?;
    if answer["success"].as_bool() == Some(true) {
        return Ok(());
    }
    if answer["next"].as_str() != Some("bandwidth") {
        bail!("gate refused the solution: {}", gate_message(&answer));
    }

    let token = answer["token"].as_str().context("the bandwidth offer carries no token")?;
    let size = answer["bandwidth_size"].as_u64().context("the bandwidth offer carries no size")?;
    let timeout = answer["timeout_secs"].as_u64();
    tracing::info!(bytes = size, "the gate wants a bandwidth check");
    let (receipt, _) = super::bandwidth::receipt(http, host, token, size, timeout).await?;

    form::set(&mut fields, "bandwidth_receipt", receipt);
    let answer = post_json(http, submit_url, &fields).await?;
    if answer["success"].as_bool() == Some(true) {
        return Ok(());
    }
    bail!("the gate refused the bandwidth receipt: {}", gate_message(&answer));
}

/// The solution POST, read as JSON, with the statuses the gate answers with
/// turned into errors a person can read.
async fn post_json(http: &HttpClient, submit_url: &str, fields: &[(String, String)]) -> Result<Value> {
    let refs: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let resp = http.request(hyper::Method::POST, submit_url, Some(super::http::encode_form(&refs)), Some("application/x-www-form-urlencoded"), &[("Accept", "application/json")]).await?;
    match resp.status {
        200..=299 => {}
        400 => bail!("the gate's challenge expired before its solution arrived"),
        403 => bail!("the gate refused: {}", gate_json_message(&resp.body)),
        503 => bail!("the gate's bandwidth check is unavailable"),
        413 => bail!("the gate's bandwidth test is too large for this client"),
        other => bail!("gate solution rejected with HTTP {other}: {}", problem_text(&resp.body)),
    }
    serde_json::from_str(&resp.body).with_context(|| format!("the gate answered with something that is not JSON (HTTP {})", resp.status))
}

/// The reason a JSON answer gives, for an error a person will read.
fn gate_message(answer: &Value) -> String {
    answer["reason"].as_str().or_else(|| answer["message"].as_str()).unwrap_or("no reason given").to_string()
}

/// As [`gate_message`], off the raw body of an answer that may not be JSON.
fn gate_json_message(body: &str) -> String {
    serde_json::from_str::<Value>(body).map(|v| gate_message(&v)).unwrap_or_else(|_| problem_text(body))
}

/// The gate's bandwidth check, run through the page's own forms: download
/// the test file, hash it, and report the hash back under the filename the
/// page names. The file's SHA-256 is the proof - of the connection's worth,
/// and of a client that can hold tens of megabytes long enough to checksum
/// them.
async fn bandwidth_stage(http: &HttpClient, submit_url: &str, page: &str) -> Result<()> {
    let Some(section) = form::form_section(page, "manual-download") else {
        bail!("the gate's page carries no download form");
    };
    // The download and verify forms carry the same bookkeeping (ticket, salt,
    // nonce, redirect); reading one reads both.
    let mut fields = form::inputs(section);

    let (status, headers, file) = http.post_form_bytes(submit_url, &as_refs(&fields)).await?;
    if status != 200 {
        bail!("the gate's test file came back with HTTP {}: {}", status, problem_text(&String::from_utf8_lossy(&file)));
    }
    let digest = hex::encode(Sha256::digest(&file));
    tracing::info!(bytes = file.len(), %digest, "downloaded the gate's test file");

    // The filename the verify form expects is read off the page's own input,
    // which sits outside the `<form>` tag - a scan of the form's inputs
    // would miss it. The download's `Content-Disposition` names the same
    // file, and stands in if the page ever drops the input.
    let filename = expected_filename(page)
        .or_else(|| content_disposition_filename(&headers))
        .context("the gate's page names no expected filename")?;

    form::set(&mut fields, "manual_action", "verify");
    form::set(&mut fields, "digest", digest);
    form::set(&mut fields, "filename", filename);
    let resp = http.post_form(submit_url, &as_refs(&fields)).await?;
    if resp.status >= 400 {
        bail!("the gate rejected the test file's digest: {}", problem_text(&resp.body));
    }
    Ok(())
}

/// The form fields as the borrowed `&[(&str, &str)]` the HTTP client takes.
fn as_refs(fields: &[(String, String)]) -> Vec<(&str, &str)> {
    fields.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

/// The filename the gate's verify form expects, read off the page's own
/// input: an `<input name="filename">` associated with the form by its
/// `form=` attribute rather than sitting inside it.
fn expected_filename(page: &str) -> Option<String> {
    let mut rest = page;
    while let Some(i) = rest.find("<input") {
        let after = &rest[i..];
        let end = after.find('>')?;
        let tag = &after[..end];
        rest = &after[end..];
        if form::attr(tag, "name").as_deref() == Some("filename") {
            return form::attr(tag, "value");
        }
    }
    None
}

/// The filename a download's `Content-Disposition` names, quoted or not.
fn content_disposition_filename(headers: &hyper::HeaderMap) -> Option<String> {
    let disposition = headers.get(hyper::header::CONTENT_DISPOSITION)?.to_str().ok()?;
    disposition.split(';').map(str::trim).find_map(|part| part.strip_prefix("filename=")).map(|name| name.trim_matches('"').to_string()).filter(|n| !n.is_empty())
}

/// What the site says went wrong, read off a page it refused with: the
/// problem the manual flow puts in place of its forms, or the page's title.
fn problem_text(page: &str) -> String {
    let problem = page
        .split_once("id=\"manual-problem\"")
        .and_then(|(_, rest)| rest.split_once('>').map(|(_, after)| after))
        .and_then(|after| after.split_once("</p>").map(|(text, _)| text))
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if let Some(text) = problem {
        return text.to_string();
    }
    page.split_once("<title>")
        .and_then(|(_, rest)| rest.split_once("</title>").map(|(t, _)| t.trim()))
        .filter(|t| !t.is_empty())
        .unwrap_or("the gate gave no explanation")
        .to_string()
}

#[cfg(test)]
mod tests {

    /// The page as the site serves it since it moved the challenge out of
    /// the `<html>` attributes and into its script.
    #[test]
    fn reads_a_challenge_handed_to_the_script() {
        let html = r#"<html lang="en" data-ttrs-difficulty="14" data-ttrs-steps="1" data-ttrs-algorithm="sha256">
<script>if (window.ttrs_challenge) window.ttrs_challenge("d8796909e2b5cc33b46f8b365e5cba88_6abdbf0e_14", 14, 1)</script></html>"#;
        let c = Challenge::parse(html).expect("a challenge");
        assert_eq!(c.salt, "d8796909e2b5cc33b46f8b365e5cba88_6abdbf0e_14");
        assert_eq!(c.difficulty, 14);
        assert_eq!(c.steps, 1);
        // And from the call alone, with no attributes to lean on.
        let bare = r#"<script>window.ttrs_challenge("abc_1", 9, 2)</script>"#;
        let c = Challenge::parse(bare).expect("a challenge");
        assert_eq!((c.salt.as_str(), c.difficulty, c.steps), ("abc_1", 9, 2));
    }

    use super::*;

    #[test]
    fn zero_check_matches_full_and_partial_bytes() {
        assert!(check_zeros(0, &[0xff, 0xff]));
        assert!(check_zeros(8, &[0x00, 0xff]));
        assert!(!check_zeros(8, &[0x01, 0xff]));
        assert!(check_zeros(12, &[0x00, 0x0f]));
        assert!(!check_zeros(12, &[0x00, 0x1f]));
        assert!(!check_zeros(16, &[0x00]));
    }

    #[test]
    fn parses_a_challenge_page() {
        let html = r#"<html data-ttrs-challenge="abc123" data-ttrs-difficulty="8" data-ttrs-steps="2">"#;
        let c = Challenge::parse(html).unwrap();
        assert_eq!(c.salt, "abc123");
        assert_eq!(c.difficulty, 8);
        assert_eq!(c.steps, 2);
    }

    #[test]
    fn defaults_steps_to_one_when_absent() {
        let html = r#"<html data-ttrs-challenge="s" data-ttrs-difficulty="4">"#;
        assert_eq!(Challenge::parse(html).unwrap().steps, 1);
    }

    #[test]
    fn rejects_unsupported_algorithms() {
        let html = r#"<html data-ttrs-challenge="s" data-ttrs-difficulty="4" data-ttrs-algorithm="md5">"#;
        assert!(Challenge::parse(html).is_err());
    }

    #[test]
    fn reads_argon2_costs_off_the_page() {
        let html = r#"<html data-ttrs-challenge="s" data-ttrs-difficulty="4" data-ttrs-algorithm="argon2id" data-ttrs-argon2-m-cost="512" data-ttrs-argon2-t-cost="2" data-ttrs-argon2-p-cost="1" data-ttrs-attest>"#;
        let c = Challenge::parse(html).unwrap();
        assert_eq!(c.work, Work::Argon2id { m_cost: 512, t_cost: 2, p_cost: 1 });
        assert!(c.attest);
    }

    #[test]
    fn rejects_excessive_difficulty() {
        let html = r#"<html data-ttrs-challenge="s" data-ttrs-difficulty="99">"#;
        assert!(Challenge::parse(html).is_err());
    }

    #[test]
    fn solves_a_low_difficulty_challenge() {
        let c = Challenge { salt: "test-salt".to_string(), difficulty: 8, steps: 1, work: Work::Sha256, attest: false };
        let sol = c.solve().expect("difficulty 8 should always be solvable quickly");
        assert!(check_zeros(8, &sol.hash));
        assert_eq!(sol.salt, "test-salt");
    }

    /// The page as the rewritten gate serves it: attributes on `<html>`, no
    /// forms, JSON to come.
    const NEW_GATE_PAGE: &str = r#"<html lang="en" data-ttrs-challenge="c992efe64c2e5259d041d6cdae0335a4_6b346919_16" data-ttrs-difficulty="16" data-ttrs-steps="3" data-ttrs-algorithm="sha256" data-ttrs-worker-v="3" data-ttrs-monocle-key="6rojKB9DoezjBZ9EH8kr"><head><title>Verifying…</title></head><body><div id="challenge-ui"></div></body></html>"#;

    #[test]
    fn the_rewritten_page_carries_no_form() {
        assert!(form::form_section(NEW_GATE_PAGE, SUBMIT_PATH).is_none(), "the JSON protocol is told apart by the page's lack of forms");
        let c = Challenge::parse(NEW_GATE_PAGE).unwrap();
        assert_eq!(c.difficulty, 16);
        assert_eq!(c.steps, 3);
        assert!(!c.attest);
    }

    /// The page's shape, trimmed: the expected filename is an input of its
    /// own, associated with the verify form by its `form=` attribute rather
    /// than sitting inside it - the shape that fooled a first attempt.
    const MANUAL_PAGE: &str = r#"<!DOCTYPE html>
<html><body>
<p id="manual-size">About 21 MB (20,971,520 bytes)</p>
<input id="manual-expected-filename" type="text" name="filename" form="manual-verify" value="8b6356d7a0e44e1b96abb51706522279.tmp" readonly>
<form id="manual-download" action="/.ttrs/challenge" method="POST">
    <input type="hidden" name="manual_action" value="download">
    <input type="hidden" name="manual_ticket" value="ticket-1">
    <input type="hidden" name="salt" value="abc_1_16">
    <input type="hidden" name="nonce" value="35856">
    <input type="hidden" name="redirect" value="/login/">
    <p><button type="submit">Download test file</button></p>
</form>
<form id="manual-verify" action="/.ttrs/challenge" method="POST">
    <input type="hidden" name="manual_action" value="verify">
    <input type="hidden" name="manual_ticket" value="ticket-1">
    <input type="hidden" name="salt" value="abc_1_16">
    <input type="hidden" name="nonce" value="35856">
    <input type="hidden" name="redirect" value="/login/">
    <input id="manual-digest" type="text" name="digest">
</form>
</body></html>"#;

    #[test]
    fn the_expected_filename_is_read_off_the_page() {
        assert_eq!(expected_filename(MANUAL_PAGE).as_deref(), Some("8b6356d7a0e44e1b96abb51706522279.tmp"));
    }

    #[test]
    fn the_download_form_reads_the_bookkeeping_verbatim() {
        let section = form::form_section(MANUAL_PAGE, "manual-download").expect("the download form");
        let fields = form::inputs(section);
        assert_eq!(
            fields,
            vec![
                ("manual_action".into(), "download".into()),
                ("manual_ticket".into(), "ticket-1".into()),
                ("salt".into(), "abc_1_16".into()),
                ("nonce".into(), "35856".into()),
                ("redirect".into(), "/login/".into()),
            ]
        );
    }

    #[test]
    fn a_content_disposition_filename_is_read_quoted_or_not() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(hyper::header::CONTENT_DISPOSITION, hyper::header::HeaderValue::from_static("attachment; filename=\"deadbeef.tmp\""));
        assert_eq!(content_disposition_filename(&headers).as_deref(), Some("deadbeef.tmp"));
        headers.insert(hyper::header::CONTENT_DISPOSITION, hyper::header::HeaderValue::from_static("attachment; filename=deadbeef.tmp"));
        assert_eq!(content_disposition_filename(&headers).as_deref(), Some("deadbeef.tmp"));
    }

    #[test]
    fn a_refusal_says_what_went_wrong() {
        let page = r#"<html><head><title>Download the test file</title></head><body><p id="manual-problem" role="alert">The filename does not match this check.</p></body></html>"#;
        assert_eq!(problem_text(page), "The filename does not match this check.");
        // With no problem paragraph, the title stands in.
        let titled = "<html><head><title>The check could not finish</title></head></html>";
        assert_eq!(problem_text(titled), "The check could not finish");
        // With neither, the error says so rather than quoting nothing.
        assert_eq!(problem_text("<html></html>"), "the gate gave no explanation");
    }

    #[test]
    fn the_redirect_field_is_the_path_being_fetched() {
        assert_eq!(redirect_field("https://kiwifarms.st/login/").unwrap(), "/login/");
        assert_eq!(redirect_field("https://kiwifarms.st/login/lightbox?d=1").unwrap(), "/login/lightbox?d=1");
        assert_eq!(redirect_field("http://kiwifarmsaaf4t2h7gc3dfc5ojhmqruw2nit3uejrpiagrxeuxiyxcyd.onion/login/").unwrap(), "/login/");
    }

    /// The onion's gate form: the nonce is a field the visitor fills in, and
    /// there is no `manual_action` - that endpoint refuses a submission in a
    /// shape its own page does not offer.
    const ONION_FORM_PAGE: &str = r#"<html><body>
<form class="ttrs-form" action="/.ttrs/challenge" method="POST">
    <input type="hidden" name="salt" value="abc_1_16">
    <input type="hidden" name="redirect" id="form-redirect" value="/">
    <input type="hidden" name="difficulty" value="16">
    <input inputmode="numeric" type="text" id="nonce" name="nonce" placeholder="e.g. 12345" required autocomplete="off">
    <p><button type="submit">Complete the check</button></p>
</form>
</body></html>"#;

    /// The clearnet's gate form: the same fields plus `manual_action`, which
    /// is what opens the bandwidth check.
    const CLEARNET_FORM_PAGE: &str = r#"<html><body>
<form class="ttrs-form" action="/.ttrs/challenge" method="POST">
    <input type="hidden" name="manual_action" value="solve">
    <input type="hidden" name="salt" value="abc_1_16">
    <input type="hidden" name="difficulty" value="16">
    <input inputmode="numeric" type="text" id="nonce" name="nonce" placeholder="e.g. 12345" required autocomplete="off">
    <input type="hidden" name="redirect" value="/">
    <p><button type="submit">Complete the check</button></p>
</form>
</body></html>"#;

    fn a_solved_challenge() -> (Challenge, Solution) {
        (
            Challenge { salt: "abc_1_16".to_string(), difficulty: 16, steps: 1, work: Work::Sha256, attest: false },
            Solution { salt: "abc_1_16".to_string(), nonce: 35856, hash: [0u8; 32] },
        )
    }

    #[test]
    fn the_onion_form_shape_carries_no_manual_action() {
        let (challenge, sol) = a_solved_challenge();
        let fields = submit_fields(ONION_FORM_PAGE, "/", &challenge, &sol);
        assert!(!fields.iter().any(|(name, _)| name == "manual_action"), "the onion's endpoint refuses a field its form does not carry");
        assert!(fields.contains(&("nonce".to_string(), "35856".to_string())));
        assert!(fields.contains(&("salt".to_string(), "abc_1_16".to_string())));
        assert!(fields.contains(&("difficulty".to_string(), "16".to_string())));
        assert!(fields.contains(&("redirect".to_string(), "/".to_string())));
    }

    #[test]
    fn the_clearnet_form_shape_keeps_manual_action() {
        let (challenge, sol) = a_solved_challenge();
        let fields = submit_fields(CLEARNET_FORM_PAGE, "/", &challenge, &sol);
        assert!(fields.contains(&("manual_action".to_string(), "solve".to_string())));
        assert!(fields.contains(&("nonce".to_string(), "35856".to_string())));
    }

    #[test]
    fn a_page_with_no_form_falls_back_to_the_usual_shape() {
        let (challenge, sol) = a_solved_challenge();
        let fields = submit_fields("<html><body>no form here</body></html>", "/", &challenge, &sol);
        assert_eq!(
            fields,
            vec![
                ("manual_action".to_string(), "solve".to_string()),
                ("salt".to_string(), "abc_1_16".to_string()),
                ("difficulty".to_string(), "16".to_string()),
                ("redirect".to_string(), "/".to_string()),
                ("nonce".to_string(), "35856".to_string()),
            ]
        );
    }
}