//! A conversation written to disk as the folder of HTML it looks like here.
//!
//! ## Who does what
//!
//! The window renders and this writes. That split is not arbitrary: the HTML a
//! message becomes is produced by `src/renderer/src/lib/format.ts`, seven
//! hundred-odd lines covering markdown, BBCode, spoilers, code blocks, custom
//! emoji, nick colours and IRC control codes, and an export is supposed to be
//! what was on screen rather than a second opinion about it. Rewriting that
//! here would be two formatters that agree until they do not, and the one that
//! is wrong would be the one nobody looks at until months later.
//!
//! So the window drives the loop - it asks for messages, renders them, and
//! hands the HTML over a page at a time - and everything that is not
//! formatting lives here: the folder, the media, the pacing, the progress and
//! the ways to stop.
//!
//! ## Why it is a transfer
//!
//! An export appears in the downloads panel beside DCC files, because it is
//! the same kind of thing to the person waiting for it: a long job with a
//! size, a rate, and a way to call it off. Reusing the transfer row means the
//! panel, the progress, the rate, the persistence across a restart and the
//! cancel path all already exist and already agree with each other. The `kind`
//! on the row is what lets the panel say "export" where it would otherwise say
//! a filename.
//!
//! ## What lands on disk
//!
//! A folder, not a file, because the media comes too. `index.html` is written
//! last, wrapping the body that has been accumulating beside it - so a folder
//! with no `index.html` in it is an export that did not finish, which is a
//! more useful thing to find than a truncated page that looks complete.

use crate::net::body::Bounded as _;
use crate::state::AppState;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// How long to wait between fetching one piece of media and the next.
///
/// A conversation's worth of pictures is a burst of requests at one host, and
/// a host that decides moho is a scraper is a host that stops answering for
/// everybody - including the running client, since this shares its address.
/// Slower than it could be, on purpose: an export is something somebody
/// started and is content to wait for.
const MEDIA_PACE: std::time::Duration = std::time::Duration::from_millis(250);

/// Turns anything into something safe to be a directory or file name.
///
/// A conversation is named by the network, and `#channel`, a Matrix room with
/// a slash in it and a Windows reserved name are all things somebody can be
/// sitting in. Nothing off the network decides where a file lands.
pub fn safe_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches(['-', '.']).to_string();
    let trimmed = if trimmed.is_empty() { "conversation".to_string() } else { trimmed };
    // Windows will not have these whatever the extension, and an export folder
    // is meant to survive being copied onto a memory stick.
    const RESERVED: [&str; 9] = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "LPT1", "LPT2", "LPT3"];
    let upper = trimmed.to_ascii_uppercase();
    let safe = if RESERVED.contains(&upper.as_str()) { format!("{trimmed}-") } else { trimmed };
    safe.chars().take(80).collect()
}

/// Where an export's pieces live while it is being written.
pub struct Paths {
    pub media: PathBuf,
    pub body: PathBuf,
    pub index: PathBuf,
}

pub fn paths(root: &Path) -> Paths {
    Paths {
        media: root.join("media"),
        // Accumulated separately from index.html so that an unfinished export
        // has no index.html at all, rather than half a page that looks whole.
        body: root.join(".body.html.part"),
        index: root.join("index.html"),
    }
}

/// Picks a folder inside `parent` that is not already taken.
///
/// A second export of the same conversation on the same day is an ordinary
/// thing to do, and silently writing into the first one would destroy it.
fn free_folder(parent: &Path, base: &str) -> PathBuf {
    let first = parent.join(base);
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let candidate = parent.join(format!("{base}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{base}-{}", crate::model::next_message_id()))
}

