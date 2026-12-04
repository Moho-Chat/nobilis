//! Pictures and files: named in the cache when a message or a list mentions them, and fetched when the window looks.
//!
//! Two kinds. People's pictures, the workspace's icon and its own emoji are on Slack's image hosts and public: they are
//! fetched from there over the account's route. A file somebody shared (`url_private`, its thumbnails) is the
//! workspace's and is served only with the session, so it is fetched through the account's client - and only from
//! Slack's own hosts, so a message cannot get the session sent anywhere else.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};

pub const MEDIA: &str = "slack-media";
pub const AVATARS: &str = "slack-avatars";

/// A stable short name for an address (FNV-1a), so the same file is the same cache entry on every run.
fn hash(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn extension_of(name: Option<&str>, content_type: Option<&str>) -> String {
    if let Some(ext) = name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()).filter(|e| !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric())) {
        return ext;
    }
    match content_type.unwrap_or("") {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/mp4" => "m4a",
        "application/pdf" => "pdf",
        _ => "bin",
    }
    .to_string()
}

/// A public picture on Slack's image hosts (a person's, the workspace's icon, an emoji), as the `file://` address the
/// window loads.
pub fn public(account_id: &str, dir: &str, url: &str) -> Option<String> {
    if !url.starts_with("https://") {
        return None;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    // An SVG can carry script, and the window will not draw one from a file: such a picture (Slack's own bots have
    // them) is left out, and the window draws its initials instead.
    if path.to_ascii_lowercase().ends_with(".svg") {
        return None;
    }
    let ext = extension_of(Some(path), Some("image/png"));
    let ext = if ext == "bin" { "png".to_string() } else { ext };
    let file = crate::media_cache::dir(dir).join(format!("{}.{ext}", hash(url)));
    crate::media_cache::record(&file, json!({ "url": url, "account": account_id }));
    Some(format!("file://{}", file.display()))
}

/// A file of the workspace's (`url_private`), fetched with the session when looked at.
pub fn private(account_id: &str, url: &str, name: Option<&str>, content_type: Option<&str>) -> Option<String> {
    if !super::api::is_slack_file_host(url) {
        return None;
    }
    let file = crate::media_cache::dir(MEDIA).join(format!("{}.{}", hash(&format!("{account_id}{url}")), extension_of(name, content_type)));
    crate::media_cache::record(&file, json!({ "private": url, "account": account_id }));
    Some(format!("file://{}", file.display()))
}

async fn write(file: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let part = file.with_extension("part");
    tokio::fs::write(&part, bytes).await?;
    tokio::fs::rename(&part, file).await.with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

/// Fetches a cached file again, from the address recorded for it.
pub async fn restore_cached(state: &crate::state::AppState, file: &Path) -> Result<PathBuf> {
    let source = crate::media_cache::source(file).ok_or_else(|| anyhow!("nothing says where this file came from"))?;
    let account = source["account"].as_str().unwrap_or("");
    if let Some(url) = source["private"].as_str() {
        let handle = state.runtime.slack_handle(account).ok_or_else(|| anyhow!("that Slack account is not connected"))?;
        let (bytes, _) = handle.api.bytes(url).await.map_err(|e| anyhow!("{e}"))?;
        write(file, &bytes).await?;
        return Ok(file.to_path_buf());
    }
    let url = source["url"].as_str().ok_or_else(|| anyhow!("no address was recorded for this file"))?;
    if !url.starts_with("https://") {
        bail!("not an address");
    }
    let router = crate::net::route::router();
    let client = router.client_if("slack", router.routed(account), |b| b.user_agent(concat!("moho/", env!("CARGO_PKG_VERSION"))).timeout(std::time::Duration::from_secs(60)));
    let response = client.get(url).send().await.context("fetching the picture")?;
    if !response.status().is_success() {
        bail!("the picture answered {}", response.status());
    }
    let bytes = response.bytes().await.context("reading the picture")?;
    write(file, &bytes).await?;
    Ok(file.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_file_is_named_per_account_and_only_on_slacks_hosts() {
        let a = private("slack:T1:U1", "https://files.slack.com/files-pri/T1-F1/cat.png", Some("cat.png"), Some("image/png")).unwrap();
        assert_eq!(a, private("slack:T1:U1", "https://files.slack.com/files-pri/T1-F1/cat.png", Some("cat.png"), None).unwrap());
        assert_ne!(a, private("slack:T2:U1", "https://files.slack.com/files-pri/T1-F1/cat.png", Some("cat.png"), None).unwrap());
        assert!(a.starts_with("file://") && a.ends_with(".png") && a.contains("/slack-media/"), "{a}");
        assert!(private("slack:T1:U1", "https://evil.example/x.png", None, None).is_none());
    }

    #[test]
    fn a_public_picture_is_only_an_https_address() {
        assert!(public("slack:T1:U1", AVATARS, "https://avatars.slack-edge.com/2020/a_72.jpg").is_some_and(|p| p.ends_with(".jpg")));
        assert!(public("slack:T1:U1", AVATARS, "javascript:alert(1)").is_none());
        assert!(public("slack:T1:U1", AVATARS, "https://a.slack-edge.com/80588/img/slackbot_72.svg").is_none());
    }
}
