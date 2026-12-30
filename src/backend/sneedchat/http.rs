//! A small HTTP/1.1 client that rides our [`Transport`].
//!
//! Ported from sneedchat-rs's `net/http.rs`
//! (<https://gitgud.io/jcmoon/sneedchat-rs>). `reqwest` (already used by
//! `backend/discord/http.rs`) cannot use an in-process Arti stream as its
//! connector - it only knows how to dial its own connector or a SOCKS5
//! proxy *URL* - so rather than run two different transport stacks for this
//! one backend, hyper is driven directly. The surface needed is small: GET
//! and form POST, redirects, and a cookie jar shared with the websocket
//! handshake.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::header::{HeaderValue, LOCATION, SET_COOKIE};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;

use crate::net::body::{self, Limit};
use crate::net::tor::Transport;

/// How long a transfer measured in megabytes may take - an upload, a shared
/// video, or the gate's bandwidth test file.
const LONG_TRANSFER: Duration = Duration::from_secs(15 * 60);

/// What is taken of a page or an API's answer, in the web helper's usual time.
const SHORT_ANSWER: Limit = Limit::new(body::ANSWER.bytes, Duration::from_secs(60));
/// The same, of what a long transfer is answered with.
const LONG_ANSWER: Limit = Limit::new(body::ANSWER.bytes, LONG_TRANSFER);
/// An avatar, an emoticon, a picture posted on the forum.
const PICTURE: Limit = Limit::new(body::ANSWER.bytes, Duration::from_secs(60));
/// A file the chat hosts, held whole while its bytes are looked at.
const SHARED_FILE: Limit = Limit::new(body::HELD_FILE.bytes, LONG_TRANSFER);

/// Cookie store shared between HTTP requests and the websocket upgrade.
///
/// Deliberately simple: a jar is one site's, so attributes beyond name/value
/// aren't tracked. What makes that safe is that it is only ever that site's:
/// its cookies are the sign-in, and they go to, and are taken from, the site's
/// own host and the hosts under it (`uploads.`, `no-cookie.`), by the scheme
/// the site is reached by, and nowhere else - see `belongs`. Ordering is stable so the
/// `Cookie` header doesn't churn between requests, which would otherwise
/// look like a shifting client fingerprint to the site's anti-bot gate.
#[derive(Clone)]
pub struct CookieJar {
    /// Nothing, for an address that could not be read: such a jar gives its cookies to nobody.
    site: Option<Arc<Site>>,
    inner: Arc<Mutex<HashMap<String, String>>>,
}

struct Site {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl CookieJar {
    /// An empty jar for the site at `base` (`https://kiwifarms.st`).
    pub fn for_site(base: &str) -> Self {
        let site = url::Url::parse(base).ok().and_then(|u| {
            let host = u.host_str()?.trim_end_matches('.');
            let host = host.strip_prefix("www.").unwrap_or(host).to_ascii_lowercase();
            Some(Arc::new(Site { scheme: u.scheme().to_string(), host, port: u.port_or_known_default() }))
        });
        Self { site, inner: Default::default() }
    }

    /// Whether an address is the site's own: its host or one under it, by the same scheme and port.
    pub fn belongs(&self, url: &url::Url) -> bool {
        let (Some(site), Some(host)) = (&self.site, url.host_str()) else { return false };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let own = host == site.host || host.strip_suffix(&site.host).is_some_and(|sub| sub.ends_with('.'));
        own && url.scheme() == site.scheme && url.port_or_known_default() == site.port
    }

    pub fn set(&self, name: &str, value: &str) {
        self.inner.lock().unwrap().insert(name.to_string(), value.to_string());
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.inner.lock().unwrap().get(name).cloned()
    }

    pub fn remove(&self, name: &str) {
        self.inner.lock().unwrap().remove(name);
    }

