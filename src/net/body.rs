//! Reading what a server sent, up to a limit.
//!
//! A response's body is as long as whoever sent it makes it, and its `Content-Length` is only what they say. Read whole
//! into memory with no limit, one endless answer takes the daemon down and every connected service with it. So a body is
//! read here and nowhere else: counted as it arrives, stopped the moment it is more than the use it is for allows, and
//! given up on when it stops moving or takes longer than such a thing ever does.
//!
//! `reqwest`'s own `bytes`, `text` and `json` are refused by Clippy (see clippy.toml), so that a new caller finds its
//! way here.
// Some of its users come in the commits after the one that added it.
#![allow(dead_code)]

use crate::files::Partial;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::time::Duration;

const MB: u64 = 1024 * 1024;

/// How much of a body is taken, and how long it may take altogether.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub bytes: u64,
    pub within: Duration,
}

impl Limit {
    pub const fn new(bytes: u64, within: Duration) -> Self {
        Self { bytes, within }
    }
}

/// A web page read for a title or an address in it.
pub const PAGE: Limit = Limit::new(8 * MB, Duration::from_secs(60));
/// An avatar, an icon, an emote, a link card's picture.
pub const PICTURE: Limit = Limit::new(32 * MB, Duration::from_secs(2 * 60));
/// A service's answer to a request: JSON, a form's page, protobuf.
pub const ANSWER: Limit = Limit::new(64 * MB, Duration::from_secs(5 * 60));
/// An account's whole state in one answer, which for a large Matrix account is hundreds of megabytes.
pub const STATE: Limit = Limit::new(512 * MB, Duration::from_secs(60 * 60));
/// A file somebody shared that has to be held in memory, to be decrypted or looked at before it is kept.
pub const HELD_FILE: Limit = Limit::new(256 * MB, Duration::from_secs(30 * 60));
/// A file somebody shared, written to disk as it arrives. The most any of the services read this way takes is one
/// gigabyte; the caches are swept back to their own sizes afterwards.
pub const FILE: Limit = Limit::new(2048 * MB, Duration::from_secs(4 * 60 * 60));

/// How long a body may send nothing before it is given up on.
const STALLED: Duration = Duration::from_secs(90);
/// How long a server may take to begin its answer.
const TO_BEGIN: Duration = Duration::from_secs(60);

/// Sends a request whose answer may take as long as its body's own limit, rather than as long as its client allows an
/// ordinary call: a client's minute is right for a question and cuts a large file off part of the way. What may still
/// not take long is for the answer to begin.
pub async fn begin(request: reqwest::RequestBuilder) -> Result<reqwest::Response, BodyError> {
    match tokio::time::timeout(TO_BEGIN, request.timeout(FILE.within).send()).await {
        Ok(answer) => answer.map_err(|e| BodyError::Broken(e.without_url().to_string())),
        Err(_) => Err(BodyError::TooSlow),
    }
}

/// Why a body was not read.
#[derive(Debug)]
pub enum BodyError {
    /// More than the limit, in bytes.
    TooLarge(u64),
    TooSlow,
    /// The connection broke off.
    Broken(String),
    NotJson(serde_json::Error),
    /// It could not be written down.
    Disk(std::io::Error),
}

impl std::fmt::Display for BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyError::TooLarge(most) if *most >= MB => write!(f, "that is larger than {} MB", most / MB),
            BodyError::TooLarge(most) => write!(f, "that is larger than {most} bytes"),
            BodyError::TooSlow => f.write_str("the server took too long to send it"),
            BodyError::Broken(why) => write!(f, "the connection failed: {why}"),
            BodyError::NotJson(e) => write!(f, "the answer could not be read: {e}"),
            BodyError::Disk(e) => write!(f, "it could not be kept: {e}"),
        }
    }
}

impl std::error::Error for BodyError {}

/// A response, read a piece at a time.
struct Reader {
    response: reqwest::Response,
    limit: Limit,
    read: u64,
    until: tokio::time::Instant,
}

impl Reader {
    fn new(response: reqwest::Response, limit: Limit) -> Result<Self, BodyError> {
        // What it says of itself, when that is already too much. Not believed when it is not.
        if response.content_length().is_some_and(|n| n > limit.bytes) {
            return Err(BodyError::TooLarge(limit.bytes));
        }
        Ok(Self { response, limit, read: 0, until: tokio::time::Instant::now() + limit.within })
    }

