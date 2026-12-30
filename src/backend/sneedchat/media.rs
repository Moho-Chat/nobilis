//! Avatars and attachments: fetched through Tor, cached on disk.
//!
//! Nothing here can be handed to the renderer as a URL - the site is only
//! reachable through the daemon's Tor client, and a window has no Tor of its
//! own. So everything is fetched here and passed on as a local path.

use super::*;

/// Where cached avatar images live - a genuine cache (every file here is
/// re-fetchable from the site given its raw_avatar_url, see
/// cached_avatar_path), so XDG_CACHE_HOME rather than the app's own
/// config dir (see main.rs's `parse_args`) it used to sit under - main.rs's
/// migrate_caches_to_xdg_cache_dir moves any pre-existing directory here
/// once at startup.
pub(super) fn avatar_cache_dir() -> std::path::PathBuf {
    // A test that fetches a picture must not leave it in somebody's real cache.
    #[cfg(test)]
    if let Some(dir) = TEST_CACHE.lock().unwrap().clone() {
        return dir;
    }
    dirs::cache_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cache")).join("nobilis").join("sneedchat-avatars")
}

/// Where tests keep avatars instead, when one has said so.
#[cfg(test)]
pub(super) static TEST_CACHE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Evicts the oldest-written files in `dir` until it's back under
/// `max_bytes`. Oldest-by-mtime rather than true LRU (a cache hit doesn't
/// bump a file's timestamp) - simpler, no extra dependency, and "the files
/// nobody's referenced recently age out first" is a reasonable
/// approximation of LRU for this purpose anyway. Shared by the avatar and
/// attachment caches below - same growth problem (a permanent per-item
/// file that's never re-checked once cached, see cached_avatar_path's and
/// resolve_attachment's own doc comments), same fix.
pub async fn sweep_cache_dir(dir: &std::path::Path, max_bytes: u64, label: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return };

    let mut files: Vec<(std::path::PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(meta) = entry.metadata().await else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        total += meta.len();
        files.push((entry.path(), meta.len(), mtime));
    }

    if total <= max_bytes {
        return;
    }

    files.sort_by_key(|(_, _, mtime)| *mtime);
    let overage = total - max_bytes;
    let mut to_free = overage;
    let mut removed = 0usize;
    for (path, size, _) in files {
        if to_free == 0 {
            break;
        }
        if tokio::fs::remove_file(&path).await.is_ok() {
            to_free = to_free.saturating_sub(size);
            removed += 1;
        }
    }
    tracing::info!(
        "{label} cache was {}MB over its {}MB cap, evicted {removed} oldest file(s)",
        overage / 1024 / 1024,
        max_bytes / 1024 / 1024
    );
}

/// Removes the caches Sneedchat kept while it was called Sockchat.
///
/// The message store moved its ids to the new name; nothing moved or read the
/// files, which sat at a hundred-odd megabytes unread ever since. A cache, so
/// nothing is lost: anything still wanted is fetched again under the new name.
pub async fn remove_retired_caches() {
    let root = dirs::cache_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cache"))
        .join("nobilis");
    for name in ["sockchat-attachments", "sockchat-avatars"] {
        let dir = root.join(name);
        if tokio::fs::remove_dir_all(&dir).await.is_ok() {
            tracing::info!("removed the retired {name} cache");
        }
    }

    // Avatars cached before the URL each came from was kept. Nothing can tell
    // whether they are still current, so they go, and each is fetched fresh
    // the next time its owner posts - with its URL kept this time.
    let dir = avatar_cache_dir();
    let mut removed = 0usize;
    if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let Some(user_id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if crate::media_cache::source(&avatar_key(&dir, user_id)).is_none() && tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!("sneedchat: removed {removed} avatar(s) cached before their source was kept");
    }
}

/// Where cached attachment images/video live - same `~/.cache/nobilis`
/// root every other protocol's media/avatar cache uses (see matrix/mod.rs's
/// media_cache_dir), rather than the OS temp dir this used to sit under -
/// one place to look, one sweep loop, one size cap convention for
/// "downloaded content this app can always re-fetch on a cache miss"
/// regardless of which backend produced it. main.rs's
/// migrate_caches_to_xdg_cache_dir moves any pre-existing `/tmp` directory
/// here once at startup.
pub(super) fn attachment_cache_dir() -> std::path::PathBuf {
    dirs::cache_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cache")).join("nobilis").join("sneedchat-attachments")
}

/// The file extension an image's own leading bytes call for, or None if the
/// format isn't recognised.
///
/// Content, not the URL: the site hands out avatar links ending in .jpg and
/// its CDN answers them with WebP, so the name a link implies is not evidence
/// of what arrived.
pub(crate) fn sniff_image_ext(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        // RIFF is a container; the form is named four bytes into the payload.
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        // Likewise ISO-BMFF: AVIF, HEIC and MP4 share the ftyp box and are
        // told apart by the brand that follows it.
        [_, _, _, _, b'f', b't', b'y', b'p', b, r, a, n, ..] => match [*b, *r, *a, *n] {
            [b'a', b'v', b'i', b'f'] | [b'a', b'v', b'i', b's'] => Some("avif"),
            [b'h', b'e', b'i', b'c'] | [b'h', b'e', b'i', b'x'] => Some("heic"),
            _ => Some("mp4"),
        },
        _ => None,
    }
}

/// Whether an HTTP status means the site sent what was asked for. 203 is
/// inside 2xx, but it is the site's gate answering in the file's place.
pub(super) fn is_content(status: u16) -> bool {
    (200..300).contains(&status) && status != http::GATE_STATUS
}

/// Whether these bytes are a picture or video the window will show - what an
/// attachment has to be before it is cached under the attachment's name.
pub(super) fn is_attachment_media(bytes: &[u8]) -> bool {
    sniff_image_ext(bytes).is_some()
        || bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) // WebM, Matroska
        || bytes.starts_with(b"BM")
}

/// Whether these bytes are an SVG document: text, opening with an XML
/// declaration, a comment or the `<svg` element itself.
pub(super) fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    (head.starts_with("<?xml") || head.starts_with("<svg") || head.starts_with("<!--")) && head.contains("<svg")
}

/// Draws an SVG to a PNG whose longer side is `size` pixels. Nothing in the
/// document runs: resvg only paints, and this build has no text or external
/// image support, so a hostile file can at worst draw nothing.
pub(super) fn svg_to_png(svg: &[u8], size: u32) -> Option<Vec<u8>> {
    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default()).ok()?;
    let natural = tree.size();
    let longest = natural.width().max(natural.height());
    if longest <= 0.0 {
        return None;
    }
    let scale = size as f32 / longest;
    let (w, h) = ((natural.width() * scale).ceil().max(1.0) as u32, (natural.height() * scale).ceil().max(1.0) as u32);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    pixmap.encode_png().ok()
}

/// Every extension sniff_image_ext can produce, plus the ones older caches
/// were written with - what a lookup has to consider, since the name a
/// cached avatar ended up under depends on what its bytes turned out to be.
pub(super) const CACHED_AVATAR_EXTS: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "avif", "heic", "mp4"];

/// An existing cache entry for this user, if one is there and is what its
/// name claims.
///
/// The extension check is what lets a cache written before content sniffing
/// heal itself: an entry whose bytes disagree with its name is treated as
/// absent, so it is re-fetched and rewritten under the right one. Only the
/// first few bytes are read, so this stays cheap enough to run per message.
pub(super) async fn cached_avatar_file(dir: &std::path::Path, user_id: &str) -> Option<std::path::PathBuf> {
    for ext in CACHED_AVATAR_EXTS {
        let path = crate::files::in_folder(dir, &format!("{user_id}.{ext}"))?;
        let Ok(mut file) = tokio::fs::File::open(&path).await else { continue };
        let mut head = [0u8; 16];
        use tokio::io::AsyncReadExt;
        let Ok(n) = file.read(&mut head).await else { continue };
        match sniff_image_ext(&head[..n]) {
            // "jpeg" and "jpg" are the same thing under two names.
            Some(actual) if actual == ext || (actual == "jpg" && ext == "jpeg") => return Some(path),
            // Not a picture at all - the site's gate page, kept by a client
            // that once took any 2xx answer for the avatar. The window will
            // not draw it, and its recorded URL matches, so kept it would
            // never be fetched again: the avatar would be missing for good.
            None => {
                let _ = tokio::fs::remove_file(&path).await;
            }
            Some(_) => {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }
    None
}

/// The key an avatar's URL is recorded under - see media_cache.rs. The user
/// rather than the file, because the file's extension follows its bytes.
fn avatar_key(dir: &std::path::Path, user_id: &str) -> std::path::PathBuf {
    dir.join(user_id)
}

/// The local URL for a cached avatar, versioned by when its bytes last
/// changed.
///
/// The file keeps one name per user, so scrollback already pointing at it
/// shows a new picture once there is one - but a window that has drawn the
/// old one keeps its copy for the same URL. The fragment changes when the
/// picture does, which is what makes the window ask again; the media handler
/// never sees it.
async fn versioned(path: &std::path::Path) -> String {
    let stamp = tokio::fs::metadata(path)
        .await
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("file://{}#{stamp}", path.display())
}

/// Fetches an avatar and keeps it, with the URL it came from.
async fn fetch_avatar(http: &http::HttpClient, user_id: &str, url: &str) -> Option<std::path::PathBuf> {
    if !is_avatar_cache_key(user_id) {
        return None;
    }
    // Bounded rather than left open-ended: this runs inline in the room's
    // own read loop (see handle_frame), so a slow/stuck fetch (a fresh Tor
    // circuit needed for a host this session hasn't hit before, a route
    // that just hangs) would otherwise stall that entire room's message
    // processing until it resolved.
    let Ok(fetch) = tokio::time::timeout(std::time::Duration::from_secs(15), http.get_bytes(url)).await else {
        tracing::debug!("sneedchat: avatar fetch for user {user_id} timed out");
        return None;
    };
    let bytes = match fetch {
        Ok((status, bytes)) if is_content(status) && !bytes.is_empty() => bytes,
        Ok((status, _)) => {
            tracing::info!("sneedchat: avatar fetch for user {user_id} returned HTTP {status}");
            return None;
        }
        Err(e) => {
            tracing::debug!("sneedchat: fetching avatar for user {user_id}: {e}");
            return None;
        }
    };

    let dir = avatar_cache_dir();
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        tracing::debug!("sneedchat: creating avatar cache dir: {e}");
        return None;
    }
    // Name the file after what it actually is. The site's avatar URLs end in
    // .jpg while the CDN transparently serves WebP, so trusting the URL wrote
    // WebP into a .jpg - which anything that dispatches on extension then
    // refuses to load.
    // SVG - the chat's emoticons and reaction pictures - is drawn to PNG
    // here: the window shows no SVG from a file, since one can carry script.
    let bytes = match sniff_image_ext(&bytes) {
        None if looks_like_svg(&bytes) => match svg_to_png(&bytes, 64) {
            Some(png) => bytes::Bytes::from(png),
            None => {
                tracing::debug!("sneedchat: a picture for {user_id} is SVG that could not be drawn");
                return None;
            }
        },
        _ => bytes,
    };
    // Only a picture is kept. Anything else is a page - the site's gate, an
    // error - and named after the URL it would sit in the cache as the
    // avatar, which the window refuses to draw and nothing ever replaces.
    let Some(ext) = sniff_image_ext(&bytes) else {
        tracing::info!("sneedchat: the avatar for user {user_id} came back as something other than a picture ({} bytes)", bytes.len());
        return None;
    };
    let path = crate::files::in_folder(&dir, &format!("{user_id}.{ext}"))?;
    // Unchanged bytes are not rewritten, so the version a window holds only
    // moves when the picture does.
    if tokio::fs::read(&path).await.ok().as_deref() != Some(&bytes[..]) {
        // A picture that changed format replaces the old file rather than
        // sitting beside it, where the lookup could find the old one first.
        for other in CACHED_AVATAR_EXTS.iter().filter(|e| **e != ext) {
            let _ = tokio::fs::remove_file(dir.join(format!("{user_id}.{other}"))).await;
        }
        if let Err(e) = crate::files::keep(&path, &bytes).await {
            tracing::debug!("sneedchat: caching avatar for user {user_id}: {e}");
            return None;
        }
    }
    crate::media_cache::record(&avatar_key(&dir, user_id), serde_json::json!({ "url": url }));
    Some(path)
}

/// Where a picture the chat names is fetched from: a path on the site, or an address of the forum's own (under any of
/// its names) or of Gravatar's, which is the one place outside it that forum software keeps avatars. Anything else is
/// not asked for at all: an address in a frame would otherwise have the daemon call on whatever it named.
fn picture_url(host: &str, raw: &str) -> Option<String> {
    let site = url::Url::parse(&format!("https://{host}/")).ok()?;
    let url = site.join(raw).ok()?;
    let at = url.host_str()?;
    let own = at == site.host_str()? && url.port() == site.port();
    let known = [site.host_str()?, "kiwifarms.net", KIWIFARMS_CLEARNET_HOST, DEFAULT_ONION, "gravatar.com"];
    let under = url.port().is_none() && known.iter().any(|k| at.strip_suffix(k).is_some_and(|sub| sub.is_empty() || sub.ends_with('.')));
    (url.scheme() == "https" && (own || under)).then(|| url.to_string())
}

/// Resolves a wire `avatar_url` (a relative path or an absolute URL)
/// against `host`, fetches it through the same Tor-routed client used for
/// everything else, and caches it to a local file - the frontend's plain
/// `Image` element has no route through Tor (or to a `.onion` host at
/// all) on its own, so handing back the original remote URL would simply
/// never load. A `file://` path sidesteps that, the same trick already
/// used for Discord's QR login code.
///
/// Every message carries its author's current `avatar_url`, and that is the
/// check: it is compared with the URL the cached picture came from, and only
/// a different one is fetched. A new avatar is a new URL, so it is picked up
/// on that person's next message, and nothing is fetched while it stays the
/// same - no timer, no rescan.
pub(super) async fn cached_avatar_path(http: &http::HttpClient, host: &str, user_id: &str, raw_avatar_url: &str) -> Option<String> {
    if raw_avatar_url.is_empty() || !is_avatar_cache_key(user_id) {
        return None;
    }
    let url = picture_url(host, raw_avatar_url)?;

    // One at a time for each person: the member list, and every message of
    // theirs, ask for the same picture at the same moment. The first fetches
    // it, and the rest find it here.
    let turn = {
        static TURNS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>> = std::sync::OnceLock::new();
        let mut turns = TURNS.get_or_init(Default::default).lock().unwrap();
        match turns.get(user_id).and_then(std::sync::Weak::upgrade) {
            Some(turn) => turn,
            None => {
                turns.retain(|_, t| t.strong_count() > 0);
                let turn = std::sync::Arc::new(tokio::sync::Mutex::new(()));
                turns.insert(user_id.to_string(), std::sync::Arc::downgrade(&turn));
                turn
            }
        }
    };
    let _turn = turn.lock().await;

    let dir = avatar_cache_dir();
    let cached = cached_avatar_file(&dir, user_id).await;
    if let Some(path) = &cached {
        let recorded = crate::media_cache::source(&avatar_key(&dir, user_id));
        if recorded.as_ref().and_then(|s| s["url"].as_str()) == Some(url.as_str()) {
            return Some(versioned(path).await);
        }
    }
    // A different URL, or no picture here (never fetched, expired, or
    // cleared): fetch it. If that fails, the picture already here is still
    // the best there is.
    if recently_failed(user_id, &url) {
        return match cached {
            Some(path) => Some(versioned(&path).await),
            None => None,
        };
    }
    let fetched = fetch_avatar(http, user_id, &url).await;
    note_outcome(user_id, &url, fetched.is_some());
    match fetched.or(cached) {
        Some(path) => Some(versioned(&path).await),
        None => None,
    }
}

/// How long a picture that would not come is left alone.
const AVATAR_RETRY: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Avatars that failed, by user: the URL and when.
///
/// The URL check above fetches whenever the cached picture is not the one the
/// wire names, and a failure caches nothing - so a picture the site would not
/// send was asked for again on every message and presence update from that
/// person. On 2026-11-26 that was ninety people's avatars, each fetched
/// every two seconds, some 850 requests a minute at the site's gate. A new
/// URL is still fetched at once; the same one waits out AVATAR_RETRY.
fn failed_avatars() -> &'static std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>> {
    static FAILED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>> = std::sync::OnceLock::new();
    FAILED.get_or_init(Default::default)
}