    /// Copy the jar out, for persisting a logged-in session between runs.
    pub fn snapshot(&self) -> std::collections::BTreeMap<String, String> {
        self.inner.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// Merge saved cookies in, skipping empty saved values.
    pub fn restore(&self, saved: impl IntoIterator<Item = (String, String)>) {
        let mut jar = self.inner.lock().unwrap();
        for (k, v) in saved {
            if !v.is_empty() {
                jar.insert(k, v);
            }
        }
    }

    /// Takes in the `Set-Cookie`s of an answer from `url`, if that is the site.
    ///
    /// Deletions first, then values. The jar keys by name alone, and a site
    /// may set a cookie at one path and delete one of the same name at another
    /// in the same answer - Ephyra's `POST /chat/v1/sessions` does exactly
    /// that - and applied in order, the deletion would throw away the value
    /// just set.
    pub fn absorb_from(&self, url: &url::Url, headers: &hyper::HeaderMap) {
        if !self.belongs(url) {
            return;
        }
        let mut sets = Vec::new();
        let mut removals = Vec::new();
        for hv in headers.get_all(SET_COOKIE) {
            let Ok(s) = hv.to_str() else { continue };
            let Some(pair) = s.split(';').next() else { continue };
            if let Some((k, v)) = pair.split_once('=') {
                let (k, v) = (k.trim().to_string(), v.trim().to_string());
                if v.is_empty() {
                    removals.push(k);
                } else {
                    sets.push((k, v));
                }
            }
        }
        let mut jar = self.inner.lock().unwrap();
        for k in removals {
            jar.remove(&k);
        }
        for (k, v) in sets {
            jar.insert(k, v);
        }
    }

    /// The `Cookie` header for a request to `url`, or `None` when the jar is
    /// empty or that is not the site.
    pub fn header_for(&self, url: &url::Url) -> Option<String> {
        if !self.belongs(url) {
            return None;
        }
        let jar = self.inner.lock().unwrap();
        if jar.is_empty() {
            return None;
        }
        let mut pairs: Vec<_> = jar.iter().map(|(k, v)| format!("{k}={v}")).collect();
        pairs.sort();
        Some(pairs.join("; "))
    }
}

pub struct Response {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: String,
}

#[derive(Clone)]
pub struct HttpClient {
    transport: Transport,
    pub jar: CookieJar,
    user_agent: String,
    /// Through the web helper rather than a socket of our own - for a site
    /// whose gate admits only a browser's network stack - and by which proxy,
    /// if any (see net/webhelper.rs). The jar stays here either way.
    browser: Option<BrowserRoute>,
}

/// How a browser-routed client reaches the site: directly, or by a SOCKS5
/// proxy (`socks5://host:port`), which is how Tor is reached from Chromium.
#[derive(Clone, Debug, Default)]
pub struct BrowserRoute {
    pub proxy: Option<String>,
}

impl HttpClient {
    pub fn new(transport: Transport, jar: CookieJar, user_agent: String) -> Self {
        Self { transport, jar, user_agent, browser: None }
    }

    /// A client whose requests the web helper makes, on Chromium's stack.
    pub fn via_browser(route: BrowserRoute, jar: CookieJar, user_agent: String) -> Self {
        Self { transport: Transport::Direct, jar, user_agent, browser: Some(route) }
    }

    pub fn browser_route(&self) -> Option<&BrowserRoute> {
        self.browser.as_ref()
    }

    /// The transport requests ride when the client is not browser-routed.
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Lets the site's gate run in a browser page and keeps the clearance it
    /// hands out. Only for a browser-routed client: the clearance is honoured
    /// from no other network stack.
    pub async fn clear_gate_in_browser(&self, url: &str) -> Result<()> {
        let route = self.browser.as_ref().context("only a browser-routed client can clear the gate this way")?;
        if !self.jar.belongs(&url::Url::parse(url)?) {
            bail!("the gate in the way is not the site's own");
        }
        let cookies: Vec<crate::net::webhelper::Cookie> = self
            .jar
            .snapshot()
            .into_iter()
            .map(|(name, value)| crate::net::webhelper::Cookie { name, value, path: "/".into() })
            .collect();
        let after = crate::net::webhelper::clear_gate(url, &cookies, route.proxy.as_deref()).await?;
        for c in after {
            if !c.value.is_empty() {
                self.jar.set(&c.name, &c.value);
            }
        }
        Ok(())
    }

    pub async fn get(&self, url: &str) -> Result<Response> {
        self.send(Method::GET, url, None).await
    }

