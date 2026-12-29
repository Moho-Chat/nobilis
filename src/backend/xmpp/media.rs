//! Files and pictures: the ones people share, and the pictures that stand for people.
//!
//! A file is named in the cache by its address when a message mentions it, and fetched when the window looks (so nothing
//! is fetched for a message nobody opens: an address in a message is whatever its sender wants it to be, and fetching it is
//! telling them this client is reading). Only `https` addresses are fetched. The connection is the account's own - through
//! its route, and trusting the authorities the account lists - because the server that stores uploads is usually the
//! account's own server, whatever it is signed by.

use crate::model::Attachment;
use crate::net::address::{OwnServers, Trust};
use crate::net::body::{Bounded as _, Limit};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const MEDIA: &str = "xmpp-media";
pub const AVATARS: &str = "xmpp-avatars";

/// A stable short name for an address (FNV-1a), so the same file is the same cache entry on every run.
pub fn hash(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// What a file's extension is, from its name or its kind.
pub fn extension_of(name: Option<&str>, content_type: Option<&str>) -> &'static str {
    crate::files::cache_extension(name, content_type, "bin")
}

/// The broad kind of a file, from its media type or else its name.
pub fn kind_of(media_type: Option<&str>, name: Option<&str>) -> &'static str {
    let by_type = media_type.map(|t| t.split('/').next().unwrap_or("")).unwrap_or("");
    match by_type {
        "image" => return "image",
        "video" => return "video",
        "audio" => return "audio",
        _ => {}
    }
    match name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "svg") => "image",
        Some("mp4" | "webm" | "mkv" | "mov") => "video",
        Some("mp3" | "ogg" | "opus" | "oga" | "m4a" | "aac" | "wav" | "flac") => "audio",
        _ => "file",
    }
}

/// Where a file of an address is (or will be) in the cache, as the `file://` address the window loads. The address it comes
/// from is recorded so that it can be fetched when it is not there.
pub fn cached(account_id: &str, dir: &str, url: &str, name: Option<&str>, content_type: Option<&str>) -> String {
    let path = crate::media_cache::dir(dir).join(format!("{}.{}", hash(url), extension_of(name, content_type)));
    crate::media_cache::record(&path, json!({ "url": url, "account": account_id }));
    format!("file://{}", path.display())
}

/// A file this account shared, kept in the cache as anybody else's is: the message then names a file of the daemon's own,
/// which the window can draw, and not where the original is on this computer. Without a copy, the window is given the
/// address and fetches it as it would for another.
pub async fn cached_sent(account_id: &str, url: &str, original: &str, name: &str, content_type: &str) -> String {
    let kept = cached(account_id, MEDIA, url, Some(name), Some(content_type));
    let to = std::path::PathBuf::from(kept.trim_start_matches("file://"));
    if let Err(e) = crate::files::copy(Path::new(original.trim_start_matches("file://")), &to).await {
        tracing::debug!("xmpp[{account_id}]: keeping a copy of what was sent: {e}");
    }
    kept
}

/// The attachment a shared file is in a message.
pub fn attachment(account_id: &str, f: &super::incoming::FileRef) -> Attachment {
    let kind = kind_of(f.media_type.as_deref(), f.name.as_deref());
    Attachment {
        kind: kind.to_string(),
        mimetype: f.media_type.clone(),
        filename: f.name.clone().or_else(|| f.url.split('#').next().and_then(|u| u.rsplit('/').next()).map(|s| s.to_string()).filter(|s| !s.is_empty())),
        size: f.size,
        width: f.width,
        height: f.height,
        blurhash: None,
        duration_secs: f.duration,
        waveform: None,
        // A recording that says how long it is: how XMPP clients send voice messages (there is no other mark).
        voice: kind == "audio" && f.duration.is_some(),
        processing: false,
        path: Some(cached(account_id, MEDIA, &f.url, f.name.as_deref(), f.media_type.as_deref())),
        thumbnail_path: None,
        url: Some(f.url.clone()),
    }
}

fn clients() -> &'static Mutex<HashMap<String, reqwest::Client>> {
    static CLIENTS: OnceLock<Mutex<HashMap<String, reqwest::Client>>> = OnceLock::new();
    CLIENTS.get_or_init(Default::default)
}

/// The HTTP client for an account: through its route, trusting the authorities it lists beside the system's.
pub fn http_client(account_id: &str, ca_pem: &str) -> reqwest::Client {
    client_for(account_id, ca_pem, None)
}

/// The same, for the account's own server's answers or, with a `Trust`, for an address somebody sent (`net::address`).
fn client_for(account_id: &str, ca_pem: &str, link: Option<Trust>) -> reqwest::Client {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let routed = crate::net::route::router().routed(account_id);
    let key = format!("{account_id}|{routed}|{link:?}|{}", super::transport::sha256_hex(ca_pem.as_bytes()));
    if let Some(c) = clients().lock().unwrap().get(&key) {
        return c.clone();
    }
    let router = crate::net::route::router();
    let mut builder = reqwest::Client::builder().user_agent(concat!("moho/", env!("CARGO_PKG_VERSION"))).connect_timeout(std::time::Duration::from_secs(20));
    if let Some(trust) = link {
        builder = crate::net::address::prepare(builder, trust, routed);
    }
    match router.proxy_if(routed).and_then(|p| reqwest::Proxy::all(p).ok()) {
        Some(proxy) => builder = builder.proxy(proxy),
        None => builder = builder.no_proxy(),
    }
    for der in CertificateDer::pem_slice_iter(ca_pem.as_bytes()).flatten() {
        if let Ok(cert) = reqwest::Certificate::from_der(der.as_ref()) {
            builder = builder.add_root_certificate(cert);
        }
    }
    let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
    clients().lock().unwrap().insert(key, client.clone());
    client
}