fn recently_failed(user_id: &str, url: &str) -> bool {
    failed_avatars().lock().unwrap().get(user_id).is_some_and(|(failed, at)| failed == url && at.elapsed() < AVATAR_RETRY)
}

fn note_outcome(user_id: &str, url: &str, fetched: bool) {
    let mut failed = failed_avatars().lock().unwrap();
    if fetched {
        failed.remove(user_id);
    } else {
        failed.insert(user_id.to_string(), (url.to_string(), std::time::Instant::now()));
    }
}

/// The signed-in client of each connected Sneedchat account, and its host.
///
/// Kept for fetching a cached file again (see `restore_cached`): the session
/// itself lives inside its connection, where nothing else can reach it, and
/// an attachment is only served to somebody signed in.
fn clients() -> &'static std::sync::Mutex<std::collections::HashMap<String, (http::HttpClient, String)>> {
    static CLIENTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (http::HttpClient, String)>>> =
        std::sync::OnceLock::new();
    CLIENTS.get_or_init(Default::default)
}

pub(super) fn note_client(account_id: &str, http: &http::HttpClient, host: &str) {
    clients().lock().unwrap().insert(account_id.to_string(), (http.clone(), host.to_string()));
}

/// The names a picture in the avatar cache can keep, as the key it was fetched
/// under: a member's id (a number, or the uuid the chat now uses), an emoticon's `emoticon-` plus the sixteen hex
/// digits of fnv over its address, or a reaction's `reaction-` plus the code
/// the page gave it (see catalogue.rs's take_emoticons and take_page). A name
/// that is none of those is not a picture this daemon cached, and there is
/// nothing recorded for it to be fetched again from. Nor is one made: the id
/// comes off the wire, and only as one of these does it become a file's name.
fn is_avatar_cache_key(stem: &str) -> bool {
    if protocol::is_uuid(stem) || (!stem.is_empty() && stem.len() <= 20 && stem.bytes().all(|b| b.is_ascii_digit())) {
        return true;
    }
    if let Some(hex) = stem.strip_prefix("emoticon-") {
        return hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(code) = stem.strip_prefix("reaction-") {
        return !code.is_empty() && code.len() <= 64 && code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-');
    }
    false
}

/// Fetches a cached attachment, avatar or emoticon picture again, after it
/// expired, was cleared or was swept. An attachment's file is named by its id,
/// which is all the site needs; an avatar's, an emoticon's and a reaction's
/// pictures were fetched from a URL recorded when they were first cached, so
/// their names say the key they are kept under rather than an address.
pub async fn restore_cached(path: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    let (http, host) = clients()
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .context("no Sneedchat account is connected to fetch it with")?;
    let name = path.file_name().and_then(|n| n.to_str()).context("not a cached file")?;
    let (stem, _) = name.split_once('.').unwrap_or((name, ""));

    if path.parent() == Some(avatar_cache_dir().as_path()) {
        // A member's avatar and the chat's emoticon and reaction pictures all
        // live here, keyed differently; a picture the cache sweep has taken
        // (#364) only comes back if its name says which of the three it is.
        if !is_avatar_cache_key(stem) {
            anyhow::bail!("not a cached Sneedchat file");
        }
        let source = crate::media_cache::source(&avatar_key(&avatar_cache_dir(), stem)).context("where that picture came from was not kept")?;
        let url = source["url"].as_str().context("where that picture came from was not kept")?;
        return fetch_avatar(&http, stem, url).await.context("the site did not send the picture");
    }

    // XenForo serves an attachment by its id alone; the name in front of it
    // in a link is decoration.
    if !stem.bytes().all(|b| b.is_ascii_digit()) || stem.is_empty() {
        anyhow::bail!("not a cached Sneedchat file");
    }
    let url = format!("https://{host}/attachments/{stem}/");
    let (status, bytes) = tokio::time::timeout(std::time::Duration::from_secs(30), http.get_bytes(&url))
        .await
        .context("the site took too long")??;
    if !is_content(status) || bytes.is_empty() {
        anyhow::bail!("the site answered HTTP {status} for that attachment");
    }
    if !is_attachment_media(&bytes) {
        anyhow::bail!("the site sent something other than the attachment");
    }
    crate::files::keep(path, &bytes).await?;
    Ok(path.to_path_buf())
}

/// Recognized image/video file extensions for attachment links - shares
/// the client's own media-detection list, since this exists for the same
/// reason: deciding whether a link is worth embedding.
pub(super) const ATTACHMENT_EXTS: &[&str] =
    &["png", "jpg", "jpeg", "gif", "webp", "bmp", "avif", "mp4", "webm", "mov", "mkv"];

/// Finds the first Kiwi Farms/XenForo attachment URL in `text` - either
/// host, clearnet or onion (see DEFAULT_ONION) - shaped like
/// `/attachments/<name>-<ext>.<id>/`. Returns the exact matched substring
/// (so callers can `body.replace()` it verbatim) plus the id and
/// extension, both embedded in the URL's own slug: XenForo builds it by
/// replacing the original filename's "." with "-" (so
/// "sam-consent-accident.webp" becomes the slug
/// "sam-consent-accident-webp") and appending ".<attachment id>/". No
/// network round-trip is needed just to classify the link as media - only
/// to actually fetch it (see resolve_attachment below).
///
/// The name has to be one: letters, digits, dashes and underscores. A link
/// whose name goes anywhere else is no attachment link, and stays a link.
pub(super) fn find_attachment_url(text: &str) -> Option<(&str, &str, &str)> {
    for host in [KIWIFARMS_CLEARNET_HOST, DEFAULT_ONION] {
        let marker_start = format!("https://{host}/attachments/");
        let Some(start) = text.find(&marker_start) else { continue };
        let seg_start = start + marker_start.len();
        let rest = &text[seg_start..];
        let seg_len = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '[' | ']')).unwrap_or(rest.len());
        let end = seg_start + seg_len;
        let segment = text[seg_start..end].trim_end_matches('/');

        let Some(dot) = segment.rfind('.') else { continue };
        let (name_part, id_part) = (&segment[..dot], &segment[dot + 1..]);
        if id_part.is_empty() || !id_part.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if !name_part.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_')) {
            continue;
        }
        let Some(dash) = name_part.rfind('-') else { continue };
        let ext = &name_part[dash + 1..];
        if !ATTACHMENT_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
            continue;
        }
        return Some((&text[start..end], id_part, ext));
    }
    None
}

pub const KIWIFARMS_CLEARNET_HOST: &str = "kiwifarms.st";