    /// POST an `application/x-www-form-urlencoded` body.
    pub async fn post_form(&self, url: &str, fields: &[(&str, &str)]) -> Result<Response> {
        let body = encode_form(fields);
        self.send(Method::POST, url, Some(body)).await
    }

    /// Send exactly one request, without following redirects. Useful when
    /// the redirect itself is the thing being read (e.g. a login POST's
    /// 303, which encodes success/failure/2FA in its `Location`).
    pub async fn send_no_redirect(&self, method: Method, url: &str, body: Option<String>) -> Result<Response> {
        self.send_once(method, url, body).await
    }

    /// Where a redirect leads, if it may be followed. Within the site it may; to somewhere else it may only when that is
    /// https and, as written, on the open internet, and then nothing of the site's goes along (see `CookieJar`).
    fn next_hop(&self, from: &str, location: &str) -> Result<String> {
        let next = url::Url::parse(from)?.join(location)?;
        if !self.jar.belongs(&next) {
            crate::net::address::check(&next, true).context("the site redirected somewhere that is not followed")?;
        }
        Ok(next.to_string())
    }

    /// Send a request, following up to 5 redirects.
    pub async fn send(&self, method: Method, url: &str, body: Option<String>) -> Result<Response> {
        let mut url = url.to_string();
        let mut method = method;
        let mut body = body;

        for _ in 0..5 {
            let resp = self.send_once(method.clone(), &url, body.clone()).await?;
            let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::OK);
            if !status.is_redirection() {
                return Ok(resp);
            }
            let Some(loc) = resp.headers.get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Ok(resp);
            };
            url = self.next_hop(&url, loc)?;
            // Per RFC 9110, 303 (and in practice 301/302) turn POST into GET.
            if matches!(status, StatusCode::SEE_OTHER | StatusCode::FOUND | StatusCode::MOVED_PERMANENTLY) {
                method = Method::GET;
                body = None;
            }
        }
        bail!("too many redirects")
    }

    /// Fetch raw bytes rather than text - for anything that isn't UTF-8,
    /// like an avatar image. `Response.body` is a `String` and would
    /// corrupt binary data via lossy UTF-8 conversion, so this bypasses it
    /// entirely. Follows redirects the same way `send()` does.
    pub async fn get_bytes(&self, url: &str) -> Result<(u16, Bytes)> {
        self.get_bytes_within(url, PICTURE).await
    }

    /// As [`Self::get_bytes`], for a file that may be large - a video over Tor takes
    /// minutes, not the web helper's usual minute.
    pub async fn get_file_bytes(&self, url: &str) -> Result<(u16, Bytes)> {
        self.get_bytes_within(url, SHARED_FILE).await
    }