/// The largest file fetched: a message's address is somebody else's choice, and a cache is not for a film.
const MOST: Limit = Limit::new(200 * 1024 * 1024, crate::net::body::HELD_FILE.within);

/// Encrypted files being fetched at once. Each is held whole in memory until it has been decrypted.
static HELD: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

/// Fetches an address into a cache file, whole and renamed into place.
async fn fetch(account_id: &str, ca_pem: &str, own: &OwnServers, url: &str, path: &Path) -> Result<()> {
    // An encrypted file (`aesgcm://`): fetched over https and decrypted with the key in the link's fragment.
    let encrypted = super::omemo::parse_aesgcm(url);
    let fetch_url = encrypted.as_ref().map(|e| e.0.as_str()).unwrap_or(url);
    // Only https, and only on the open internet or on the account's own server (whose address may be a private one).
    // Neither said nor logged with its fragment, which for an encrypted file is the key.
    let shown = fetch_url.split('#').next().unwrap_or("");
    let answer = async {
        let response = crate::net::address::get(fetch_url, own, true, |trust| client_for(account_id, ca_pem, Some(trust))).await.with_context(|| format!("fetching {shown}"))?;
        if !response.status().is_success() {
            bail!("{shown} answered {}", response.status());
        }
        Ok(response)
    };
    let Some((_, iv, key)) = &encrypted else {
        answer.await?.read_to_file(path, MOST).await.context("reading the file")?;
        return Ok(());
    };
    let _turn = HELD.acquire().await;
    let bytes = answer.await?.read_bytes(MOST).await.context("reading the file")?;
    let bytes = super::omemo::decrypt_file(&bytes, iv, key).map_err(|_| anyhow!("that file could not be decrypted: it was changed, or the link's key is wrong"))?;
    crate::files::keep(path, &bytes).await.with_context(|| format!("writing {}", path.display()))
}

/// An account's own server: its domain and the names under it, and the address it is told to connect to.
fn own_servers(config: Option<&crate::accounts::XmppAccountConfig>) -> OwnServers {
    let Some(config) = config else { return OwnServers::default() };
    let domain = config.jid.rsplit_once('@').map_or(config.jid.as_str(), |(_, d)| d).split('/').next().unwrap_or("");
    OwnServers::default().and_domains([domain, config.host.as_str()])
}

/// Fetches a cached file again, from the address recorded for it.
pub async fn restore_cached(state: &crate::state::AppState, path: &Path) -> Result<PathBuf> {
    let source = crate::media_cache::source(path).ok_or_else(|| anyhow!("nothing says where this file came from"))?;
    let url = source["url"].as_str().ok_or_else(|| anyhow!("no address was recorded for this file"))?;
    let account = source["account"].as_str().unwrap_or("");
    let config = state.accounts.get_xmpp(account);
    let own = own_servers(config.as_ref());
    let ca = config.map(|c| c.ca_pem).unwrap_or_default();
    fetch(account, &ca, &own, url, path).await?;
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_address_is_the_same_name_and_a_different_one_is_not() {
        assert_eq!(hash("https://a.example/1"), hash("https://a.example/1"));
        assert_ne!(hash("https://a.example/1"), hash("https://a.example/2"));
    }

    #[test]
    fn a_files_kind_comes_from_its_media_type_and_else_its_name() {
        assert_eq!(kind_of(Some("image/png"), None), "image");
        assert_eq!(kind_of(Some("audio/ogg"), Some("x.bin")), "audio");
        assert_eq!(kind_of(None, Some("film.MP4")), "video");
        assert_eq!(kind_of(Some("application/octet-stream"), Some("a.zip")), "file");
        assert_eq!(kind_of(None, None), "file");
    }

    #[test]
    fn an_extension_comes_from_the_name_or_the_kind_of_file() {
        assert_eq!(extension_of(Some("cat.JPG"), None), "jpg");
        assert_eq!(extension_of(None, Some("image/webp")), "webp");
        assert_eq!(extension_of(Some("noext"), Some("audio/ogg")), "ogg");
        assert_eq!(extension_of(None, Some("audio/mp4")), "m4a");
        assert_eq!(extension_of(None, Some("audio/aac")), "aac");
        assert_eq!(extension_of(Some("a.way-too-long-extension"), None), "bin");
    }

    /// Findings D5 and D12: an address is somebody else's choice, and so is how much it sends.
    #[tokio::test]
    async fn a_file_on_this_network_is_not_asked_for_unless_it_is_the_accounts_own_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let path = std::env::temp_dir().join(format!("nobilis-xmpp-fetch-{}", std::process::id())).join("x.png");
        for url in [format!("https://{at}/x.png"), format!("http://{at}/x.png"), format!("https://localhost:{}/x.png", at.port())] {
            assert!(fetch("xmpp:nobody", "", &OwnServers::default(), &url, &path).await.is_err(), "{url}");
        }
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept()).await.is_err(), "it was asked");
        let config = crate::accounts::XmppAccountConfig { jid: "me@home.lan".into(), host: "127.0.0.1".into(), ..Default::default() };
        let (asked, _) = tokio::join!(tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()), async {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), fetch("xmpp:nobody", "", &own_servers(Some(&config)), &format!("https://{at}/x.png"), &path)).await;
        });
        assert!(asked.is_ok(), "one's own server at home is asked");
        assert!(!path.exists());
    }
}