/// Starts one, and puts it in the downloads panel.
///
/// `parent` is where the window says downloads go - resolved there because
/// that is where the platform's own answer lives, and where somebody may have
/// chosen differently.
pub fn begin(
    state: &AppState,
    account_id: &str,
    buffer_id: &str,
    title: &str,
    parent: &str,
) -> Result<serde_json::Value> {
    let parent = PathBuf::from(parent);
    if !parent.is_dir() {
        bail!("{} is not a folder", parent.display());
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d").to_string();
    let root = free_folder(&parent, &format!("{}-{stamp}", safe_name(title)));
    let p = paths(&root);
    std::fs::create_dir_all(&p.media).with_context(|| format!("making {}", p.media.display()))?;
    std::fs::write(&p.body, "").with_context(|| format!("making {}", p.body.display()))?;

    let id = format!("export-{}", crate::model::next_message_id());
    state.runtime.push_dcc_transfer(crate::runtime::DccTransfer {
        id: id.clone(),
        account_id: account_id.to_string(),
        outgoing: false,
        from: title.to_string(),
        file_name: root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        raw_name: buffer_id.to_string(),
        // Unknown until the range has been walked. The panel reads a zero size
        // as "no total yet" and shows what has been done instead of a
        // percentage of nothing.
        size: 0,
        received: 0,
        rate: 0,
        state: crate::runtime::DccState::Receiving,
        path: Some(root.to_string_lossy().into_owned()),
        error: None,
        kind: crate::runtime::TransferKind::Export,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        offer: None,
        started_at: crate::backend::irc::dcc::now_seconds(),
    });
    if let Some(t) = state.runtime.dcc_transfer(&id) {
        crate::backend::irc::dcc::announce(state, &t);
    }
    Ok(serde_json::json!({ "id": id, "path": root.to_string_lossy() }))
}

/// Whether the window should keep going, and why not if it should stop.
///
/// Read rather than enforced: the loop lives in the window, so this is how it
/// is told. A cancelled export answers "stop" once and then has nothing more
/// to say - the folder is left where it is, since a half-finished export is
/// sometimes what somebody wanted when they pressed cancel.
pub fn status(state: &AppState, id: &str) -> Result<serde_json::Value> {
    let Some(t) = state.runtime.dcc_transfer(id) else { bail!("no such export") };
    Ok(serde_json::json!({
        "cancelled": t.cancel.load(Ordering::Relaxed),
        "paused": t.paused.load(Ordering::Relaxed),
        "done": matches!(t.state, crate::runtime::DccState::Done | crate::runtime::DccState::Failed),
    }))
}

/// Takes one page of rendered conversation.
///
/// `done` and `total` are what the window knows about its own progress - it is
/// the one walking the range, so it is the one that can say. Appending rather
/// than holding it all in memory because a year of a busy channel is not
/// something to keep twice.
pub fn append(state: &AppState, id: &str, html: &str, done: u64, total: u64) -> Result<()> {
    let Some(t) = state.runtime.dcc_transfer(id) else { bail!("no such export") };
    if t.cancel.load(Ordering::Relaxed) {
        bail!("export cancelled");
    }
    let p = paths(Path::new(t.path.as_deref().unwrap_or_default()));
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().append(true).open(&p.body).with_context(|| format!("writing {}", p.body.display()))?;
    f.write_all(without_local_paths(html).as_bytes()).context("writing a page of the export")?;

    if let Some(t) = state.runtime.update_dcc(id, |t| {
        t.received = done;
        t.size = total;
    }) {
        crate::backend::irc::dcc::announce(state, &t);
    }
    Ok(())
}

/// Documents kept under their own ending beside the pictures: ones that are read rather than run. Not a page or an SVG,
/// which opened from the folder could carry script and read the rest of it. Anything else is `.bin`, and the page says
/// what it was called.
const DOCUMENTS: &[&str] = &["pdf", "txt", "csv", "md", "log", "docx", "xlsx", "pptx", "odt", "ods", "odp", "rtf", "epub", "zip", "7z", "rar", "tar", "gz"];

/// What a file in an export ends in, from what it was called and what it was said to be.
fn ending(name: &str, content_type: Option<&str>) -> &'static str {
    let kept = crate::files::cache_extension(Some(name), content_type, crate::files::OTHER);
    if kept != crate::files::OTHER {
        return kept;
    }
    let end = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    DOCUMENTS.iter().copied().find(|d| d.eq_ignore_ascii_case(end)).unwrap_or(crate::files::OTHER)
}