/// The forum's direct file links: what an `[img]` tag or a pasted address holds
/// when the picture is served from its uploads host rather than through an
/// attachment page.
///
/// `https://uploads.kiwifarms.st/data/attachments/9671/9671535-<hash>-alt.avif?hash=...`
/// for a picture - the `-alt` is XenForo's AVIF copy of one - and
/// `.../data/video/9667/9667943-<hash>.mp4?hash=...` for a video. The `hash` is
/// what the host asks for in place of a login, so the address is fetched with it
/// and as written.
///
/// Recognised so they can be fetched the way an attachment page is: through the
/// account's own route, to a file kept here. Left to the window they are asked
/// for from the reader's own address, which the host turns away and which, for
/// somebody on Tor, is the leak routing was meant to prevent.
///
/// Returns the matched substring, the attachment's id and extension, and the
/// path and query to ask the forum for.
pub(super) fn find_upload_url(text: &str) -> Option<(&str, String, String, String)> {
    let mut best: Option<(&str, String, String, String)> = None;
    for prefix in [
        format!("https://uploads.{KIWIFARMS_CLEARNET_HOST}/data/"),
        format!("https://{DEFAULT_ONION}/data/"),
        format!("http://{DEFAULT_ONION}/data/"),
    ] {
        let Some(start) = text.find(&prefix) else { continue };
        let tail_start = start + prefix.len();
        let rest = &text[tail_start..];
        let len = rest.find(|c: char| c.is_whitespace() || matches!(c, '<' | '[' | ']' | '"' | '\'')).unwrap_or(rest.len());
        let tail = &rest[..len];
        let (path, query) = tail.split_once('?').map_or((tail, ""), |(p, q)| (p, q));
        // `attachments/<bucket>/<id>-<hash>[-alt].<ext>` or `video/<bucket>/...`.
        let mut parts = path.split('/');
        let (Some(kind), Some(bucket), Some(file), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
        if !matches!(kind, "attachments" | "video") || bucket.is_empty() || !bucket.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Some((stem, ext)) = file.rsplit_once('.') else { continue };
        let ext = ext.to_ascii_lowercase();
        if !ATTACHMENT_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let id: String = stem.chars().take_while(|c| c.is_ascii_digit()).collect();
        if id.is_empty() || !stem[id.len()..].starts_with('-') || !crate::files::is_id(stem) {
            continue;
        }
        // The one thing the query holds. Whatever a sentence puts after the link is not part of it.
        let hash = match query {
            "" => "",
            q => {
                let Some(value) = q.strip_prefix("hash=") else { continue };
                let hash = value.trim_end_matches(|c: char| ".,;:!)".contains(c));
                if !crate::files::is_id(hash) {
                    continue;
                }
                hash
            }
        };
        let matched_end = tail_start + path.len() + if hash.is_empty() { 0 } else { "?hash=".len() + hash.len() };
        // Built from the parts that were checked, not copied from the message.
        let ask = format!("/data/{kind}/{bucket}/{file}{}", if hash.is_empty() { String::new() } else { format!("?hash={hash}") });
        if best.as_ref().is_none_or(|(m, ..)| start < text.find(m).unwrap_or(usize::MAX)) {
            best = Some((&text[start..matched_end], id, ext, ask));
        }
    }
    best
}

/// What a message links to that is fetched and kept for the window, by either
/// kind of link, and where to ask for it.
struct Resolvable {
    /// The link as written, to be taken out of the text once the file is kept.
    matched: String,
    id: String,
    ext: String,
    fetch_url: String,
    /// Where the same thing is on the open internet, for "open in browser".
    page_url: Option<String>,
}

/// The earliest link in `body` of either kind, with where this account asks
/// for it: the address it reaches the forum at, which through Tor is the onion
/// address, and on the open internet is the forum's own - its uploads host for
/// a direct file link.
fn find_resolvable(body: &str, host: &str) -> Option<Resolvable> {
    let page = find_attachment_url(body).and_then(|(matched, id, ext)| {
        let at = matched.find("/attachments/")?;
        Some((
            body.find(matched)?,
            Resolvable {
                matched: matched.to_string(),
                id: id.to_string(),
                ext: ext.to_ascii_lowercase(),
                // By its number alone, which is all the forum goes by: the name in front of it is the message's.
                fetch_url: format!("https://{host}/attachments/{id}/"),
                page_url: Some(format!("https://{KIWIFARMS_CLEARNET_HOST}{}", &matched[at..])),
            },
        ))
    });
    let upload = find_upload_url(body).and_then(|(matched, id, ext, ask)| {
        let fetch_host = upload_host(host);
        Some((
            body.find(matched)?,
            Resolvable { matched: matched.to_string(), id, ext, fetch_url: format!("https://{fetch_host}{ask}"), page_url: Some(matched.to_string()) },
        ))
    });
    match (page, upload) {
        (Some((a, page)), Some((b, upload))) => Some(if a <= b { page } else { upload }),
        (Some((_, page)), None) => Some(page),
        (None, Some((_, upload))) => Some(upload),
        (None, None) => None,
    }
}

/// The text with a link taken out, and the `[img]` tags that held it with it:
/// left behind they are an empty tag, which draws as nothing and still takes a
/// line.
fn without_link(body: &str, link: &str) -> String {
    body.replace(&format!("[img]{link}[/img]"), "").replace(link, "").trim().to_string()
}

/// Writes the forum's short attachment form out in full.
///
/// People type only the path - `/attachments/seal-png.9609686/` - and the
/// site's own chat page fills in its domain and shows the picture. Nothing
/// else knows the domain, so here it is filled in with `host`: the address
/// this account reaches the forum at, kiwifarms.st or the onion address as
/// it connects over the open internet or through Tor. After this the short
/// form is an ordinary attachment link and embeds like one.
///
/// Only a path standing on its own, at the start of the message or after a
/// space or a tag, and only one shaped like an attachment (`<name>-<ext>.<id>`
/// with a media extension) - so `https://example.com/attachments/...`, or a
/// path somebody is merely talking about, is left as it is.
pub(super) fn expand_attachment_paths<'a>(body: &'a str, host: &str) -> std::borrow::Cow<'a, str> {
    let pages = expand_attachment_pages(body, host);
    match expand_data_links(&pages, host) {
        std::borrow::Cow::Borrowed(_) => pages,
        std::borrow::Cow::Owned(done) => std::borrow::Cow::Owned(done),
    }
}

/// The address a direct file link is asked for at: the onion address through
/// Tor, and on the open internet the forum's uploads host, which is where its
/// files are served from.
fn upload_host(host: &str) -> String {
    if host == KIWIFARMS_CLEARNET_HOST { format!("uploads.{KIWIFARMS_CLEARNET_HOST}") } else { host.to_string() }
}

/// The forum's direct file links - `/data/attachments/...` and `/data/video/...`
/// - written for this account, whatever way they arrived.
///
/// Said bare, they are given the address this account reaches the forum at,
/// as `/attachments/...` is. Said with a domain - the uploads host, the
/// forum's own, or its onion - the domain is taken off first and the same is
/// done, so a link copied out of a browser is the same thing as one typed
/// short: it goes through the account's own route, and the address of a site
/// the account is routed away from never reaches the window at all. Written
/// with the domain left on, the window asked the clearnet host for the picture
/// from the reader's own address, which it refuses and which is the leak that
/// routing exists to prevent.
///
/// Only a link shaped like one of the forum's files, on one of the forum's
/// own addresses (or with none), so a link to anywhere else - or a path
/// somebody is merely talking about - is left as it is.
fn expand_data_links<'a>(body: &'a str, host: &str) -> std::borrow::Cow<'a, str> {
    if !body.contains("/data/") {
        return std::borrow::Cow::Borrowed(body);
    }
    let origins: [String; 6] = [
        format!("https://uploads.{KIWIFARMS_CLEARNET_HOST}"),
        format!("https://{KIWIFARMS_CLEARNET_HOST}"),
        format!("http://{KIWIFARMS_CLEARNET_HOST}"),
        format!("https://www.{KIWIFARMS_CLEARNET_HOST}"),
        format!("https://{DEFAULT_ONION}"),
        format!("http://{DEFAULT_ONION}"),
    ];
    let mut out = String::with_capacity(body.len() + 80);
    let mut cursor = 0usize;
    let mut search = 0usize;
    let mut changed = false;
    while let Some(found) = body[search..].find("/data/") {
        let at = search + found;
        search = at + "/data/".len();
        let tail = &body[at..];
        let len = tail.find(|c: char| c.is_whitespace() || matches!(c, '<' | '[' | ']' | '"' | '\'' | ')')).unwrap_or(tail.len());
        let path = &tail[..len];
        // Which domain, if any, is written in front of it.
        let before = &body[..at];
        let origin = origins.iter().find(|o| before.ends_with(o.as_str()));
        let start = at - origin.map_or(0, |o| o.len());
        if origin.is_none() {
            // Bare: only standing on its own, as the short attachment form must.
            let standing = matches!(before.chars().next_back(), None | Some(' ' | '\n' | '\t' | ']' | '(' | '>'));
            if !standing {
                continue;
            }
        } else if start < cursor {
            continue;
        }
        let probe = format!("https://uploads.{KIWIFARMS_CLEARNET_HOST}{path}");
        if !find_upload_url(&probe).is_some_and(|(matched, ..)| matched == probe) {
            continue;
        }
        out.push_str(&body[cursor..start]);
        out.push_str(&format!("https://{}{path}", upload_host(host)));
        cursor = at + len;
        search = cursor;
        changed = true;
    }
    if !changed {
        return std::borrow::Cow::Borrowed(body);
    }
    out.push_str(&body[cursor..]);
    std::borrow::Cow::Owned(out)
}

fn expand_attachment_pages<'a>(body: &'a str, host: &str) -> std::borrow::Cow<'a, str> {
    const MARKER: &str = "/attachments/";
    if !body.contains(MARKER) {
        return std::borrow::Cow::Borrowed(body);
    }
    let mut out = String::with_capacity(body.len() + 80);
    let mut rest = body;
    let mut changed = false;
    let mut consumed = 0usize;
    while let Some(at) = rest.find(MARKER) {
        let absolute = consumed + at;
        let before = body[..absolute].chars().next_back();
        let standalone = matches!(before, None | Some(' ' | '\n' | '\t' | ']' | '(' | '>'));
        let tail = &body[absolute..];
        let len = tail.find(|c: char| c.is_whitespace() || matches!(c, '<' | '[' | ']' | ')')).unwrap_or(tail.len());
        let path = &tail[..len];
        out.push_str(&rest[..at]);
        let full = format!("https://{host}{path}");
        if standalone && find_attachment_url(&full).is_some_and(|(matched, ..)| matched == full) {
            out.push_str(&full);
            changed = true;
        } else {
            out.push_str(path);
        }
        consumed = absolute + len;
        rest = &body[consumed..];
    }
    out.push_str(rest);
    if changed { std::borrow::Cow::Owned(out) } else { std::borrow::Cow::Borrowed(body) }
}

/// Fetched from the address this account reaches the forum at (`host`),
/// whichever address the link was written with: through Tor that is the
/// onion address - the clearnet edge mishandles Tor exit traffic, and a
/// hidden service involves no exit at all - and on the open internet it is
/// kiwifarms.st, since an onion address means nothing there.
///
/// Spawned as its own task rather than run inline in handle_frame's
/// per-room read loop: the message is recorded and shown immediately with
/// its original link, and the body only gets patched in place (via
/// Runtime::update_message_body_only, which - unlike a real edit - leaves
/// the "(edited)" label alone) once the local copy is ready, re-rendering
/// the same message with a working embed a moment later instead of
/// stalling the whole room's message processing on one slow Tor fetch.
pub(super) fn spawn_attachment_resolve(state: AppState, http: http::HttpClient, host: &str, buffer_id: String, msg_id: String, body: String) {
    let Some(Resolvable { matched, id, ext, fetch_url, page_url: page }) = find_resolvable(&body, host) else { return };

    tokio::spawn(async move {
        let dir = attachment_cache_dir();
        let path = dir.join(format!("{id}.{ext}"));

        // A file here that is not media is a page cached in the attachment's
        // place by an older client; it is dropped and fetched again.
        let head = async {
            use tokio::io::AsyncReadExt;
            let mut head = [0u8; 16];
            let n = tokio::fs::File::open(&path).await?.read(&mut head).await?;
            std::io::Result::Ok(head[..n].to_vec())
        };
        let cached = match head.await {
            Ok(bytes) if is_attachment_media(&bytes) => true,
            Ok(_) => {
                let _ = tokio::fs::remove_file(&path).await;
                false
            }
            Err(_) => false,
        };
        let local_url = if cached {
            Some(format!("file://{}", path.display()))
        } else {
            match tokio::time::timeout(std::time::Duration::from_secs(30), http.get_bytes(&fetch_url)).await {
                Ok(Ok((status, bytes))) if is_content(status) && !bytes.is_empty() && is_attachment_media(&bytes) => {
                    if crate::files::keep(&path, &bytes).await.is_ok() {
                        Some(format!("file://{}", path.display()))
                    } else {
                        tracing::debug!("sneedchat: caching attachment {id} failed");
                        None
                    }
                }
                Ok(Ok((status, _))) => {
                    tracing::info!("sneedchat: attachment {id} ({fetch_url}) answered HTTP {status}");
                    None
                }
                Ok(Err(e)) => {
                    tracing::info!("sneedchat: fetching attachment {id}: {e}");
                    None
                }
                Err(_) => {
                    tracing::info!("sneedchat: attachment {id} fetch timed out");
                    None
                }
            }
        };

        // As an attachment, not written into the text. The text is the
        // sender's, and the window takes no local path from text at all
        // (#247) - so a cached file goes where every other protocol puts one,
        // and the link it replaces leaves the text, as the old rewrite did.
        if let Some(local_url) = local_url {
            let kind = if matches!(ext.as_str(), "mp4" | "webm" | "mov" | "mkv") { "video" } else { "image" };
            let attachment = crate::model::Attachment {
                kind: kind.to_string(),
                filename: Some(format!("{id}.{ext}")),
                path: Some(local_url),
                url: page,
                ..Default::default()
            };
            state.runtime.update_message_body_only(&state, &buffer_id, &msg_id, &without_link(&body, &matched));
            let attachments = vec![attachment];
            if let Err(e) = state.store.update_message_attachments(&buffer_id, &msg_id, &attachments) {
                tracing::debug!("sneedchat: recording attachment {id}: {e}");
                return;
            }
            state.events.emit(
                "messageUpdated",
                serde_json::json!({ "bufferId": buffer_id, "id": msg_id, "edited": false, "attachments": attachments }),
            );
        }
    });
}