    /// The next piece, or nothing at the end. Counted before it is handed over, so nobody holds more than the limit.
    async fn next(&mut self) -> Result<Option<bytes::Bytes>, BodyError> {
        let patience = self.until.min(tokio::time::Instant::now() + STALLED);
        #[allow(clippy::disallowed_methods)]
        let piece = tokio::time::timeout_at(patience, self.response.chunk()).await.map_err(|_| BodyError::TooSlow)?;
        // Without the address: these are shown and logged, and an address can carry a token.
        let Some(piece) = piece.map_err(|e| BodyError::Broken(e.without_url().to_string()))? else { return Ok(None) };
        self.read += piece.len() as u64;
        if self.read > self.limit.bytes {
            return Err(BodyError::TooLarge(self.limit.bytes));
        }
        Ok(Some(piece))
    }
}

/// Reading a response's body within a limit.
pub trait Bounded: Sized {
    fn read_bytes(self, limit: Limit) -> impl std::future::Future<Output = Result<Vec<u8>, BodyError>> + Send;
    /// Up to `most` bytes from the start, and no complaint if there is more.
    fn read_head(self, most: usize, within: Duration) -> impl std::future::Future<Output = Result<Vec<u8>, BodyError>> + Send;
    /// Written to `path` as it arrives, appearing there only once it is all there. Answers how many bytes it was.
    fn read_to_file(self, path: &Path, limit: Limit) -> impl std::future::Future<Output = Result<u64, BodyError>> + Send;
    /// A service's answer, as text.
    fn read_text(self) -> impl std::future::Future<Output = Result<String, BodyError>> + Send;
    /// A service's answer, as JSON.
    fn read_json<T: DeserializeOwned>(self) -> impl std::future::Future<Output = Result<T, BodyError>> + Send;
}

impl Bounded for reqwest::Response {
    async fn read_bytes(self, limit: Limit) -> Result<Vec<u8>, BodyError> {
        // Room for what it says it is, but no more than a little on its word alone.
        let expected = self.content_length().unwrap_or(0).min(limit.bytes).min(4 * MB) as usize;
        let mut reader = Reader::new(self, limit)?;
        let mut held = Vec::with_capacity(expected);
        while let Some(piece) = reader.next().await? {
            held.extend_from_slice(&piece);
        }
        Ok(held)
    }

    async fn read_head(self, most: usize, within: Duration) -> Result<Vec<u8>, BodyError> {
        let mut reader = Reader { response: self, limit: Limit::new(u64::MAX, within), read: 0, until: tokio::time::Instant::now() + within };
        let mut held = Vec::new();
        while held.len() < most {
            let Some(piece) = reader.next().await? else { break };
            held.extend_from_slice(&piece[..piece.len().min(most - held.len())]);
        }
        Ok(held)
    }

    async fn read_to_file(self, path: &Path, limit: Limit) -> Result<u64, BodyError> {
        let mut reader = Reader::new(self, limit)?;
        let mut file = Partial::create(path).await.map_err(BodyError::Disk)?;
        while let Some(piece) = reader.next().await? {
            file.write(&piece).await.map_err(BodyError::Disk)?;
        }
        file.finish().await.map_err(BodyError::Disk)?;
        Ok(reader.read)
    }

    async fn read_text(self) -> Result<String, BodyError> {
        Ok(String::from_utf8_lossy(&self.read_bytes(ANSWER).await?).into_owned())
    }

    async fn read_json<T: DeserializeOwned>(self) -> Result<T, BodyError> {
        serde_json::from_slice(&self.read_bytes(ANSWER).await?).map_err(BodyError::NotJson)
    }
}

/// A body from a connection of our own (hyper), read within a limit as a response's is.
pub async fn read_body<B>(mut body: B, limit: Limit) -> Result<Vec<u8>, BodyError>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    use http_body_util::BodyExt;
    let until = tokio::time::Instant::now() + limit.within;
    let mut held = Vec::new();
    loop {
        let patience = until.min(tokio::time::Instant::now() + STALLED);
        let frame = tokio::time::timeout_at(patience, body.frame()).await.map_err(|_| BodyError::TooSlow)?;
        let Some(frame) = frame else { return Ok(held) };
        let Ok(piece) = frame.map_err(|e| BodyError::Broken(e.to_string()))?.into_data() else { continue };
        if held.len() as u64 + piece.len() as u64 > limit.bytes {
            return Err(BodyError::TooLarge(limit.bytes));
        }
        held.extend_from_slice(&piece);
    }
}