    async fn get_bytes_within(&self, url: &str, limit: Limit) -> Result<(u16, Bytes)> {
        let mut url = url.to_string();
        for _ in 0..5 {
            let (status, headers, bytes) = self.send_once_raw_bytes_for(Method::GET, &url, None, None, &[], None, limit).await?;
            let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            if !status_code.is_redirection() {
                return Ok((status, bytes));
            }
            let Some(loc) = headers.get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Ok((status, bytes));
            };
            url = self.next_hop(&url, loc)?;
        }
        bail!("too many redirects")
    }

    /// POST a form, answering with the response as raw bytes rather than
    /// text. The gate's bandwidth stage answers a solved challenge with a
    /// ~20 MB binary file whose SHA-256 is the proof; `Response.body`'s
    /// lossy UTF-8 conversion would corrupt it. Not redirected: the file
    /// (or the rejection) is the answer.
    pub async fn post_form_bytes(&self, url: &str, fields: &[(&str, &str)]) -> Result<(u16, hyper::HeaderMap, Bytes)> {
        let body = encode_form(fields);
        self.send_once_raw_bytes_for(Method::POST, url, Some(Bytes::from(body)), Some("application/x-www-form-urlencoded"), &[], None, LONG_ANSWER).await
    }

    /// One request with a body of a stated type and any extra headers - the
    /// chat's own API, which takes JSON and is asked for JSON. Not redirected:
    /// an API that answers with a redirect has said no.
    pub async fn request(&self, method: Method, url: &str, body: Option<String>, content_type: Option<&str>, extra_headers: &[(&str, &str)]) -> Result<Response> {
        let (status, headers, bytes) = self.send_once_raw_bytes(method, url, body.map(Bytes::from), content_type, extra_headers, None).await?;
        Ok(Response { status, headers, body: String::from_utf8_lossy(&bytes).into_owned() })
    }

    /// Like `request`, for a body that is bytes rather than text - a file.
    ///
    /// `progress` hears how much of the body has gone out, as it goes; a long
    /// upload also gets a long wait rather than the helper's default.
    pub async fn request_bytes(&self, method: Method, url: &str, body: Bytes, content_type: &str, extra_headers: &[(&str, &str)], progress: Option<crate::net::webhelper::UploadFn>) -> Result<Response> {
        let (status, headers, bytes) = self.send_once_raw_bytes(method, url, Some(body), Some(content_type), extra_headers, progress).await?;
        Ok(Response { status, headers, body: String::from_utf8_lossy(&bytes).into_owned() })
    }

    async fn send_once(&self, method: Method, url: &str, body: Option<String>) -> Result<Response> {
        let (status, headers, bytes) = self.send_once_raw(method, url, body).await?;
        Ok(Response { status, headers, body: String::from_utf8_lossy(&bytes).into_owned() })
    }

    async fn send_once_raw(&self, method: Method, url: &str, body: Option<String>) -> Result<(u16, hyper::HeaderMap, Bytes)> {
        let content_type = body.is_some().then_some("application/x-www-form-urlencoded");
        self.send_once_raw_bytes(method, url, body.map(Bytes::from), content_type, &[], None).await
    }

    /// The actual connect/handshake/send/read path everything else in this
    /// client funnels through - `send_once_raw` (string bodies, always
    /// form-urlencoded), `post_multipart_file` and `post_multipart` (raw
    /// file bytes, a caller-supplied `multipart/form-data; boundary=...`
    /// content type) are all thin wrappers over this. `extra_headers` is
    /// for a target site that needs something beyond this client's normal
    /// browser-like profile - postimg.cc's upload endpoint 403s an
    /// otherwise-identical request missing `Origin`/`Referer`, which
    /// Sneedchat's own site never needs, so it isn't part of the fixed
    /// header set below.
    async fn send_once_raw_bytes(&self, method: Method, url: &str, body: Option<Bytes>, content_type: Option<&str>, extra_headers: &[(&str, &str)], progress: Option<crate::net::webhelper::UploadFn>) -> Result<(u16, hyper::HeaderMap, Bytes)> {
        // A file takes as long as it takes: minutes, not the helper's usual one.
        let limit = if progress.is_some() { LONG_ANSWER } else { SHORT_ANSWER };
        self.send_once_raw_bytes_for(method, url, body, content_type, extra_headers, progress, limit).await
    }

    /// [`Self::send_once_raw_bytes`] with how much of an answer is taken, and
    /// how long it may take, stated: a download of tens of megabytes over Tor
    /// outlasts the usual.
    #[allow(clippy::too_many_arguments)]
    async fn send_once_raw_bytes_for(&self, method: Method, url: &str, body: Option<Bytes>, content_type: Option<&str>, extra_headers: &[(&str, &str)], progress: Option<crate::net::webhelper::UploadFn>, limit: Limit) -> Result<(u16, hyper::HeaderMap, Bytes)> {
        let parsed = url::Url::parse(url).context("that is not an address")?;
        let host = parsed.host_str().context("URL has no host")?.to_string();
        let tls = parsed.scheme() == "https";
        let port = parsed.port().unwrap_or(if tls { 443 } else { 80 });

        if let Some(route) = &self.browser {
            // The same request, made by the web helper: our headers, our jar,
            // Chromium's connection.
            let mut headers: Vec<(String, String)> = Vec::new();
            if !extra_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("accept")) {
                headers.push(("Accept".into(), "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into()));
            }
            headers.push(("Accept-Language".into(), "en-US,en;q=0.5".into()));
            if let Some(c) = self.jar.header_for(&parsed) {
                headers.push(("Cookie".into(), c));
            }
            if let Some(ct) = content_type {
                headers.push(("Content-Type".into(), ct.into()));
            }
            for (k, v) in extra_headers {
                headers.push(((*k).into(), (*v).into()));
            }
            let resp = crate::net::webhelper::request(method.as_str(), parsed.as_str(), &headers, body.as_deref(), route.proxy.as_deref(), limit, progress).await?;
            self.jar.absorb_from(&parsed, &resp.headers);
            return Ok((resp.status, resp.headers, resp.body));
        }

        let stream = self.transport.connect(&host, port, tls).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.context("HTTP handshake")?;
        // The connection future drives IO; it ends when the response is done.
        let conn_task = tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::debug!("http connection closed: {e}");
            }
        });

        let path = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        // Header set and order are kept stable and browser-like; the site's
        // anti-bot gate fingerprints clients partly on their header profile.
        let mut req = Request::builder()
            .method(method.clone())
            .uri(&path)
            .header("Host", host_header(&host, port, tls))
            .header("User-Agent", &self.user_agent)
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
            .header("Accept-Language", "en-US,en;q=0.5")
            .header("Accept-Encoding", "identity")
            .header("Connection", "close");

        if let Some(c) = self.jar.header_for(&parsed) {
            req = req.header("Cookie", HeaderValue::from_str(&c)?);
        }
        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        }
        for (name, value) in extra_headers {
            req = req.header(*name, HeaderValue::from_str(value)?);
        }

        let body: BoxBody<Bytes, std::io::Error> = match (body, progress) {
            // Handed over in pieces so each can be counted as it is taken.
            (Some(bytes), Some(progress)) => {
                let total = bytes.len() as u64;
                let mut sent = 0u64;
                let pieces: Vec<Bytes> = bytes.chunks(64 * 1024).map(Bytes::copy_from_slice).collect();
                BodyExt::boxed(StreamBody::new(futures::stream::iter(pieces.into_iter().map(move |piece| {
                    sent += piece.len() as u64;
                    progress(sent, total);
                    Ok::<_, std::io::Error>(Frame::data(piece))
                }))))
            }
            (body, _) => BodyExt::boxed(Full::new(body.unwrap_or_default()).map_err(|never| match never {})),
        };
        let req = req.body(body).context("building request")?;

        let resp = sender.send_request(req).await.context("sending request")?;
        self.jar.absorb_from(&parsed, resp.headers());

        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        tracing::trace!(status, location = ?headers.get(hyper::header::LOCATION), "{} {url}", method.as_str());
        let read = crate::net::body::read_body(resp.into_body(), limit).await;
        conn_task.abort();

        Ok((status, headers, Bytes::from(read.context("reading response body")?)))
    }

    /// POSTs an arbitrary mix of plain fields and one file as a single
    /// `multipart/form-data` request (postimg.cc's upload needs `gallery`/
    /// `optsize`/`expire`/`numfiles`/`upload_session` alongside the file
    /// itself - see backend/sneedchat/mod.rs's send_attachment).
    /// `extra_headers` threads straight through to send_once_raw_bytes.
    pub async fn post_multipart(&self, url: &str, fields: &[MultipartField<'_>], extra_headers: &[(&str, &str)]) -> Result<(u16, Bytes)> {
        let boundary = format!("nobilis{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());

        let mut body = Vec::new();
        for field in fields {
            match field {
                MultipartField::Text { name, value } => {
                    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
                }
                MultipartField::File { name, file_name, content_type, bytes } => {
                    let safe_name = sanitize_upload_filename(file_name);
                    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{safe_name}\"\r\nContent-Type: {content_type}\r\n\r\n").as_bytes());
                    body.extend_from_slice(bytes);
                    body.extend_from_slice(b"\r\n");
                }
            }
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let content_type_header = format!("multipart/form-data; boundary={boundary}");

        let mut url = url.to_string();
        let mut body_opt = Some(Bytes::from(body));
        for _ in 0..5 {
            let (status, headers, resp_bytes) = self.send_once_raw_bytes(Method::POST, &url, body_opt.take(), Some(&content_type_header), extra_headers, None).await?;
            let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            if !status_code.is_redirection() {
                return Ok((status, resp_bytes));
            }
            let Some(loc) = headers.get(LOCATION).and_then(|v| v.to_str().ok()) else {
                return Ok((status, resp_bytes));
            };
            url = self.next_hop(&url, loc)?;
        }
        bail!("too many redirects")
    }
}