/// What an address names: the last part of it.
fn tail(address: &str) -> &str {
    let web = address.starts_with("http");
    let whole = if web { address.split(['?', '#']).next().unwrap_or("") } else { address };
    whole.rsplit(['/', '\\']).next().unwrap_or("")
}

/// Whether an address is a file here rather than on the web.
fn is_local(address: &str) -> bool {
    !(address.starts_with("https://") || address.starts_with("http://"))
}

/// The file here that may be copied into an export for `address`, or nothing.
///
/// The window says which file, so it is not taken at its word: a file is copied only when it is directly in one of the
/// daemon's own caches (fetched again if it has gone from there), or when it is one this account sent, as the message
/// itself was stored saying. Anything else on this computer is no part of a conversation.
async fn file_here(state: &AppState, buffer_id: &str, address: &str, message: Option<&crate::model::Message>) -> Option<PathBuf> {
    if let Some(kept) = crate::media_cache::own_file(address) {
        if is_plain_file(&kept) {
            return Some(kept);
        }
        let restored = crate::media_cache::restore(state, address, Some(buffer_id), message.map(|m| m.id.as_str())).await;
        let again = crate::media_cache::own_file(&restored.ok()?)?;
        return is_plain_file(&again).then_some(again);
    }
    let sent = message.is_some_and(|m| m.is_own && m.attachments.iter().any(|a| a.path.as_deref() == Some(address)));
    let path = Path::new(address.strip_prefix("file://").unwrap_or(address));
    // Two separators first is another computer's file, which Windows would sign in there to look at.
    let elsewhere = path.to_string_lossy().replace('\\', "/").starts_with("//");
    (sent && !elsewhere && path.is_absolute() && is_plain_file(path)).then(|| path.to_path_buf())
}

/// A file, and not a link to one.
fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Does the work unless the export is called off first. With no cap on one file but the disk's, one can be the whole of a
/// long download, and a cancel that only took effect at the end of it would not feel like one. What was half written goes
/// with the work.
async fn unless_cancelled<T>(cancel: &std::sync::atomic::AtomicBool, work: impl std::future::Future<Output = T>) -> Result<T> {
    let called_off = async {
        while !cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    };
    tokio::select! {
        done = work => Ok(done),
        () = called_off => bail!("export cancelled"),
    }
}