/// A file the chat hosts, as a message's rendered row carries it: the tile the
/// site draws for a `[file=<id>]label[/file]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileTile {
    pub uuid: String,
    pub label: String,
    /// "image", "video", "audio" or whatever else the chat calls it.
    pub kind: String,
    /// The path on the chat's host, signature and all, which is what a fetch
    /// needs - as `hosted_path` built it from its parts.
    /// Empty while the file is still being processed.
    pub href: String,
    /// The chat is still processing the file (a video is transcoded, a large
    /// picture converted): its row carries a placeholder with no address, and
    /// is re-rendered when the file is ready.
    pub pending: bool,
    /// The box the site reserves for a file it is still processing: the
    /// `width` and `height` of the tile's placeholder `<svg>`, which is the
    /// size the finished file takes in the site's own page.
    pub size: Option<(u32, u32)>,
}

/// The path a file the chat hosts is at, put together again from its parts:
/// the file's id, the site's signature for it, and which view of it. Nothing
/// when any of them is anything but what it should be, since the path is asked
/// for with the account's session.
fn hosted_path(path: &str) -> Option<(String, String)> {
    let path = path.split(['?', '#']).next()?.strip_prefix("/chat/files/")?;
    let mut parts = path.split('/');
    let (Some(token), Some(view), None) = (parts.next(), parts.next(), parts.next()) else { return None };
    let (uuid, signature) = token.split_once('.')?;
    let plain_view = !view.is_empty() && view.len() <= 16 && view.bytes().all(|b| b.is_ascii_lowercase());
    (protocol::is_uuid(uuid) && crate::files::is_id(signature) && plain_view)
        .then(|| (uuid.to_ascii_lowercase(), format!("/chat/files/{uuid}.{signature}/{view}")))
}

/// The size a pending tile's placeholder box declares, if it declares a sane one.
fn pending_box(html: &str, after: usize) -> Option<(u32, u32)> {
    // Only this tile's own box: stop where the tile closes.
    let tile = &html[after..];
    let tile = &tile[..tile.find("</span></span>").map(|e| e + 7).unwrap_or(tile.len())];
    let at = tile.find("<svg")?;
    let tag = &tile[at..at + tile[at..].find('>')?];
    let dim = |name: &str| protocol::attr(tag, name)?.trim().parse::<u32>().ok().filter(|v| (1..=8192).contains(v));
    Some((dim("width")?, dim("height")?))
}

/// Every hosted-file tile in a rendered row, in order - the finished ones
/// (an element with the `bbcode-file` class and an `href`) and the ones still
/// processing (the same with `bbcode-file-pending`, which has no address).
///
/// A tile is found by its `data-attachment-uuid`, and read by its class list as
/// a list: a finished row may carry more classes than the one it was first
/// drawn with, and be any element, so neither is matched by the exact text of
/// a tag.
pub(super) fn file_tiles(html: &str) -> Vec<FileTile> {
    const KEY: &str = "data-attachment-uuid=\"";
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = html[from..].find(KEY) {
        let at = from + at;
        from = at + KEY.len();
        let Some(start) = html[..at].rfind('<') else { continue };
        let Some(end) = html[at..].find('>').map(|e| at + e) else { break };
        let tag = &html[start..end];
        let classes = protocol::attr(tag, "class").unwrap_or_default();
        if !classes.split_ascii_whitespace().any(|c| c == "bbcode-file") {
            continue;
        }
        let pending = classes.split_ascii_whitespace().any(|c| c == "bbcode-file-pending");
        // The id names the file kept for it, so it is an id or there is no tile.
        let Some(uuid) = protocol::attr(tag, "data-attachment-uuid").filter(|u| protocol::is_uuid(u)).map(|u| u.to_ascii_lowercase()) else { continue };
        let href = if pending {
            String::new()
        } else {
            let Some(href) = protocol::attr(tag, "href") else { continue };
            match hosted_path(&protocol::unescape_html(&href)) {
                Some((of, path)) if of == uuid => path,
                _ => continue,
            }
        };
        out.push(FileTile {
            uuid,
            label: protocol::attr(tag, "title").map(|t| protocol::unescape_html(&t)).unwrap_or_default(),
            kind: protocol::attr(tag, "data-file-kind").unwrap_or_else(|| "file".into()),
            href,
            pending,
            size: if pending { pending_box(html, end) } else { None },
        });
    }
    out
}