/// One part of a `post_multipart` body.
pub enum MultipartField<'a> {
    Text { name: &'a str, value: &'a str },
    File { name: &'a str, file_name: &'a str, content_type: &'a str, bytes: &'a Bytes },
}

/// Restricted to a safe character set rather than trusted verbatim - this
/// lands inside a raw `Content-Disposition` header value, and while a
/// locally-picked file's own name isn't attacker-controlled in any
/// meaningful sense here, there's no reason to let a stray quote or
/// newline in an unusual filename corrupt the header. Never empty - falls
/// back to a generic name so the multipart part always has *a* filename.
fn sanitize_upload_filename(file_name: &str) -> String {
    let safe: String = file_name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).collect();
    if safe.is_empty() {
        "upload".to_string()
    } else {
        safe
    }
}

/// Omit the port when it's the default for the scheme, as browsers do.
fn host_header(host: &str, port: u16, tls: bool) -> String {
    let default = if tls { 443 } else { 80 };
    if port == default {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// Encode fields as `application/x-www-form-urlencoded`.
pub(super) fn encode_form(fields: &[(&str, &str)]) -> String {
    fields.iter().map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v))).collect::<Vec<_>>().join("&")
}

/// Percent-encode for `application/x-www-form-urlencoded`.
pub(super) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jar_seeds_and_renders_stable_header() {
        let jar = CookieJar::for_site("https://kiwifarms.st");
        let site = url::Url::parse("https://kiwifarms.st/").unwrap();
        jar.set("xf_user", "abc");
        jar.set("xf_session", "def");
        jar.set("xf_csrf", "ghi");
        let h = jar.header_for(&site).unwrap();
        assert_eq!(h, "xf_csrf=ghi; xf_session=def; xf_user=abc");
        assert_eq!(h, jar.header_for(&site).unwrap());
        assert_eq!(jar.get("xf_user").as_deref(), Some("abc"));
    }

    #[test]
    fn empty_jar_has_no_header() {
        assert!(CookieJar::for_site("https://kiwifarms.st").header_for(&url::Url::parse("https://kiwifarms.st/").unwrap()).is_none());
    }

    /// Finding D2: the cookies are the sign-in.
    #[test]
    fn the_cookies_are_the_sites_alone() {
        let jar = CookieJar::for_site("https://kiwifarms.st");
        jar.set("xf_user", "abc");
        let given = |url: &str| jar.header_for(&url::Url::parse(url).unwrap()).is_some();
        for own in ["https://kiwifarms.st/a", "https://KIWIFARMS.st./a", "https://uploads.kiwifarms.st/data/x", "https://www.kiwifarms.st/"] {
            assert!(given(own), "{own}");
        }
        for other in [
            "https://example.org/",
            "http://kiwifarms.st/",
            "https://kiwifarms.st:8443/",
            "https://notkiwifarms.st/",
            "https://kiwifarms.st.example.org/",
            "https://kiwifarms.st@example.org/",
            "https://example.org/kiwifarms.st",
            "https://example.org\\kiwifarms.st/",
        ] {
            assert!(!given(other), "{other}");
        }
        // One made for no readable address gives them to nobody.
        let lost = CookieJar::for_site("");
        lost.set("xf_user", "abc");
        assert!(lost.header_for(&url::Url::parse("https://kiwifarms.st/").unwrap()).is_none());
    }

    #[test]
    fn another_site_sets_no_cookie_here() {
        let jar = CookieJar::for_site("https://kiwifarms.st");
        let mut headers = hyper::HeaderMap::new();
        headers.append(SET_COOKIE, "xf_session=theirs; Path=/".parse().unwrap());
        jar.absorb_from(&url::Url::parse("https://example.org/").unwrap(), &headers);
        assert_eq!(jar.get("xf_session"), None);
        jar.absorb_from(&url::Url::parse("https://uploads.kiwifarms.st/").unwrap(), &headers);
        assert_eq!(jar.get("xf_session").as_deref(), Some("theirs"));
    }

    /// A server that writes down what it was asked and answers with `head`.
    async fn listening(head: String) -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (at, asked) = (listener.local_addr().unwrap(), Arc::new(Mutex::new(Vec::new())));
        let heard = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                heard.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let _ = socket.write_all(format!("{head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
            }
        });
        (at, asked)
    }

    /// Against two real servers: what the site is sent, and what somewhere it points to is.
    #[tokio::test]
    async fn the_sign_in_does_not_follow_a_redirect_off_the_site() {
        let (elsewhere, elsewhere_asked) = listening("HTTP/1.1 200 OK\r\nSet-Cookie: xf_session=theirs".into()).await;
        let (site, site_asked) = listening(format!("HTTP/1.1 302 Found\r\nLocation: http://{elsewhere}/x\r\nSet-Cookie: xf_csrf=ours")).await;
        let jar = CookieJar::for_site(&format!("http://{site}"));
        jar.set("xf_user", "secret");
        let http = HttpClient::new(Transport::Direct, jar.clone(), "t".into());

        assert!(http.get(&format!("http://{site}/")).await.is_err(), "not https, and on this machine");
        assert!(http.get_bytes(&format!("http://{site}/")).await.is_err());
        assert!(site_asked.lock().unwrap().iter().all(|r| r.contains("cookie: ") && r.contains("xf_user=secret")));
        assert!(elsewhere_asked.lock().unwrap().is_empty(), "the redirect was followed");
        assert_eq!(jar.get("xf_csrf").as_deref(), Some("ours"));

        // Asked for outright, it is told nothing and sets nothing.
        http.send_no_redirect(Method::GET, &format!("http://{elsewhere}/x"), None).await.unwrap();
        assert_eq!(elsewhere_asked.lock().unwrap().len(), 1);
        assert!(!elsewhere_asked.lock().unwrap()[0].contains("cookie"));
        assert_eq!(jar.get("xf_session"), None);
    }

    /// Finding D5, on this client's own road to a server.
    #[tokio::test]
    async fn an_endless_answer_is_given_up_on() {
        let at = crate::net::body::serving("HTTP/1.1 200 OK", vec![b'x'; 64 * 1024], None).await;
        let http = HttpClient::new(Transport::Direct, CookieJar::for_site(&format!("http://{at}")), "t".into());
        let limit = Limit::new(1024 * 1024, Duration::from_secs(20));
        let read = http.get_bytes_within(&format!("http://{at}/"), limit).await;
        assert!(format!("{:#}", read.unwrap_err()).contains("larger than 1 MB"));
    }

    #[test]
    fn host_header_hides_default_ports() {
        assert_eq!(host_header("a.onion", 80, false), "a.onion");
        assert_eq!(host_header("x.st", 443, true), "x.st");
        assert_eq!(host_header("x.st", 9443, true), "x.st:9443");
    }

    #[test]
    fn sanitizes_a_normal_filename_unchanged() {
        assert_eq!(sanitize_upload_filename("photo-2026_08.PNG"), "photo-2026_08.PNG");
    }

    #[test]
    fn strips_quotes_and_whitespace_from_a_filename() {
        assert_eq!(sanitize_upload_filename("my \"cool\" pic.png"), "mycoolpic.png");
    }

    #[test]
    fn falls_back_to_a_generic_name_when_nothing_survives() {
        assert_eq!(sanitize_upload_filename("😀😀😀"), "upload");
        assert_eq!(sanitize_upload_filename(""), "upload");
    }

    #[test]
    fn form_encoding_escapes_reserved_characters() {
        assert_eq!(encode_form(&[("a b", "c&d"), ("n", "1+2")]), "a+b=c%26d&n=1%2B2");
    }

    #[test]
    fn redirects_resolve_relative_locations() {
        let http = HttpClient::new(Transport::Direct, CookieJar::for_site("https://h.onion"), "t".into());
        assert_eq!(http.next_hop("https://h.onion/a/b", "/c").unwrap(), "https://h.onion/c");
        assert_eq!(http.next_hop("https://h.onion/a/b", "https://o.example/x").unwrap(), "https://o.example/x");
        for no in ["http://o.example/x", "https://127.0.0.1/x", "https://localhost/x", "file:///etc/passwd", "http://h.onion/x"] {
            assert!(http.next_hop("https://h.onion/a/b", no).is_err(), "{no}");
        }
    }
}