/// Brings one piece of media into the export's folder: from the web, or from the daemon's own caches.
///
/// Answers with the `path` to write into the page. That is the copy in the folder where there is one; the address itself
/// for something on the web that could not be had, since a picture that cannot be fetched should leave a page that still
/// reads; and nothing at all for a file on this computer that is not copied, since where things are on this computer is
/// not for whoever is handed the page.
///
/// `message_id` is the message it is in, which says what the file was called and whether this account sent it.
pub async fn fetch_media(state: &AppState, id: &str, url: &str, message_id: Option<&str>) -> Result<serde_json::Value> {
    let Some(t) = state.runtime.dcc_transfer(id) else { bail!("no such export") };
    if t.cancel.load(Ordering::Relaxed) {
        bail!("export cancelled");
    }
    let p = paths(Path::new(t.path.as_deref().unwrap_or_default()));
    let message = message_id.and_then(|m| state.store.get_message(&t.raw_name, m).ok().flatten());
    let attached = message.as_ref().and_then(|m| m.attachments.iter().find(|a| a.path.as_deref() == Some(url) || a.url.as_deref() == Some(url)));

    // Named by what it is rather than by what it was called, so two files
    // called image.png from two hosts do not become one. The export is part
    // of the name so that it says nothing of the address by itself.
    let digest = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (id, url).hash(&mut h);
        h.finish()
    };
    let called = attached.and_then(|a| a.filename.as_deref()).unwrap_or_else(|| tail(url));
    let name = format!("{digest:016x}.{}", ending(called, attached.and_then(|a| a.mimetype.as_deref())));
    let dest = p.media.join(&name);
    let relative = format!("media/{name}");

    // Already fetched, because the same picture posted twice is one file.
    if dest.exists() {
        return Ok(serde_json::json!({ "path": relative, "cached": true }));
    }

    if is_local(url) {
        let found = unless_cancelled(&t.cancel, file_here(state, &t.raw_name, url, message.as_ref())).await?;
        let Some(from) = found else {
            tracing::debug!("export: a file on this computer was left out: not one of the caches', nor one sent here");
            return Ok(serde_json::json!({ "skipped": "that file is not here any more" }));
        };
        return match unless_cancelled(&t.cancel, crate::files::copy(&from, &dest)).await? {
            Ok(written) => Ok(serde_json::json!({ "path": relative, "bytes": written })),
            Err(e) => {
                tracing::debug!("export: copying {}: {e}", from.display());
                Ok(serde_json::json!({ "skipped": "that file could not be copied" }))
            }
        };
    }

    unless_cancelled(&t.cancel, tokio::time::sleep(MEDIA_PACE)).await?;
    let router = crate::net::route::router();
    if router.ready_for_general().await.is_err() {
        return Ok(serde_json::json!({ "path": url, "skipped": "Tor or the proxy was not reachable" }));
    }
    // A link in a message is a stranger's: it is fetched only from the open internet, or from a server this person has an
    // account on. Written to disk as it arrives and given its name once it is all there, so a big one is not held in
    // memory and half of one is never taken for the whole.
    let own = crate::net::address::OwnServers::of(state);
    let fetched = unless_cancelled(&t.cancel, async {
        let response = crate::net::address::get_for(["export", "export-own"], router.general_routed(), url, &own, false).await?;
        if !response.status().is_success() {
            bail!("answered {}", response.status());
        }
        Ok::<u64, anyhow::Error>(response.read_to_file(&dest, crate::net::body::FILE).await?)
    })
    .await?;
    match fetched {
        Ok(written) => Ok(serde_json::json!({ "path": relative, "bytes": written })),
        Err(e) => {
            tracing::debug!("export: fetching {url}: {e:#}");
            Ok(serde_json::json!({ "path": url, "skipped": "could not be fetched" }))
        }
    }
}

/// The page without where anything is on this computer.
///
/// The window leaves such addresses out itself; this is the same rule kept where the file is written, so that a kind of
/// picture it does not know of yet draws as nothing rather than saying whose computer this was. Text in a message is
/// escaped by now, so an address somebody typed is not taken for one of these.
fn without_local_paths(html: &str) -> String {
    static LINKS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"(?i)(\s(?:src|href|poster|srcset)\s*=\s*)("[^"]*"|'[^']*')"#).unwrap());
    let kept = LINKS.replace_all(html, |found: &regex::Captures| {
        let address = found[2][1..found[2].len() - 1].trim().to_ascii_lowercase();
        if address.starts_with("file:") || address.starts_with("moho-media:") {
            format!("{}\"\"", &found[1])
        } else {
            found[0].to_string()
        }
    });
    // A cached file named in text: a custom emoji written in a way the formatter did not know.
    let root = crate::media_cache::root().to_string_lossy().into_owned();
    kept.replace(&root, "")
}

