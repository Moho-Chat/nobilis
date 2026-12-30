//! The bandwidth check both Tartarus products offer: a test file of some tens
//! of megabytes streamed down a websocket as binary frames, then a proof that
//! the client actually received and hashed every frame.
//!
//! The socket is `wss://<host>/.ttrs/captcha/bandwidth?token=<token>&proof=sha256`.
//! The server streams the file; when it is done it sends `{"status":"verify"}`,
//! and the client answers with `{"proof": <hex>}`, where the proof is the
//! SHA-256 of the concatenation of the SHA-256 of each binary frame, in order.
//! The server then answers `{"status":"ok","token":<receipt>,"next":...}` -
//! the receipt goes back with the challenge that offered the check - or
//! `{"status":"fail","message":...}`.
//!
//! The gate ([`super::pow`]) and the login captcha ([`super::captcha`]) both
//! reach here, over whichever network stack the client rides: the web helper's
//! Chromium socket when the client is browser-routed (the way the chat socket
//! is reached), or a socket of our own over the account's transport when it is
//! not.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::Message;

use super::http::{CookieJar, HttpClient};

/// What the check ended with: the receipt token and whatever the server says
/// comes next ("complete" for the captcha, "challenge" for the gate).
pub type Receipt = (String, String);

/// Runs the check and returns the receipt.
pub async fn receipt(http: &HttpClient, host: &str, token: &str, size: u64, timeout_secs: Option<u64>) -> Result<Receipt> {
    let url = format!("wss://{host}/.ttrs/captcha/bandwidth?token={}&proof=sha256", super::http::percent_encode(token));
    let limit = Duration::from_secs(timeout_secs.unwrap_or(120).max(30));
    if let Some(route) = http.browser_route() {
        helper_receipt(&url, host, size, limit, route.proxy.as_deref(), &http.jar).await
    } else {
        direct_receipt(http, &url, host, size, limit).await
    }
}

/// The check over the web helper, on Chromium's network stack with the
/// site's cookies.
async fn helper_receipt(url: &str, host: &str, size: u64, limit: Duration, proxy: Option<&str>, jar: &CookieJar) -> Result<Receipt> {
    let cookies: Vec<crate::net::webhelper::Cookie> = jar
        .snapshot()
        .into_iter()
        .map(|(name, value)| crate::net::webhelper::Cookie { name, value, path: "/".into() })
        .collect();
    let mut ws = crate::net::webhelper::ws_open(url, &[], &format!("https://{host}/robots.txt"), &cookies, proxy)
        .await
        .context("opening the bandwidth socket")?;
    let mut sender = ws.sender();
    let mut run = Run::new(size);
    loop {
        if run.elapsed() > limit {
            bail!("the bandwidth check ran out of time{}{}", run.got(), run.where_it_was());
        }
        let event = match ws.next().await {
            Some(event) => event,
            None => bail!("the web helper went away mid-check"),
        };
        match event {
            crate::net::webhelper::WsEvent::Open => {}
            crate::net::webhelper::WsEvent::Binary(bytes) => run.frame(&bytes),
            crate::net::webhelper::WsEvent::Message(text) => {
                if let Some(receipt) = run.answer(&text, &mut sender).await? {
                    return Ok(receipt);
                }
            }
            crate::net::webhelper::WsEvent::Closed(code, reason) => bail!("the bandwidth socket closed ({code} {reason}){}", run.where_it_was()),
        }
    }
}

/// The check over a socket of our own, on the account's transport. The token
/// in the query is what binds the check - the server's own client sends no
/// cookies on this socket either.
async fn direct_receipt(http: &HttpClient, url: &str, host: &str, size: u64, limit: Duration) -> Result<Receipt> {
    let stream = http.transport().connect(host, 443, true).await.context("connecting for the bandwidth check")?;
    let (mut socket, _response) = tokio_tungstenite::client_async(url, stream).await.context("the bandwidth socket's handshake")?;
    let mut run = Run::new(size);
    loop {
        let remaining = limit.saturating_sub(run.elapsed());
        let event = match tokio::time::timeout(remaining, socket.next()).await {
            Ok(Some(Ok(event))) => event,
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(None) => bail!("the bandwidth socket ended{}{}", run.got(), run.where_it_was()),
            Err(_) => bail!("the bandwidth check ran out of time{}{}", run.got(), run.where_it_was()),
        };
        match event {
            Message::Binary(bytes) => run.frame(&bytes),
            Message::Text(text) => {
                if let Some(receipt) = run.answer(&text, &mut socket).await? {
                    return Ok(receipt);
                }
            }
            Message::Close(frame) => bail!("the bandwidth socket closed{}{}", frame.map(|f| format!(" ({f})")).unwrap_or_default(), run.where_it_was()),
            Message::Ping(_) | Message::Pong(_) => {}
            // The handshake's own answer and anything exotic: nothing to do.
            _ => {}
        }
    }
}

/// One check in progress: the frames' digests, the clock, and the proof to
/// send when the server asks for it.
struct Run {
    size: u64,
    started: Instant,
    frames: Vec<[u8; 32]>,
    got: u64,
    sent: bool,
}

impl Run {
    fn new(size: u64) -> Self {
        Self { size, started: Instant::now(), frames: Vec::new(), got: 0, sent: false }
    }

    fn frame(&mut self, bytes: &[u8]) {
        self.frames.push(Sha256::digest(bytes).into());
        self.got += bytes.len() as u64;
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn got(&self) -> String {
        format!(" after {} of {} bytes", self.got, self.size)
    }

    fn where_it_was(&self) -> String {
        self.got()
    }

    /// One text frame from the server: the verify prompt is answered with the
    /// proof, anything else that carries a token ends the check. `None` means
    /// keep reading.
    async fn answer(&mut self, text: &str, sender: &mut impl SendProof) -> Result<Option<Receipt>> {
        let Ok(msg) = serde_json::from_str::<Value>(text) else { return Ok(None) };
        if msg["status"].as_str() == Some("fail") {
            bail!("the bandwidth check failed: {}", msg["message"].as_str().unwrap_or("no reason given"));
        }
        if msg["status"].as_str() == Some("verify") && !self.sent {
            self.sent = true;
            let mut joined = Vec::with_capacity(self.frames.len() * 32);
            for digest in &self.frames {
                joined.extend_from_slice(digest);
            }
            let proof = hex::encode(Sha256::digest(&joined));
            sender.proof(&serde_json::json!({ "proof": proof }).to_string()).await?;
            return Ok(None);
        }
        if let Some(token) = msg["token"].as_str() {
            return Ok(Some((token.to_string(), msg["next"].as_str().unwrap_or_default().to_string())));
        }
        Ok(None)
    }
}

/// Whatever can carry the proof back: the helper's sender or our own socket.
trait SendProof {
    fn proof<'a>(&'a mut self, text: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;
}

impl SendProof for crate::net::webhelper::WsSender {
    fn proof<'a>(&'a mut self, text: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.send(text) })
    }
}

impl SendProof for tokio_tungstenite::WebSocketStream<crate::net::tor::BoxStream> {
    fn proof<'a>(&'a mut self, text: &'a str) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.feed(Message::Text(text.into())).await.context("sending the bandwidth proof") })
    }
}