/// A server on this machine that answers every request with the same bytes, for tests: `head` is the status line and
/// headers without the blank line, and `body` is sent `times` over (or, with `None`, until the other end hangs up).
#[cfg(test)]
pub(crate) async fn serving(head: &'static str, body: Vec<u8>, times: Option<usize>) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = body.clone();
            tokio::spawn(async move {
                let mut asked = [0u8; 4096];
                let _ = socket.read(&mut asked).await;
                let _ = socket.write_all(format!("{head}\r\nConnection: close\r\n\r\n").as_bytes()).await;
                let mut sent = 0;
                while times.is_none_or(|t| sent < t) && socket.write_all(&body).await.is_ok() {
                    sent += 1;
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = "HTTP/1.1 200 OK";

    async fn get(at: std::net::SocketAddr) -> reqwest::Response {
        reqwest::Client::builder().no_proxy().build().unwrap().get(format!("http://{at}/")).send().await.unwrap()
    }

    fn small(bytes: u64) -> Limit {
        Limit::new(bytes, Duration::from_secs(20))
    }

    /// Finding D5: a body with no length given and no end.
    #[tokio::test]
    async fn an_endless_body_is_stopped_at_the_limit() {
        let at = serving(OK, vec![b'x'; 64 * 1024], None).await;
        assert!(matches!(get(at).await.read_bytes(small(MB)).await, Err(BodyError::TooLarge(n)) if n == MB));
        let dir = std::env::temp_dir().join(format!("nobilis-body-{}", std::process::id()));
        let path = dir.join("film.mp4");
        assert!(matches!(get(at).await.read_to_file(&path, small(MB)).await, Err(BodyError::TooLarge(_))));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing of it is left on disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_body_that_says_it_is_too_long_is_not_read_at_all() {
        let at = serving("HTTP/1.1 200 OK\r\nContent-Length: 1048577", vec![b'x'; 16], Some(1)).await;
        assert!(matches!(get(at).await.read_bytes(small(MB)).await, Err(BodyError::TooLarge(_))));
    }

    #[tokio::test]
    async fn a_body_at_the_limit_is_whole_and_one_byte_more_is_not() {
        let at = serving(OK, vec![b'x'; 1000], Some(10)).await;
        assert_eq!(get(at).await.read_bytes(small(10_000)).await.unwrap().len(), 10_000);
        assert!(get(at).await.read_bytes(small(9_999)).await.is_err());
        let dir = std::env::temp_dir().join(format!("nobilis-body-whole-{}", std::process::id()));
        let path = dir.join("a.bin");
        assert_eq!(get(at).await.read_to_file(&path, small(10_000)).await.unwrap(), 10_000);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 10_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_body_that_dribbles_on_is_given_up_on_in_time() {
        // Says there is more than it ever sends, and holds the connection open.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0u8; 4096]).await;
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n").await;
            while socket.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let started = std::time::Instant::now();
        let read = get(at).await.read_bytes(Limit::new(MB, Duration::from_millis(300))).await;
        assert!(matches!(read, Err(BodyError::TooSlow)), "{read:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn only_the_start_of_a_page_is_read_where_only_the_start_is_wanted() {
        let at = serving(OK, vec![b'x'; 64 * 1024], None).await;
        assert_eq!(get(at).await.read_head(100_000, Duration::from_secs(20)).await.unwrap().len(), 100_000);
        let at = serving(OK, b"short".to_vec(), Some(1)).await;
        assert_eq!(get(at).await.read_head(100_000, Duration::from_secs(20)).await.unwrap(), b"short");
    }

    #[tokio::test]
    async fn an_answer_is_read_as_text_and_as_json() {
        let at = serving(OK, b"{\"a\":1}".to_vec(), Some(1)).await;
        assert_eq!(get(at).await.read_json::<serde_json::Value>().await.unwrap()["a"], 1);
        assert_eq!(get(at).await.read_text().await.unwrap(), "{\"a\":1}");
        let at = serving(OK, b"<html>".to_vec(), Some(1)).await;
        assert!(matches!(get(at).await.read_json::<serde_json::Value>().await, Err(BodyError::NotJson(_))));
    }
}