/// Seals it: wraps the accumulated body in a page and writes `index.html`.
pub fn finish(state: &AppState, id: &str, title: &str, subtitle: &str) -> Result<serde_json::Value> {
    let Some(t) = state.runtime.dcc_transfer(id) else { bail!("no such export") };
    if t.cancel.load(Ordering::Relaxed) {
        bail!("export cancelled");
    }
    let p = paths(Path::new(t.path.as_deref().unwrap_or_default()));
    let body = std::fs::read_to_string(&p.body).with_context(|| format!("reading {}", p.body.display()))?;
    let page = page(title, subtitle, &body);
    std::fs::write(&p.index, page).with_context(|| format!("writing {}", p.index.display()))?;
    let _ = std::fs::remove_file(&p.body);

    if let Some(t) = state.runtime.update_dcc(id, |t| {
        t.state = crate::runtime::DccState::Done;
        t.path = Some(p.index.to_string_lossy().into_owned());
    }) {
        crate::backend::irc::dcc::announce(state, &t);
    }
    Ok(serde_json::json!({ "path": p.index.to_string_lossy() }))
}

/// Takes away the page that was being put together. It is a hidden file with part of a conversation in it, which nobody
/// would know to look for: the pictures already fetched are left, since they can be seen to be there.
fn drop_body(t: &crate::runtime::DccTransfer) {
    let Some(root) = t.path.as_deref().filter(|p| !p.is_empty()) else { return };
    if let Err(e) = std::fs::remove_file(paths(Path::new(root)).body) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!("export: taking away the unfinished page: {e}");
        }
    }
}

/// Called off by the person. The window's loop finds out when it next asks, and may never ask again if it was closed, so
/// what has to go goes here.
pub fn cancelled(state: &AppState, id: &str) {
    let Some(t) = state.runtime.dcc_transfer(id) else { return };
    if matches!(t.state, crate::runtime::DccState::Done | crate::runtime::DccState::Failed) {
        return;
    }
    drop_body(&t);
    if let Some(t) = state.runtime.update_dcc(id, |t| {
        t.state = crate::runtime::DccState::Failed;
        t.error = Some("cancelled".to_string());
        t.rate = 0;
    }) {
        crate::backend::irc::dcc::announce(state, &t);
    }
}

/// Gives up on one, with a reason somebody can act on.
pub fn fail(state: &AppState, id: &str, why: &str) {
    let Some(t) = state.runtime.dcc_transfer(id) else { return };
    // Called off is called off: the window's loop failing because of it is not another reason.
    if t.cancel.load(Ordering::Relaxed) {
        return cancelled(state, id);
    }
    drop_body(&t);
    if let Some(t) = state.runtime.update_dcc(id, |t| {
        t.state = crate::runtime::DccState::Failed;
        t.error = Some(why.to_string());
    }) {
        crate::backend::irc::dcc::announce(state, &t);
    }
}