/// Writes every `[file=<id>]label[/file]` in a body as whatever `with` says for
/// it, and leaves the rest as it was.
pub(super) fn replace_file_tags(body: &str, mut with: impl FnMut(&str, &str) -> String) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some(at) = rest.find("[file=") {
        let after = &rest[at + 6..];
        let parsed = after.find(']').and_then(|close| {
            let id = &after[..close];
            let tail = &after[close + 1..];
            let end = tail.find("[/file]")?;
            (id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')).then(|| (id, &tail[..end], &tail[end + 7..]))
        });
        match parsed {
            Some((id, label, remainder)) => {
                out.push_str(&rest[..at]);
                out.push_str(&with(id, label));
                rest = remainder;
            }
            None => {
                out.push_str(&rest[..at + 6]);
                rest = &rest[at + 6..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A body with its file tags written as their labels - what is shown until the
/// files themselves have been fetched, and for any that cannot be.
pub(super) fn file_tags_as_labels(body: &str) -> String {
    replace_file_tags(body, |_, label| label.to_string())
}

/// As `file_tags_as_labels`, for what is shown while some of the files are
/// still being processed: those leave no text, because their placeholder
/// (`processing_placeholder`) says what they are and that they are coming.
pub(super) fn file_tags_with_progress(body: &str, tiles: &[FileTile]) -> String {
    replace_file_tags(body, |id, label| {
        let waiting = tiles.iter().any(|t| t.pending && t.uuid.eq_ignore_ascii_case(id));
        if waiting { String::new() } else { label.to_string() }
    })
}

/// What stands in a message for a file the chat is still processing: the box
/// the finished one will fill, saying so. The size is the one the site's own
/// placeholder declares - what it reserves in its page, so the row does not
/// move when the file arrives - and, where it declares none, the size it
/// usually gives (a video is a 16:9 player, a picture its 160 px tile).
pub(super) fn processing_placeholder(tile: &FileTile) -> crate::model::Attachment {
    let (kind, width, height) = match tile.kind.as_str() {
        "video" => ("video", 560, 315),
        "audio" => ("audio", 560, 52),
        "image" => ("image", 160, 160),
        _ => ("file", 560, 52),
    };
    let (width, height) = tile.size.unwrap_or((width, height));
    crate::model::Attachment {
        kind: kind.to_string(),
        filename: Some(tile.label.clone()),
        width: Some(width),
        height: Some(height),
        processing: true,
        ..Default::default()
    }
}

/// The pixel size of a picture on disk, read from its header.
async fn image_size(path: &std::path::Path) -> Option<(u32, u32)> {
    let bytes = tokio::fs::read(path).await.ok()?;
    let size = imagesize::blob_size(&bytes).ok()?;
    let (w, h) = (u32::try_from(size.width).ok()?, u32::try_from(size.height).ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// The file extension a label ends in, lower-cased, if it looks like one.
fn label_extension(label: &str) -> Option<String> {
    let ext = label.rsplit_once('.')?.1.to_ascii_lowercase();
    (!ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(ext)
}

/// Fetches the files a message carries and attaches them.
///
/// Like `spawn_attachment_resolve`, its own task: the message is shown at once
/// with the files' names, and gets its attachments a moment later. A file that
/// cannot be fetched stays as its name, which is the honest thing to show.
/// How long one fetch of a hosted file may take: a video of tens of megabytes over Tor
/// runs to minutes.
const FILE_FETCH_LIMIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub(super) fn spawn_file_resolve(state: AppState, http: http::HttpClient, host: &str, buffer_id: String, msg_id: String, body: String, tiles: Vec<FileTile>) {
    if tiles.is_empty() {
        return;
    }
    let host = host.to_string();
    tokio::spawn(async move {
        for (attempt, pause) in std::iter::once(None).chain(FILE_ASK_AGAIN.iter().copied().map(Some)).enumerate() {
            if let Some(pause) = pause {
                tokio::time::sleep(pause).await;
                // Gone, or given its files by something else in the meantime (a replay of it).
                match state.store.get_message(&buffer_id, &msg_id) {
                    Ok(Some(m)) if m.attachments.iter().filter(|a| !a.processing).count() < tiles.len() => {}
                    _ => return,
                }
                tracing::info!("sneedchat: asking again for the files of {msg_id} (attempt {})", attempt + 1);
            }
            if !resolve_files(&state, &http, &host, &buffer_id, &msg_id, &body, &tiles).await {
                return;
            }
        }
    });
}

/// When a file that could not be fetched is asked for again: a file the site has just
/// finished converting is not always on the uploads host yet, and a fetch can be dropped
/// on its way.
const FILE_ASK_AGAIN: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(60),
    std::time::Duration::from_secs(5 * 60),
    std::time::Duration::from_secs(15 * 60),
];

/// One go at a message's files (see `spawn_file_resolve`): whether some file that
/// could be fetched later was not.
async fn resolve_files(state: &AppState, http: &http::HttpClient, host: &str, buffer_id: &str, msg_id: &str, body: &str, tiles: &[FileTile]) -> bool {
    {
        let dir = attachment_cache_dir();
        let mut attachments = Vec::new();
        let mut kept = std::collections::HashSet::new();
        // Fetched, but not what it said it was: asking again would bring the same.
        let mut refused = std::collections::HashSet::new();
        for tile in tiles {
            // Not there yet: its place is held, and its row is re-rendered when
            // it is, which runs this again.
            if tile.pending || tile.href.is_empty() {
                attachments.push(processing_placeholder(tile));
                continue;
            }
            let kind = match tile.kind.as_str() {
                "image" | "video" | "audio" => tile.kind.as_str(),
                _ => "file",
            };
            // What the caches keep by name; the file's own name is on the attachment.
            let ext = crate::files::cache_extension(Some(&tile.label), None, crate::files::OTHER);
            // A cached copy, whatever it was named by.
            let mut local: Option<std::path::PathBuf> = None;
            let mut found = tokio::fs::read_dir(&dir).await.ok();
            while let Some(entries) = found.as_mut() {
                match entries.next_entry().await {
                    Ok(Some(e)) if e.file_name().to_string_lossy().starts_with(&format!("{}.", tile.uuid)) => {
                        local = Some(e.path());
                        break;
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            if local.is_none() {
                let url = format!("https://{host}{}", tile.href);
                // The uploads host now and then drops a request (as it does an avatar's):
                // a file is asked for again a couple of times before it is given up on.
                let mut fetched = tokio::time::timeout(FILE_FETCH_LIMIT, http.get_file_bytes(&url)).await;
                for pause in [3u64, 10] {
                    let worth_asking_again = match &fetched {
                        Ok(Ok((status, _))) => *status == 429 || (500..600).contains(status),
                        // A dropped request, but not one that ran out of time.
                        Ok(Err(e)) => !format!("{e:#}").contains("timed out"),
                        Err(_) => false,
                    };
                    if !worth_asking_again {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(pause)).await;
                    fetched = tokio::time::timeout(FILE_FETCH_LIMIT, http.get_file_bytes(&url)).await;
                }
                match fetched {
                    Ok(Ok((status, bytes))) if is_content(status) && !bytes.is_empty() => {
                        // What the bytes are, not what the label says: the chat's
                        // own file is checked the way any attachment is, for
                        // pictures and video, and kept by its label's extension
                        // otherwise.
                        let ext = match kind {
                            "image" | "video" if !is_attachment_media(&bytes) => {
                                tracing::info!("sneedchat: file {} was not the media it claimed", tile.uuid);
                                refused.insert(tile.uuid.clone());
                                continue;
                            }
                            "image" | "video" => sniff_image_ext(&bytes).unwrap_or(ext),
                            _ => ext,
                        };
                        if let Some(path) = crate::files::in_folder(&dir, &format!("{}.{ext}", tile.uuid)) {
                            if crate::files::keep(&path, &bytes).await.is_ok() {
                                local = Some(path);
                            }
                        }
                    }
                    Ok(Ok((status, _))) => tracing::info!("sneedchat: file {} answered HTTP {status}", tile.uuid),
                    Ok(Err(e)) => tracing::info!("sneedchat: fetching file {}: {e:#}", tile.uuid),
                    Err(_) => tracing::info!("sneedchat: file {} fetch timed out", tile.uuid),
                }
            }
            let Some(path) = local else { continue };
            kept.insert(tile.uuid.clone());
            // A picture's own size, so the row can hold its place before the
            // picture is decoded, as it held the placeholder's.
            let dims = if kind == "image" { image_size(&path).await } else { None };
            attachments.push(crate::model::Attachment {
                kind: kind.to_string(),
                filename: Some(tile.label.clone()),
                path: Some(format!("file://{}", path.display())),
                width: dims.map(|d| d.0),
                height: dims.map(|d| d.1),
                ..Default::default()
            });
        }
        let missed = tiles.iter().any(|t| !t.pending && !t.href.is_empty() && !kept.contains(&t.uuid) && !refused.contains(&t.uuid));
        if attachments.is_empty() {
            // Nothing could be fetched. If the message still holds a placeholder for
            // these files, it goes: it would say "Processing" for good.
            let held = state.store.get_message(buffer_id, msg_id).ok().flatten().is_some_and(|m| m.attachments.iter().any(|a| a.processing));
            if !held {
                return missed;
            }
        }
        // The names of what is now attached leave the text; any that could not
        // be fetched stay in it.
        let text = replace_file_tags(body, |id, label| {
            let id = id.to_ascii_lowercase();
            // Fetched, or still coming (its placeholder says so): no text.
            if kept.contains(&id) || tiles.iter().any(|t| t.pending && t.uuid == id) {
                String::new()
            } else {
                label.to_string()
            }
        });
        let text = text.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        state.runtime.update_message_body_only(state, buffer_id, msg_id, text.trim());
        if let Err(e) = state.store.update_message_attachments(buffer_id, msg_id, &attachments) {
            tracing::debug!("sneedchat: recording files for {msg_id}: {e}");
            return false;
        }
        state.events.emit("messageUpdated", serde_json::json!({ "bufferId": buffer_id, "id": msg_id, "edited": false, "attachments": attachments }));
        missed
    }
}

/// A link to a file the chat hosts, found in a message from somewhere else.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HostedLink {
    /// The link as written, with any `<` `>` around it.
    pub matched: String,
    /// The file's id and signature as the site wrote them: `<uuid>.<signature>`.
    pub token: String,
    pub uuid: String,
    /// What was said just before the link, if it is a file name, as a
    /// forum client prints it: `picture.png <https://...>`.
    pub label: Option<String>,
}

/// The chat's own file links - `https://kiwifarms.net/chat/files/<id>.<sig>/view`
/// (or `/thumb`, `/video`, `/poster`) - in a body written in IRC or XMPP, where
/// the chat's uploader leaves a bare address and nothing says what it is.
pub(crate) fn find_hosted_links(body: &str) -> Vec<HostedLink> {
    const HOSTS: [&str; 4] = ["kiwifarms.net", "kiwifarms.st", "www.kiwifarms.st", DEFAULT_ONION];
    const VIEWS: [&str; 5] = ["view", "thumb", "video", "poster", "download"];
    let mut out: Vec<HostedLink> = Vec::new();
    let mut from = 0;
    while let Some(at) = body[from..].find("/chat/files/") {
        let at = from + at;
        from = at + "/chat/files/".len();
        let head = &body[..at];
        let Some(scheme) = ["https://", "http://"].into_iter().find_map(|s| {
            HOSTS.iter().find_map(|h| head.ends_with(&format!("{s}{h}")).then(|| s.len() + h.len()))
        }) else {
            continue;
        };
        let start = at - scheme;
        let tail = &body[from..];
        let len = tail.find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '[' | ']' | '"' | '\'' | ')')).unwrap_or(tail.len());
        let path = tail[..len].split('?').next().unwrap_or("");
        let mut parts = path.split('/');
        let (Some(token), Some(view), None) = (parts.next(), parts.next(), parts.next()) else { continue };
        if !VIEWS.contains(&view) {
            continue;
        }
        let Some((uuid, sig)) = token.split_once('.') else { continue };
        if !protocol::is_uuid(uuid) || !crate::files::is_id(sig) {
            continue;
        }
        let end = from + len;
        let (mstart, mend) = if body[..start].ends_with('<') && body[end..].starts_with('>') { (start - 1, end + 1) } else { (start, end) };
        let label = body[..mstart]
            .trim_end()
            .rsplit(char::is_whitespace)
            .next()
            .filter(|w| label_extension(w).is_some() && w.len() > 2)
            .map(str::to_string);
        if out.iter().any(|l| l.uuid.eq_ignore_ascii_case(uuid)) {
            continue;
        }
        out.push(HostedLink { matched: body[mstart..mend].to_string(), token: token.to_string(), uuid: uuid.to_ascii_lowercase(), label });
    }
    out
}

/// A picture or video the chat hosts, linked from a message on another service
/// (IRC, XMPP), is fetched through a Sneedchat account's own session and shown
/// as the media it is. The chat's gate turns away anything that is not a signed-in
/// browser, so the window cannot look at the link itself; this is the content
/// check, made where a session exists. With no Sneedchat account connected the
/// link stays a link. Spawned: the message is already out.
pub(crate) fn hosted_links_later(state: &AppState, account_id: &str, buffer_id: &str, msg_id: &str, body: &str) {
    if !body.contains("/chat/files/") {
        return;
    }
    let links = find_hosted_links(body);
    if links.is_empty() {
        return;
    }
    let Some((http, host)) = ({
        let map = clients().lock().unwrap();
        // The Sneedchat account's own messages are handled by its own reader.
        if map.contains_key(account_id) { None } else { map.values().next().cloned() }
    }) else {
        return;
    };
    let (state, buffer_id, msg_id, body) = (state.clone(), buffer_id.to_string(), msg_id.to_string(), body.to_string());
    tokio::spawn(async move {
        let dir = attachment_cache_dir();
        let mut attachments = Vec::new();
        let mut text = body.clone();
        for link in links {
            let mut found: Option<(std::path::PathBuf, &'static str)> = None;
            let mut cached = tokio::fs::read_dir(&dir).await.ok();
            while let Some(entries) = cached.as_mut() {
                match entries.next_entry().await {
                    Ok(Some(e)) if e.file_name().to_string_lossy().starts_with(&format!("{}.", link.uuid)) => {
                        let ext = e.path().extension().and_then(|x| x.to_str()).unwrap_or("").to_string();
                        found = Some((e.path(), if matches!(ext.as_str(), "mp4" | "webm") { "video" } else { "image" }));
                        break;
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            if found.is_none() {
                // A picture is at /view and a video at /video; whichever answers with media is what it is.
                for view in ["view", "video"] {
                    let url = format!("https://{host}/chat/files/{}/{view}", link.token);
                    let Ok(Ok((status, bytes))) = tokio::time::timeout(FILE_FETCH_LIMIT, http.get_file_bytes(&url)).await else {
                        continue;
                    };
                    if !is_content(status) || !is_attachment_media(&bytes) {
                        continue;
                    }
                    let ext = sniff_image_ext(&bytes).unwrap_or(if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) { "webm" } else { "bmp" });
                    let path = dir.join(format!("{}.{ext}", link.uuid));
                    if crate::files::keep(&path, &bytes).await.is_ok() {
                        found = Some((path, if matches!(ext, "mp4" | "webm") { "video" } else { "image" }));
                    }
                    break;
                }
            }
            let Some((path, kind)) = found else { continue };
            attachments.push(crate::model::Attachment {
                kind: kind.to_string(),
                filename: link.label.clone(),
                path: Some(format!("file://{}", path.display())),
                ..Default::default()
            });
            text = text.replace(&link.matched, "");
            if let Some(label) = &link.label {
                if let Some(at) = text.rfind(label.as_str()) {
                    text.replace_range(at..at + label.len(), "");
                }
            }
        }
        if attachments.is_empty() {
            // Nothing could be fetched. If the message still holds a placeholder for
            // these files, it goes: it would say "Processing" for good.
            let held = state.store.get_message(&buffer_id, &msg_id).ok().flatten().is_some_and(|m| m.attachments.iter().any(|a| a.processing));
            if !held {
                return;
            }
        }
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        state.runtime.update_message_body_only(&state, &buffer_id, &msg_id, &text);
        if let Err(e) = state.store.update_message_attachments(&buffer_id, &msg_id, &attachments) {
            tracing::debug!("hosted links: recording files for {msg_id}: {e}");
            return;
        }
        state.events.emit("messageUpdated", serde_json::json!({ "bufferId": buffer_id, "id": msg_id, "edited": false, "attachments": attachments }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_avatar_waits_and_a_new_url_does_not() {
        note_outcome("u-failing", "https://a.onion/data/avatars/1.jpg", false);
        assert!(recently_failed("u-failing", "https://a.onion/data/avatars/1.jpg"));
        assert!(!recently_failed("u-failing", "https://a.onion/data/avatars/2.jpg"), "a new picture was held back by the old one failing");
        assert!(!recently_failed("u-other", "https://a.onion/data/avatars/1.jpg"));
        note_outcome("u-failing", "https://a.onion/data/avatars/1.jpg", true);
        assert!(!recently_failed("u-failing", "https://a.onion/data/avatars/1.jpg"));
    }

    #[test]
    fn every_key_a_cached_picture_can_keep_is_one_restore_recognises() {
        // The three shapes catalogue.rs caches pictures under: a member's id,
        // an emoticon's fnv key and a reaction's code key. If any of the three
        // stops being recognisable here, a picture the sweep has taken stays
        // broken for good (#364).
        assert!(is_avatar_cache_key("7421"));
        assert!(is_avatar_cache_key("01a1f9da-f862-76ba-96aa-cd33035ff4b0"));
        assert!(is_avatar_cache_key(&format!("emoticon-{:016x}", super::super::catalogue::fnv("https://kiwifarms.st/styles/custom/emotes/svg/chris-smile.svg"))));
        assert!(is_avatar_cache_key(&format!("reaction-{}", "reaction_1")));
        // Names no picture was ever cached under.
        assert!(!is_avatar_cache_key(""));
        assert!(!is_avatar_cache_key("emoticon-"));
        assert!(!is_avatar_cache_key("emoticon-deadbeef"));
        assert!(!is_avatar_cache_key("reaction-"));
        assert!(!is_avatar_cache_key("reaction-reaction_1.png"));
        assert!(!is_avatar_cache_key("../7421"));
    }

    /// Finding D12: a member's id comes off the wire and names a file.
    #[tokio::test]
    async fn an_id_that_is_not_one_touches_neither_the_disk_nor_the_site() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let http = http::HttpClient::new(crate::net::tor::Transport::Direct, http::CookieJar::for_site(&format!("https://{host}")), "t".into());
        let dir = scratch("ids");
        std::fs::write(dir.join("kept.png"), b"\x89PNG\r\n\x1a\n.....").unwrap();
        let below = dir.join("below");
        std::fs::create_dir(&below).unwrap();
        for id in ["../kept", "..\\kept", "/etc/passwd", "\\\\host\\share\\x", "C:x", "x:y", "a.b", "", "01a1f9da-f862-76ba-96aa-cd33035ff4b0/.."] {
            assert!(cached_avatar_path(&http, &host, id, "/data/avatars/1.jpg").await.is_none(), "{id}");
            assert!(fetch_avatar(&http, id, &format!("https://{host}/a.jpg")).await.is_none(), "{id}");
            assert!(cached_avatar_file(&below, id).await.is_none(), "{id}");
        }
        assert!(dir.join("kept.png").exists());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept()).await.is_err(), "the site was asked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finding D2: an address in a frame is fetched only where the forum's pictures are.
    #[test]
    fn a_picture_is_fetched_from_the_forum_and_from_nowhere_a_frame_names() {
        for (raw, url) in [
            ("/data/avatars/m/7/7421.jpg?1", "https://kiwifarms.st/data/avatars/m/7/7421.jpg?1"),
            ("https://uploads.kiwifarms.st/data/a.webp", "https://uploads.kiwifarms.st/data/a.webp"),
            ("https://no-cookie.kiwifarms.net/a.svg", "https://no-cookie.kiwifarms.net/a.svg"),
            ("https://secure.gravatar.com/avatar/abc?s=96", "https://secure.gravatar.com/avatar/abc?s=96"),
        ] {
            assert_eq!(picture_url("kiwifarms.st", raw).as_deref(), Some(url));
        }
        for raw in ["https://example.org/a.png", "//example.org/a.png", "http://kiwifarms.st/a.png", "https://notkiwifarms.st/a.png", "https://kiwifarms.st:8443/a.png", "\\\\example.org\\a.png", "file:///etc/passwd", "https://192.168.1.1/"] {
            assert_eq!(picture_url("kiwifarms.st", raw), None, "{raw}");
        }
        assert_eq!(picture_url("forum.example:8443", "/a.png").as_deref(), Some("https://forum.example:8443/a.png"));
    }

    const FILE_ID: &str = "01a20121-8d6d-7206-8819-e1a2c93fa812";

    /// Finding D3: what is asked for with the account's session is put together from checked parts.
    #[test]
    fn a_link_with_anything_else_in_its_parts_is_left_a_link() {
        for path in ["x/../../account/a-png.5/", "a\\..\\b-png.5/", "%2e%2e/b-png.5/", "a%2fb-png.5/", "?x=a-png.5/", "a#b-png.5/", "a?b-png.5/", "a.b-png.5/", "a&b-png.5"] {
            let link = format!("https://kiwifarms.st/attachments/{path}");
            assert!(find_attachment_url(&link).is_none(), "{link}");
            assert!(find_resolvable(&link, "kiwifarms.st").is_none(), "{link}");
            let short = format!("/attachments/{path}");
            assert_eq!(expand_attachment_paths(&short, "kiwifarms.st"), short);
        }
        for path in [
            "attachments/9671/9671535-a/../b.avif",
            "attachments/9671/9671535-a\\..\\b.avif",
            "attachments/9671/9671535-a%2f..b.avif",
            "attachments/9671/9671535-a#b.avif",
            "attachments/9671/9671535-a.b.avif",
            "attachments/9671/9671535-a.avif?x=1",
            "attachments/9671/9671535-a.avif?hash=a&b=c",
            "attachments/9671/9671535-a.avif?hash=a/../b",
            "attachments/9671/9671535-a.avif?hash=a%26b",
            "attachments/9671/9671535-a.avif?hash=a#b",
        ] {
            let link = format!("https://uploads.kiwifarms.st/data/{path}");
            assert!(find_upload_url(&link).is_none(), "{link}");
        }
        for token in ["a/../b", "a\\b", "a%2fb", "a.b", "a#b", ""] {
            let link = format!("https://kiwifarms.net/chat/files/{FILE_ID}.{token}/view");
            assert!(find_hosted_links(&link).is_empty(), "{link}");
        }
        assert!(find_hosted_links("https://kiwifarms.net/chat/files/------------------------------------.sig/view").is_empty());
    }

    #[test]
    fn an_attachment_is_asked_for_by_its_number_and_opened_by_its_link() {
        let r = find_resolvable("https://kiwifarms.st/attachments/seal-png.9609686/", DEFAULT_ONION).unwrap();
        assert_eq!(r.fetch_url, format!("https://{DEFAULT_ONION}/attachments/9609686/"));
        assert_eq!(r.page_url.as_deref(), Some("https://kiwifarms.st/attachments/seal-png.9609686/"));
        // The end of a sentence is not part of a link.
        let (matched, .., ask) = find_upload_url("(https://uploads.kiwifarms.st/data/video/9667/9667943-6f0f.mp4?hash=pj-hdmJ9mQ).").unwrap();
        assert!(matched.ends_with("hash=pj-hdmJ9mQ") && ask.ends_with("9667943-6f0f.mp4?hash=pj-hdmJ9mQ"));
    }

    #[test]
    fn a_tile_whose_address_is_not_its_own_file_is_no_tile() {
        let tile = |uuid: &str, href: &str| file_tiles(&format!(r#"<a class="bbcode-file" title="a.png" data-attachment-uuid="{uuid}" data-file-kind="image" href="{href}">"#));
        let good = tile(FILE_ID, &format!("/chat/files/{FILE_ID}.sig-1/view"));
        assert_eq!(good[0].href, format!("/chat/files/{FILE_ID}.sig-1/view"));
        for href in [
            "/account/delete".to_string(),
            format!("@example.org/chat/files/{FILE_ID}.sig/view"),
            format!(".example.org/chat/files/{FILE_ID}.sig/view"),
            format!("https://example.org/chat/files/{FILE_ID}.sig/view"),
            format!("/chat/files/{FILE_ID}.sig/../../account"),
            format!("/chat/files/{FILE_ID}.a\\b/view"),
            format!("/chat/files/{FILE_ID}.sig/%2e%2e"),
            "/chat/files/01a1f9da-f862-76ba-96aa-cd33035ff4b0.sig/view".to_string(),
        ] {
            assert!(tile(FILE_ID, &href).is_empty(), "{href}");
        }
        for uuid in ["..\\..\\x", "../x", "C:x", ""] {
            assert!(tile(uuid, &format!("/chat/files/{FILE_ID}.sig/view")).is_empty(), "{uuid}");
        }
    }

    #[test]
    fn a_hosted_link_pasted_into_irc_is_found_with_its_file_name() {
        let body = "ok but if i just take the url <autistic_integrity>\nbrave_dCnDywAQbw.png <https://kiwifarms.net/chat/files/01a20121-8d6d-7206-8819-e1a2c93fa812.j-t_jG5GmzsoH0E5-7CgUA/view>\nand change the world view to thumb it works";
        let links = find_hosted_links(body);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uuid, "01a20121-8d6d-7206-8819-e1a2c93fa812");
        assert_eq!(links[0].token, "01a20121-8d6d-7206-8819-e1a2c93fa812.j-t_jG5GmzsoH0E5-7CgUA");
        assert_eq!(links[0].label.as_deref(), Some("brave_dCnDywAQbw.png"));
        assert!(links[0].matched.starts_with("<https://") && links[0].matched.ends_with("/view>"));
    }

    #[test]
    fn other_hosts_and_other_paths_are_not_hosted_links() {
        for no in [
            "https://example.com/chat/files/01a20121-8d6d-7206-8819-e1a2c93fa812.sig/view",
            "https://kiwifarms.net/chat/files/not-a-uuid.sig/view",
            "https://kiwifarms.net/chat/files/01a20121-8d6d-7206-8819-e1a2c93fa812.sig/other",
            "nothing here",
        ] {
            assert!(find_hosted_links(no).is_empty(), "{no}");
        }
        // The same file by two of its views is one file.
        let two = "https://kiwifarms.net/chat/files/01a20121-8d6d-7206-8819-e1a2c93fa812.s/thumb https://kiwifarms.net/chat/files/01a20121-8d6d-7206-8819-e1a2c93fa812.s/view";
        assert_eq!(find_hosted_links(two).len(), 1);
    }

    #[test]
    fn matches_the_real_reported_url() {
        let body = "look at this https://kiwifarms.st/attachments/sam-consent-accident-webp.5648955/ what a guy";
        let (matched, id, ext) = find_attachment_url(body).expect("should match");
        assert_eq!(matched, "https://kiwifarms.st/attachments/sam-consent-accident-webp.5648955/");
        assert_eq!(id, "5648955");
        assert_eq!(ext, "webp");
    }

    /// The format the site's own uploader now hands back for a photograph.
    /// Recognised by the sniffer and cacheable long before it was on the list
    /// of extensions worth embedding, so an avif attachment was fetched and
    /// then shown as a link.
    #[test]
    fn an_avif_attachment_is_a_picture_like_any_other() {
        let (matched, id, ext) =
            find_attachment_url("https://kiwifarms.st/attachments/a-photo-avif.123/").expect("should match");
        assert_eq!(matched, "https://kiwifarms.st/attachments/a-photo-avif.123/");
        assert_eq!(id, "123");
        assert_eq!(ext, "avif");
    }

    #[test]
    fn matches_without_a_trailing_slash() {
        let (matched, id, ext) = find_attachment_url("https://kiwifarms.st/attachments/foo-bar-png.42").expect("should match");
        assert_eq!(matched, "https://kiwifarms.st/attachments/foo-bar-png.42");
        assert_eq!(id, "42");
        assert_eq!(ext, "png");
    }

    #[test]
    fn a_bare_attachment_path_is_given_the_host_the_account_connects_to() {
        let clear = "https://kiwifarms.st/attachments/seal-png.9609686/";
        assert_eq!(expand_attachment_paths("/attachments/seal-png.9609686/", KIWIFARMS_CLEARNET_HOST), clear);
        assert_eq!(expand_attachment_paths("look /attachments/seal-png.9609686/ lol", KIWIFARMS_CLEARNET_HOST), format!("look {clear} lol"));
        assert_eq!(expand_attachment_paths("[img]/attachments/seal-png.9609686/[/img]", KIWIFARMS_CLEARNET_HOST), format!("[img]{clear}[/img]"));
        // Through Tor, the onion address instead.
        let onion = format!("https://{DEFAULT_ONION}/attachments/seal-png.9609686/");
        assert_eq!(expand_attachment_paths("/attachments/seal-png.9609686/", DEFAULT_ONION), onion);
        // Without the trailing slash, as people type it too.
        assert_eq!(
            expand_attachment_paths("/attachments/seal-png.9609686", KIWIFARMS_CLEARNET_HOST),
            "https://kiwifarms.st/attachments/seal-png.9609686"
        );
        // And the result is an attachment link like any other.
        assert!(find_attachment_url(&expand_attachment_paths("/attachments/seal-png.9609686/", DEFAULT_ONION)).is_some());
    }

    #[test]
    fn only_a_standalone_attachment_shaped_path_is_expanded() {
        for left_alone in [
            "https://kiwifarms.st/attachments/seal-png.9609686/",
            "https://example.com/attachments/seal-png.9609686/",
            "see site/attachments/seal-png.9609686/",
            "/attachments/report-txt.7/",
            "/attachments/seal-png.notanid/",
            "the /attachments/ folder",
            "nothing here",
        ] {
            assert_eq!(expand_attachment_paths(left_alone, KIWIFARMS_CLEARNET_HOST), left_alone, "{left_alone}");
        }
    }

    #[test]
    fn matches_the_onion_host_too() {
        let url = format!("https://{}/attachments/clip-mp4.99/", super::DEFAULT_ONION);
        let (matched, id, ext) = find_attachment_url(&url).expect("should match");
        assert_eq!(matched, url);
        assert_eq!(id, "99");
        assert_eq!(ext, "mp4");
    }

    #[test]
    fn stops_at_a_bracket_or_whitespace() {
        let (matched, ..) = find_attachment_url("[url=https://kiwifarms.st/attachments/x-webp.1/]click[/url]").expect("should match");
        assert_eq!(matched, "https://kiwifarms.st/attachments/x-webp.1/");
    }

    #[test]
    fn rejects_a_non_media_extension() {
        assert!(find_attachment_url("https://kiwifarms.st/attachments/report-txt.7/").is_none());
    }

    #[test]
    fn rejects_a_non_numeric_id() {
        assert!(find_attachment_url("https://kiwifarms.st/attachments/foo-webp.abc/").is_none());
    }

    #[test]
    fn rejects_an_unrelated_host() {
        assert!(find_attachment_url("https://example.com/attachments/foo-webp.5/").is_none());
    }

    #[test]
    fn rejects_a_path_with_no_extension_suffix() {
        // No "-<ext>" segment before the numeric id at all.
        assert!(find_attachment_url("https://kiwifarms.st/attachments/justaname.5/").is_none());
    }

    #[test]
    fn names_an_image_by_its_own_bytes() {
        assert_eq!(sniff_image_ext(b"\x89PNG\r\n\x1a\n....."), Some("png"));
        assert_eq!(sniff_image_ext(b"\xff\xd8\xff\xe0 jfif"), Some("jpg"));
        assert_eq!(sniff_image_ext(b"GIF89a......"), Some("gif"));
        assert_eq!(sniff_image_ext(b"RIFF\x00\x00\x00\x00WEBPVP8 "), Some("webp"));
        assert_eq!(sniff_image_ext(b"\x00\x00\x00\x20ftypavif...."), Some("avif"));
        assert_eq!(sniff_image_ext(b"\x00\x00\x00\x20ftypisom...."), Some("mp4"));
    }

    #[test]
    fn a_riff_that_is_not_a_webp_is_not_claimed() {
        // RIFF also fronts WAV and AVI; only the WEBP form is an image here.
        assert_eq!(sniff_image_ext(b"RIFF\x00\x00\x00\x00WAVEfmt "), None);
        assert_eq!(sniff_image_ext(b"nothing recognisable"), None);
        assert_eq!(sniff_image_ext(b""), None);
    }

    /// The regression this whole change exists for: the site serves WebP from
    /// a .jpg URL, so entries cached before sniffing carry the wrong name.
    #[tokio::test]
    async fn a_mislabelled_cache_entry_is_discarded_so_it_gets_refetched() {
        let dir = std::env::temp_dir().join(format!("nobilis-avatar-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join("42.jpg");
        std::fs::write(&stale, b"RIFF\x00\x00\x00\x00WEBPVP8 payload").unwrap();

        assert!(cached_avatar_file(&dir, "42").await.is_none(), "kept a WebP named .jpg");
        assert!(!stale.exists(), "left the mislabelled file behind");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The gate answers 203 in a file's place, and an HTML page is no
    /// attachment whatever status it came with.
    #[test]
    fn only_the_file_itself_is_kept() {
        assert!(is_content(200));
        assert!(!is_content(http::GATE_STATUS));
        assert!(!is_content(404));
        assert!(is_attachment_media(b"\xff\xd8\xff\xe0 jfif"));
        assert!(is_attachment_media(&[0x1a, 0x45, 0xdf, 0xa3, 0, 0]));
        assert!(!is_attachment_media(b"<!DOCTYPE html>"));
        assert!(!is_attachment_media(b""));
    }

    #[tokio::test]
    async fn a_correctly_named_entry_is_reused() {
        let dir = std::env::temp_dir().join(format!("nobilis-avatar-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("7.webp");
        std::fs::write(&good, b"RIFF\x00\x00\x00\x00WEBPVP8 payload").unwrap();

        assert_eq!(cached_avatar_file(&dir, "7").await.as_deref(), Some(good.as_path()));
        // A real JPEG under .jpg must also survive - this must not re-fetch
        // every avatar on every message.
        let jpg = dir.join("8.jpg");
        std::fs::write(&jpg, b"\xff\xd8\xff\xe0 jfif payload").unwrap();
        assert_eq!(cached_avatar_file(&dir, "8").await.as_deref(), Some(jpg.as_path()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_direct_picture_link_from_the_uploads_host_is_found() {
        let body = "[img]https://uploads.kiwifarms.st/data/attachments/9671/9671535-a2e5ae0d55aadd338162770b3fa79f97-alt.avif?hash=-d_TarFo41[/img]";
        let (matched, id, ext, ask) = find_upload_url(body).expect("a link");
        assert_eq!(matched, "https://uploads.kiwifarms.st/data/attachments/9671/9671535-a2e5ae0d55aadd338162770b3fa79f97-alt.avif?hash=-d_TarFo41");
        assert_eq!((id.as_str(), ext.as_str()), ("9671535", "avif"));
        assert_eq!(ask, "/data/attachments/9671/9671535-a2e5ae0d55aadd338162770b3fa79f97-alt.avif?hash=-d_TarFo41");
    }

    #[test]
    fn a_video_link_with_or_without_its_hash_is_found() {
        let (matched, id, ext, ask) = find_upload_url("look https://uploads.kiwifarms.st/data/video/9667/9667943-6f0fa527b905c385fe7c60efee19011c.mp4?hash=pj-hdmJ9mQ so good").unwrap();
        assert!(matched.ends_with("hash=pj-hdmJ9mQ"));
        assert_eq!((id.as_str(), ext.as_str()), ("9667943", "mp4"));
        assert!(ask.starts_with("/data/video/9667/"));
        let (matched, ..) = find_upload_url("@skrod, https://uploads.kiwifarms.st/data/video/9663/9663232-d3e363a800d4828bc2fd29edbde6dfbd.mp4").unwrap();
        assert!(matched.ends_with(".mp4"));
    }

    #[test]
    fn nothing_but_the_forums_own_uploads_host_and_shape_is_taken() {
        for not in [
            "https://example.com/data/attachments/9671/9671535-abc-alt.avif",
            "https://uploads.kiwifarms.st/data/attachments/9671/9671535-abc.exe",
            "https://uploads.kiwifarms.st/data/other/9671/9671535-abc.avif",
            "https://uploads.kiwifarms.st/data/attachments/x/9671535-abc.avif",
            "https://uploads.kiwifarms.st/data/attachments/9671/notanumber-abc.avif",
            "https://uploads.kiwifarms.st/data/attachments/9671/9671535.avif",
            "https://uploads.kiwifarms.st/data/attachments/9671/../9671535-abc.avif",
        ] {
            assert!(find_upload_url(not).is_none(), "{not}");
        }
    }

    #[test]
    fn the_earliest_of_the_two_kinds_is_the_one_fetched() {
        let page = "https://kiwifarms.st/attachments/cat-png.123/";
        let upload = "https://uploads.kiwifarms.st/data/attachments/9671/9671535-abc-alt.avif?hash=x";
        let r = find_resolvable(&format!("{upload} then {page}"), "kiwifarms.st").unwrap();
        assert_eq!(r.id, "9671535");
        let r = find_resolvable(&format!("{page} then {upload}"), "kiwifarms.st").unwrap();
        assert_eq!(r.id, "123");
    }

    #[test]
    fn it_is_asked_for_where_this_account_reaches_the_forum() {
        let upload = "https://uploads.kiwifarms.st/data/attachments/9671/9671535-abc-alt.avif?hash=x";
        assert_eq!(find_resolvable(upload, "kiwifarms.st").unwrap().fetch_url, upload, "on the open internet, its uploads host");
        let through_tor = find_resolvable(upload, DEFAULT_ONION).unwrap().fetch_url;
        assert_eq!(through_tor, format!("https://{DEFAULT_ONION}/data/attachments/9671/9671535-abc-alt.avif?hash=x"), "through Tor, the onion address");
    }

    #[test]
    fn the_tags_that_held_a_link_go_with_it() {
        let link = "https://uploads.kiwifarms.st/data/attachments/9671/9671535-abc-alt.avif?hash=x";
        assert_eq!(without_link(&format!("[img]{link}[/img]"), link), "");
        assert_eq!(without_link(&format!("reminds me of him [img]{link}[/img]"), link), "reminds me of him");
        assert_eq!(without_link(&format!("look {link}"), link), "look");
    }

    const UPLOAD: &str = "/data/attachments/9671/9671535-a2e5ae0d55aadd338162770b3fa79f97-alt.avif?hash=-d_TarFo41";

    #[test]
    fn a_direct_file_link_loses_its_domain_and_is_given_the_one_this_account_reaches_the_forum_at() {
        // As the chat has it: wrapped, with the uploads host.
        let theirs = format!("[img]https://uploads.kiwifarms.st{UPLOAD}[/img]");
        assert_eq!(expand_attachment_paths(&theirs, KIWIFARMS_CLEARNET_HOST), theirs, "on the open internet it is already the right one");
        // Through Tor, the onion address: the clearnet one is not asked.
        assert_eq!(expand_attachment_paths(&theirs, DEFAULT_ONION), format!("[img]https://{DEFAULT_ONION}{UPLOAD}[/img]"));
    }

    #[test]
    fn whichever_address_the_link_was_copied_with_it_comes_out_as_this_accounts_own() {
        let want_clear = format!("https://uploads.kiwifarms.st{UPLOAD}");
        let want_onion = format!("https://{DEFAULT_ONION}{UPLOAD}");
        for origin in ["https://uploads.kiwifarms.st", "https://kiwifarms.st", "https://www.kiwifarms.st", &format!("https://{DEFAULT_ONION}"), &format!("http://{DEFAULT_ONION}")] {
            let text = format!("look {origin}{UPLOAD} lol");
            assert_eq!(expand_attachment_paths(&text, KIWIFARMS_CLEARNET_HOST), format!("look {want_clear} lol"), "{origin}");
            assert_eq!(expand_attachment_paths(&text, DEFAULT_ONION), format!("look {want_onion} lol"), "{origin}");
        }
    }

    #[test]
    fn typed_short_it_is_the_same() {
        assert_eq!(expand_attachment_paths(UPLOAD, KIWIFARMS_CLEARNET_HOST), format!("https://uploads.kiwifarms.st{UPLOAD}"));
        assert_eq!(expand_attachment_paths(&format!("[img]{UPLOAD}[/img]"), DEFAULT_ONION), format!("[img]https://{DEFAULT_ONION}{UPLOAD}[/img]"));
        assert_eq!(
            expand_attachment_paths("/data/video/9667/9667943-6f0fa527b905c385fe7c60efee19011c.mp4?hash=pj-hdmJ9mQ", DEFAULT_ONION),
            format!("https://{DEFAULT_ONION}/data/video/9667/9667943-6f0fa527b905c385fe7c60efee19011c.mp4?hash=pj-hdmJ9mQ")
        );
    }

    #[test]
    fn only_the_forums_own_files_on_its_own_addresses_are_touched() {
        for left_alone in [
            "https://example.com/data/attachments/9671/9671535-abc-alt.avif",
            "https://kiwifarms.st/threads/some-thread.123/",
            "https://kiwifarms.st/data/other/9671/9671535-abc.avif",
            "see site/data/attachments/9671/9671535-abc-alt.avif",
            "/data/attachments/9671/9671535-abc.exe",
            "the /data/ folder",
        ] {
            assert_eq!(expand_attachment_paths(left_alone, DEFAULT_ONION), left_alone, "{left_alone}");
        }
    }

    #[test]
    fn what_comes_out_is_something_the_resolver_fetches_through_the_account() {
        let text = expand_attachment_paths(&format!("[img]https://uploads.kiwifarms.st{UPLOAD}[/img]"), DEFAULT_ONION).into_owned();
        let r = find_resolvable(&text, DEFAULT_ONION).expect("fetchable");
        assert_eq!(r.id, "9671535");
        assert_eq!(r.fetch_url, format!("https://{DEFAULT_ONION}{UPLOAD}"));
        // And both kinds of link in one message are each written for the account.
        let both = expand_attachment_paths("/attachments/seal-png.9609686/ and https://uploads.kiwifarms.st/data/video/9667/9667943-abc.mp4", DEFAULT_ONION);
        assert!(both.contains(&format!("https://{DEFAULT_ONION}/attachments/seal-png.9609686/")));
        assert!(both.contains(&format!("https://{DEFAULT_ONION}/data/video/9667/9667943-abc.mp4")));
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nobilis-sneed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A file of `size` bytes whose last write was `age` seconds ago.
    fn aged(dir: &std::path::Path, name: &str, size: usize, age: u64) {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; size]).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(when).unwrap();
    }

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut found: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        found.sort();
        found
    }

    #[tokio::test]
    async fn a_cache_over_its_cap_loses_its_oldest_files_first_and_no_more_than_it_must() {
        let dir = scratch("sweep");
        // Fifty bytes in five files, the numbers saying how old they are.
        for (name, age) in [("e", 50), ("d", 40), ("c", 30), ("b", 20), ("a", 10)] {
            aged(&dir, name, 10, age);
        }
        std::fs::create_dir(dir.join("subdirectory")).unwrap();
        // Twenty-five over: the three oldest go (thirty bytes), because two
        // (twenty) would still leave it over.
        sweep_cache_dir(&dir, 25, "test").await;
        assert_eq!(names(&dir), vec!["a", "b", "subdirectory"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_cache_at_its_cap_is_left_alone() {
        let dir = scratch("sweep-exact");
        aged(&dir, "old", 10, 100);
        aged(&dir, "new", 10, 1);
        sweep_cache_dir(&dir, 20, "test").await;
        assert_eq!(names(&dir), vec!["new", "old"], "exactly at the cap is not over it");
        sweep_cache_dir(&dir, 19, "test").await;
        assert_eq!(names(&dir), vec!["new"], "one byte over costs the oldest");
        // A directory that is not there is not an error.
        sweep_cache_dir(&dir.join("missing"), 1, "test").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_container_brands_are_told_apart() {
        let boxed = |brand: &[u8; 4]| {
            let mut bytes = vec![0, 0, 0, 24, b'f', b't', b'y', b'p'];
            bytes.extend_from_slice(brand);
            bytes.extend_from_slice(&[0; 4]);
            bytes
        };
        assert_eq!(sniff_image_ext(&boxed(b"avif")), Some("avif"));
        assert_eq!(sniff_image_ext(&boxed(b"avis")), Some("avif"));
        assert_eq!(sniff_image_ext(&boxed(b"heic")), Some("heic"));
        assert_eq!(sniff_image_ext(&boxed(b"heix")), Some("heic"));
        assert_eq!(sniff_image_ext(&boxed(b"isom")), Some("mp4"));
        assert_eq!(sniff_image_ext(b"not an image at all"), None);
    }

    #[tokio::test]
    async fn a_cached_avatar_is_what_its_name_says_it_is_or_it_is_gone() {
        let dir = scratch("avatars");
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0];
        // Right: a PNG called png; a JPEG called either of its names.
        std::fs::write(dir.join("1.png"), png).unwrap();
        assert_eq!(cached_avatar_file(&dir, "1").await, Some(dir.join("1.png")));
        std::fs::write(dir.join("2.jpeg"), jpg).unwrap();
        assert_eq!(cached_avatar_file(&dir, "2").await, Some(dir.join("2.jpeg")));
        // Wrong: a PNG called jpg is from before sniffing, and is removed so it is fetched again.
        std::fs::write(dir.join("3.jpg"), png).unwrap();
        assert_eq!(cached_avatar_file(&dir, "3").await, None);
        assert!(!dir.join("3.jpg").exists(), "the mislabelled file is gone");
        // Not a picture - the site's gate page, cached by a client that took
        // HTTP 203 for the avatar - is removed too, or it would stand in for
        // the avatar for good: the window refuses it, and its URL matches.
        std::fs::write(dir.join("4.jpg"), b"<!DOCTYPE html><html><head><title>Checking</title>").unwrap();
        assert_eq!(cached_avatar_file(&dir, "4").await, None);
        assert!(!dir.join("4.jpg").exists(), "the page is gone");
        // Somebody never cached, and somebody whose id only starts the same.
        assert_eq!(cached_avatar_file(&dir, "5").await, None);
        assert_eq!(cached_avatar_file(&dir, "").await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_picture_changing_changes_the_address_it_is_known_by() {
        let dir = scratch("versioned");
        let path = dir.join("1.png");
        std::fs::write(&path, b"x").unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(at).unwrap();
        assert_eq!(versioned(&path).await, format!("file://{}#1700000000", path.display()));
        // One that is not there still has an address, and a stamp of nothing.
        let gone = dir.join("2.png");
        assert_eq!(versioned(&gone).await, format!("file://{}#0", gone.display()));
        assert_eq!(avatar_key(&dir, "7"), dir.join("7"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const TILE_ROW: &str = r#"<div class="chat-body"><a class="bbcode-file" title="slobbermutt doggo.png" data-attachment-uuid="01a1f9da-f862-76ba-96aa-cd33035ff4b0" data-file-kind="image" href="/chat/files/01a1f9da-f862-76ba-96aa-cd33035ff4b0.TkL7jNdGgTyvIDRNkh5Zjw/view"><img src="/chat/files/x/thumb"></a> <a class="bbcode-file" title="clip.mp4" data-attachment-uuid="01A1F9C7-4210-73C2-8FAF-3C03D900F209" data-file-kind="video" href="/chat/files/01a1f9c7-4210-73c2-8faf-3c03d900f209.sig/video"><img src="/chat/files/y/poster"></a></div>"#;

    #[test]
    fn a_rendered_row_lists_its_hosted_files() {
        let tiles = file_tiles(TILE_ROW);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].uuid, "01a1f9da-f862-76ba-96aa-cd33035ff4b0");
        assert_eq!(tiles[0].label, "slobbermutt doggo.png");
        assert_eq!(tiles[0].kind, "image");
        assert_eq!(tiles[0].href, "/chat/files/01a1f9da-f862-76ba-96aa-cd33035ff4b0.TkL7jNdGgTyvIDRNkh5Zjw/view");
        assert_eq!(tiles[1].kind, "video");
        assert_eq!(tiles[1].uuid, "01a1f9c7-4210-73c2-8faf-3c03d900f209");
        assert!(file_tiles("<div>nothing</div>").is_empty());
    }

    #[test]
    fn a_finished_tile_is_read_whatever_else_its_classes_and_element_say() {
        let row = r#"<div class="chat-body"><div data-file-kind="video" class="bbcode-file bbcode-file-ready" data-attachment-uuid="01A286E3-525F-76C5-834B-C3E86CC41C9E" title="a &amp; b.mp4" href="/chat/files/01A286E3-525F-76C5-834B-C3E86CC41C9E.sig/video"><img width="560" height="315" src="/chat/files/x/poster"></div> <span class="bbcode-file-name">not a tile</span></div>"#;
        let tiles = file_tiles(row);
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].uuid, "01a286e3-525f-76c5-834b-c3e86cc41c9e");
        assert_eq!((tiles[0].kind.as_str(), tiles[0].label.as_str(), tiles[0].pending), ("video", "a & b.mp4", false));
        assert_eq!(tiles[0].href, "/chat/files/01A286E3-525F-76C5-834B-C3E86CC41C9E.sig/video");
        // The same tile with extra classes while it is still processing.
        let held = r#"<span class="bbcode-file bbcode-file-pending extra" data-attachment-uuid="01a286e3-525f-76c5-834b-c3e86cc41c9e" data-file-kind="video"><svg class="bbcode-file-box" width="560" height="315"></svg></span>"#;
        let tiles = file_tiles(held);
        assert_eq!(tiles.len(), 1);
        assert!(tiles[0].pending);
        assert_eq!(tiles[0].size, Some((560, 315)));
    }

    #[test]
    fn a_file_still_processing_is_a_tile_without_an_address() {
        let row = r#"<div class="chat-body"><span class="bbcode-file bbcode-file-pending" title="motihoppe.webm" data-attachment-uuid="01a1f9e0-9c3e-72c6-ac3c-ce844e50f937" data-file-kind="video"><svg class="bbcode-file-box" width="560" height="315" viewBox="0 0 560 315" aria-hidden="true"></svg><span class="bbcode-file-name">Processing: motihoppe.webm</span></span> <a class="bbcode-file" title="a.png" data-attachment-uuid="01a1f9da-f862-76ba-96aa-cd33035ff4b0" data-file-kind="image" href="/chat/files/01a1f9da-f862-76ba-96aa-cd33035ff4b0.sig/view"></a></div>"#;
        let tiles = file_tiles(row);
        assert_eq!(tiles.len(), 2);
        assert!(tiles[0].pending && tiles[0].href.is_empty());
        assert_eq!((tiles[0].kind.as_str(), tiles[0].label.as_str()), ("video", "motihoppe.webm"));
        assert!(!tiles[1].pending);
        let body = "[file=01a1f9e0-9c3e-72c6-ac3c-ce844e50f937]motihoppe.webm[/file] [file=01a1f9da-f862-76ba-96aa-cd33035ff4b0]a.png[/file]";
        assert_eq!(file_tags_with_progress(body, &tiles).trim(), "a.png");
        let held = processing_placeholder(&tiles[0]);
        assert!(held.processing);
        assert_eq!((held.kind.as_str(), held.width, held.height), ("video", Some(560), Some(315)));
    }

    #[test]
    fn a_processing_picture_holds_the_size_the_site_reserves_for_it() {
        let row = r#"<div class="chat-body"><span class="bbcode-file bbcode-file-pending" title="big.png" data-attachment-uuid="01a1f9e0-9c3e-72c6-ac3c-ce844e50f937" data-file-kind="image"><svg class="bbcode-file-box" width="1280" height="720" viewBox="0 0 1280 720" aria-hidden="true"></svg><span class="bbcode-file-name">Processing: big.png</span></span> <span class="bbcode-file bbcode-file-pending" title="plain.png" data-attachment-uuid="01a1f9e0-9c3e-72c6-ac3c-ce844e50f938" data-file-kind="image"><span class="bbcode-file-name">Processing: plain.png</span></span></div>"#;
        let tiles = file_tiles(row);
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].size, Some((1280, 720)));
        let held = processing_placeholder(&tiles[0]);
        assert_eq!((held.width, held.height), (Some(1280), Some(720)));
        // No box declared (or one belonging to the next tile): the usual size.
        assert_eq!(tiles[1].size, None);
        let held = processing_placeholder(&tiles[1]);
        assert_eq!((held.width, held.height), (Some(160), Some(160)));
    }

    #[test]
    fn file_tags_read_as_their_labels_until_fetched() {
        let body = "[file=01a1f9da-f862-76ba-96aa-cd33035ff4b0]doggo.png[/file] [color=#b5bd68]>mfw[/color]";
        assert_eq!(file_tags_as_labels(body), "doggo.png [color=#b5bd68]>mfw[/color]");
        assert_eq!(file_tags_as_labels("no tags [file=nope]x[/file] here"), "no tags [file=nope]x[/file] here");
        assert_eq!(file_tags_as_labels("[file=01a1f9da-f862-76ba-96aa-cd33035ff4b0]unclosed"), "[file=01a1f9da-f862-76ba-96aa-cd33035ff4b0]unclosed");
        let two = "[file=01a1f9da-f862-76ba-96aa-cd33035ff4b0]a.png[/file] [file=01a1f9c7-4210-73c2-8faf-3c03d900f209]b.mp4[/file]";
        assert_eq!(file_tags_as_labels(two), "a.png b.mp4");
    }

    #[test]
    fn a_label_says_its_extension() {
        assert_eq!(label_extension("Report.PDF").as_deref(), Some("pdf"));
        assert_eq!(label_extension("noextension"), None);
        assert_eq!(label_extension("weird.ext with space"), None);
    }
}