/// Puts one down or picks it back up.
pub fn set_paused(state: &AppState, id: &str, paused: bool) -> Result<()> {
    let Some(t) = state.runtime.dcc_transfer(id) else { bail!("no such export") };
    t.paused.store(paused, Ordering::Relaxed);
    if let Some(t) = state.runtime.update_dcc(id, |t| {
        t.state = if paused { crate::runtime::DccState::Paused } else { crate::runtime::DccState::Receiving };
    }) {
        crate::backend::irc::dcc::announce(state, &t);
    }
    Ok(())
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// The document the pages are poured into.
///
/// Deliberately one file with the styling inside it. An export is something
/// somebody keeps, mails to a lawyer, or opens in five years - a folder whose
/// page depends on a stylesheet that has to be found beside it is a folder one
/// careless copy away from being unreadable. The media is separate because it
/// has to be; nothing else is.
///
/// The title is what the network calls the conversation, so it is text here and nothing more.
fn page(title: &str, subtitle: &str, body: &str) -> String {
    let (title, subtitle) = (escaped(title), escaped(subtitle));
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="script-src 'none'; object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none'">
<title>{title}</title>
<style>
  :root {{
    color-scheme: light dark;
    --bg: #ffffff; --fg: #1a1a1a; --dim: #6a6a6a; --line: #e3e3e3;
    --quote: #f4f4f5; --code: #f0f0f1;
  }}
  @media (prefers-color-scheme: dark) {{
    :root {{ --bg: #16171a; --fg: #e6e6e6; --dim: #9a9a9a; --line: #2c2e33;
             --quote: #1e2024; --code: #1e2024; }}
  }}
  body {{ margin: 0; background: var(--bg); color: var(--fg);
          font: 14px/1.5 system-ui, -apple-system, Segoe UI, sans-serif; }}
  header {{ padding: 20px 24px; border-bottom: 1px solid var(--line); }}
  h1 {{ margin: 0 0 4px; font-size: 18px; }}
  .sub {{ color: var(--dim); font-size: 13px; }}
  main {{ padding: 16px 24px 48px; }}
  .msg {{ display: flex; gap: 10px; padding: 3px 0; }}
  .msg time {{ color: var(--dim); font-variant-numeric: tabular-nums;
               flex: none; font-size: 12px; padding-top: 2px; }}
  .msg .who {{ font-weight: 600; flex: none; }}
  .msg .what {{ min-width: 0; overflow-wrap: anywhere; }}
  .msg.system {{ color: var(--dim); font-style: italic; }}
  blockquote {{ margin: 4px 0; padding: 4px 10px; background: var(--quote);
                border-left: 3px solid var(--line); }}
  pre, code {{ background: var(--code); border-radius: 4px; }}
  pre {{ padding: 8px 10px; overflow-x: auto; }}
  code {{ padding: 1px 4px; }}
  img, video {{ max-width: min(100%, 480px); height: auto; border-radius: 6px; }}
  a {{ color: inherit; }}
</style>
</head>
<body>
<header><h1>{title}</h1><div class="sub">{subtitle}</div></header>
<main>
{body}
</main>
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing off the network decides where a file lands.
    #[test]
    fn a_conversations_name_is_made_safe_to_be_a_folder() {
        assert_eq!(safe_name("#general"), "general");
        assert_eq!(safe_name("!abc:matrix.org"), "abc-matrix.org");
        assert_eq!(safe_name("../../etc/passwd"), "etc-passwd");
        assert_eq!(safe_name("a/b\\c"), "a-b-c");
    }

    /// A name that is nothing but punctuation still has to be something.
    #[test]
    fn a_name_that_survives_as_nothing_gets_a_name() {
        assert_eq!(safe_name("###"), "conversation");
        assert_eq!(safe_name(""), "conversation");
        assert_eq!(safe_name("..."), "conversation");
    }

    /// Windows will not have these, and an export is meant to survive being
    /// copied onto a memory stick.
    #[test]
    fn a_reserved_windows_name_is_not_used_bare() {
        assert_eq!(safe_name("CON"), "CON-");
        assert_eq!(safe_name("nul"), "nul-");
        assert_eq!(safe_name("console"), "console");
    }

    #[test]
    fn a_very_long_name_is_cut_to_something_a_filesystem_will_take() {
        assert_eq!(safe_name(&"a".repeat(300)).len(), 80);
    }

    /// An unfinished export has no index.html, so what is found on disk says
    /// whether it finished.
    #[test]
    fn the_page_is_written_somewhere_the_body_is_not() {
        let p = paths(Path::new("/tmp/x"));
        assert_ne!(p.body, p.index);
        assert!(p.index.ends_with("index.html"));
        assert!(p.media.ends_with("media"));
    }

    #[test]
    fn the_page_carries_its_own_styling() {
        let html = page("#general", "1 March - 2 April", "<div class=\"msg\"></div>");
        assert!(html.contains("<style>"));
        assert!(html.contains("#general"));
        assert!(html.contains("1 March - 2 April"));
        assert!(html.contains("class=\"msg\""));
        // Nothing to fetch for the page itself to render.
        assert!(!html.contains("<link"));
    }

    /// A daemon with an export begun in a folder of its own, and the folder.
    fn begun(name: &str) -> (AppState, String, PathBuf, PathBuf) {
        let state = crate::backend::kick::testkit::simulated_daemon(&format!("export-{name}"));
        let parent = std::env::temp_dir().join(format!("nobilis-export-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        let begun = begin(&state, "xmpp:me", "buffer", "Alice & <b>Bob</b>", parent.to_str().unwrap()).unwrap();
        (state, begun["id"].as_str().unwrap().to_string(), PathBuf::from(begun["path"].as_str().unwrap()), parent)
    }

    fn with_attachment(state: &AppState, msg_id: &str, own: bool, path: &Path) -> String {
        let address = format!("file://{}", path.display());
        let attached = crate::model::Attachment { kind: "file".into(), filename: Some("Plans.pdf".into()), path: Some(address.clone()), ..Default::default() };
        state.store.append_message("buffer", msg_id, "someone", "", 1, false, false, "chat", None, &[], own, None, &[], &[attached], None, None, "dm", None, &[]).unwrap();
        address
    }

    /// Finding D21: the window says which file, and gets only what belongs to the conversation.
    #[tokio::test]
    async fn only_a_file_this_account_sent_or_a_cached_one_is_copied() {
        let (state, id, root, parent) = begun("local");
        let private = parent.join("notes.pdf");
        std::fs::write(&private, b"%PDF- private").unwrap();
        let sent = with_attachment(&state, "sent", true, &private);
        let other = parent.join("other.pdf");
        std::fs::write(&other, b"other").unwrap();
        let theirs = with_attachment(&state, "theirs", false, &other);
        let unsent = format!("file://{}", parent.join("unsent.pdf").display());
        std::fs::write(parent.join("unsent.pdf"), b"unsent").unwrap();

        for (address, message) in [
            (sent.as_str(), None),
            (sent.as_str(), Some("theirs")),
            (theirs.as_str(), Some("theirs")),
            (unsent.as_str(), Some("sent")),
            ("file:///etc/passwd", Some("sent")),
            ("/etc/passwd", None),
            ("file://elsewhere/share/a.png", Some("sent")),
            ("\\\\elsewhere\\share\\a.png", None),
            ("moho-media://file/?p=%2Fetc%2Fpasswd", None),
            ("data:text/html,x", None),
            ("", None),
        ] {
            let answer = fetch_media(&state, &id, address, message).await.unwrap();
            assert!(answer.get("path").is_none() && answer.get("skipped").is_some(), "{address} from {message:?}: {answer}");
        }
        assert_eq!(std::fs::read_dir(root.join("media")).unwrap().count(), 0);

        let answer = fetch_media(&state, &id, &sent, Some("sent")).await.unwrap();
        let kept = answer["path"].as_str().unwrap();
        assert!(kept.starts_with("media/") && kept.ends_with(".pdf") && !kept.contains("notes"), "{kept}");
        assert_eq!(std::fs::read(root.join(kept)).unwrap(), b"%PDF- private");
        assert_eq!(fetch_media(&state, &id, &sent, Some("sent")).await.unwrap()["cached"], true);
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_a_file_is_not_a_file_that_was_sent() {
        let (state, id, root, parent) = begun("link");
        std::fs::write(parent.join("real"), b"x").unwrap();
        std::os::unix::fs::symlink(parent.join("real"), parent.join("link.png")).unwrap();
        let address = with_attachment(&state, "sent", true, &parent.join("link.png"));
        assert!(fetch_media(&state, &id, &address, Some("sent")).await.unwrap().get("path").is_none());
        assert_eq!(std::fs::read_dir(root.join("media")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// Finding D12: a link in a message is not a way to ask something of the network this computer is in.
    #[tokio::test]
    async fn an_address_on_this_network_is_left_as_the_link_it_is() {
        let (state, id, root, parent) = begun("remote");
        let at = crate::net::body::serving("HTTP/1.1 200 OK", b"router settings".to_vec(), Some(1)).await;
        for address in [format!("http://{at}/a.png"), format!("http://localhost:{}/a.png", at.port()), format!("http://[::ffff:127.0.0.1]:{}/a.png", at.port())] {
            let answer = fetch_media(&state, &id, &address, None).await.unwrap();
            assert_eq!(answer["path"], address.as_str());
            assert!(answer.get("skipped").is_some());
        }
        assert_eq!(std::fs::read_dir(root.join("media")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// Finding D21: what was called off leaves no hidden page behind, and is not finished after all.
    #[tokio::test]
    async fn a_cancelled_export_leaves_no_unfinished_page() {
        let (state, id, root, parent) = begun("cancel");
        append(&state, &id, "<div>private</div>", 1, 2).unwrap();
        assert!(root.join(".body.html.part").exists());
        crate::backend::irc::dcc::cancel(&state, &id, "declined");
        assert!(!root.join(".body.html.part").exists());
        assert_eq!(status(&state, &id).unwrap()["cancelled"], true);
        assert!(append(&state, &id, "more", 2, 2).is_err());
        assert!(fetch_media(&state, &id, "https://example.org/a.png", None).await.is_err());
        assert!(finish(&state, &id, "t", "s").is_err());
        fail(&state, &id, "because it was cancelled");
        assert_eq!(state.runtime.dcc_transfer(&id).unwrap().error.as_deref(), Some("cancelled"));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "only the media folder");
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn a_finished_export_can_not_be_called_off() {
        let (state, id, root, parent) = begun("finished");
        append(&state, &id, "<div>hello</div><img src=\"file:///home/alice/a.png\">", 1, 1).unwrap();
        finish(&state, &id, "Alice & <b>Bob</b>", "all of it").unwrap();
        crate::backend::irc::dcc::cancel(&state, &id, "declined");
        assert_eq!(state.runtime.dcc_transfer(&id).unwrap().state, crate::runtime::DccState::Done);
        let html = std::fs::read_to_string(root.join("index.html")).unwrap();
        assert!(html.contains("<div>hello</div>") && !html.contains("/home/alice"));
        assert!(html.contains("Alice &amp; &lt;b&gt;Bob&lt;/b&gt;") && !html.contains("<b>Bob"), "the title is text");
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn no_page_says_where_things_are_on_this_computer() {
        let root = crate::media_cache::root().display().to_string();
        for (html, wanted) in [
            (r#"<img src="file:///home/alice/a.png" alt=":x:">"#, r#"<img src="" alt=":x:">"#),
            (r#"<img alt="x" SRC='FILE:///c/a.png'>"#, r#"<img alt="x" SRC="">"#),
            (r#"<a href=" moho-media://file/?p=%2Fhome%2Falice">y</a>"#, r#"<a href="">y</a>"#),
            // Typed by somebody, so already text.
            ("see file:///etc/hosts and src=&quot;file:///x&quot;", "see file:///etc/hosts and src=&quot;file:///x&quot;"),
            (r#"<img src="media/0a.png"><a href="https://example.org/file:x">z</a>"#, r#"<img src="media/0a.png"><a href="https://example.org/file:x">z</a>"#),
        ] {
            assert_eq!(without_local_paths(html), wanted);
        }
        assert!(!without_local_paths(&format!("[slack:emoji:a b:file://{root}/slack-media/x.png]")).contains(&root));
    }

    #[test]
    fn a_file_in_an_export_is_one_that_is_read() {
        assert_eq!(ending("cat.JPG", None), "jpg");
        assert_eq!(ending("Plans.PDF", Some("application/pdf")), "pdf");
        for runs in ["a.exe", "a.html", "a.svg", "a.hta", "a.docm", "fullsize", "a.pdf.lnk"] {
            assert_eq!(ending(runs, None), "bin", "{runs}");
        }
    }
}
