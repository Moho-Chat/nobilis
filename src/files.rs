//! Files whose names, or whose bytes, somebody else chose.
//!
//! Every service names things - a picture's id, a file's title, an emote - and those names reach file paths here. One
//! set of rules for all of them, so that each backend is not left to think of it again:
//!
//! - `is_id`: whether an id is only what ids are made of.
//! - `in_folder`: a name joined to a folder, or nothing. What it answers is directly inside that folder on every system.
//! - `cache_extension`: the ending a cached file is given. Only kinds of picture, sound and video keep their own;
//!   anything else is `.bin`, since a cache is not somewhere a file should be runnable from. What the file is really
//!   called travels on the attachment, and is what it is saved as.
//! - `keep` and `keep_now`: written whole beside the place it goes, marked as coming from the network, and renamed there.
//! - `mark_from_network`: the mark itself, for a file written some other way.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Whether an id from the network is only letters, digits, `-` and `_`, and not absurdly long.
pub fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 255 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Names Windows keeps for devices, whatever extension follows them.
const DEVICES: [&str; 6] = ["con", "prn", "aux", "nul", "conin$", "conout$"];

/// Whether a file name is one of Windows' devices: `NUL`, `con.txt`, `COM1`, and the forms with a superscript digit.
pub fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_lowercase();
    if DEVICES.contains(&stem.as_str()) {
        return true;
    }
    let numbered = stem.strip_prefix("com").or_else(|| stem.strip_prefix("lpt"));
    numbered.is_some_and(|n| {
        let mut chars = n.chars();
        matches!((chars.next(), chars.next()), (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None))
    })
}

/// Whether a character reorders the text around it when drawn, which is how `exe` is made to look like the middle of a
/// name that ends in `jpg`.
pub fn reorders_text(c: char) -> bool {
    matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Whether a character draws as nothing, so that two names that read the same are not, or one hides a word. The zero
/// width joiners are not among them: emoji and several scripts are written with them.
pub fn draws_as_nothing(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}' | '\u{2028}' | '\u{2029}'
        | '\u{2060}'..='\u{2064}' | '\u{206a}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// Whether a name is one plain file name on every system: no separator, no drive or alternate stream, no `..`, no
/// device, nothing hidden, nothing Windows would trim, and nothing that means something in an address (`%`, `#`, `?`),
/// so that a name cannot turn into another one where it is read as a URL.
fn is_plain(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with(['.', ' '])
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| c.is_control() || reorders_text(c) || "<>:\"/\\|?*%#".contains(c))
        && !is_device(name)
}

/// `name` in `folder`, or nothing when the name is not one plain file name.
///
/// Decided from the name alone, before the disk is asked anything: on Windows merely asking whether `\\host\x` exists
/// connects to that host.
pub fn in_folder(folder: &Path, name: &str) -> Option<PathBuf> {
    if !is_plain(name) {
        return None;
    }
    let path = folder.join(name);
    (path.parent() == Some(folder)).then_some(path)
}

/// The kinds of picture, video and sound a cached file may say it is. No SVG: one can carry script, and nothing here
/// draws one from a file.
const MEDIA_EXTENSIONS: &[&str] = &[
    "png", "apng", "jpg", "jpeg", "jfif", "gif", "webp", "avif", "bmp", "heic", "heif", "jxl", "tif", "tiff", "ico", "tgs", //
    "mp4", "m4v", "webm", "mov", "mkv", "ogv", "avi", "3gp", "mpg", "mpeg", //
    "mp3", "ogg", "oga", "opus", "m4a", "aac", "wav", "flac", "weba", "amr",
];

/// What a cached file is called when it is none of those.
pub const OTHER: &str = "bin";

fn known(extension: &str) -> Option<&'static str> {
    MEDIA_EXTENSIONS.iter().copied().find(|known| known.eq_ignore_ascii_case(extension))
}

/// The ending of a name, where it has one that looks like one.
fn ending(name: &str) -> Option<&str> {
    let (_, end) = name.rsplit_once('.')?;
    (!end.is_empty() && end.len() <= 32 && end.chars().all(|c| c.is_ascii_alphanumeric())).then_some(end)
}

/// The ending for a media type, for the kinds a cache keeps.
fn of_type(content_type: &str) -> Option<&'static str> {
    Some(match content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/avif" => "avif",
        "image/bmp" => "bmp",
        "image/heic" => "heic",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-matroska" => "mkv",
        "video/ogg" => "ogv",
        "audio/mpeg" => "mp3",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/aac" => "aac",
        "audio/webm" => "webm",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/flac" => "flac",
        "application/x-tgsticker" => "tgs",
        _ => return None,
    })
}

/// What a cached file ends in, from its name or else its type. `otherwise` is for one that says nothing at all about
/// itself; one that says it is something a cache does not keep by name is `.bin`.
pub fn cache_extension(name: Option<&str>, content_type: Option<&str>, otherwise: &'static str) -> &'static str {
    let named = name.and_then(ending);
    if let Some(found) = named.and_then(known) {
        return found;
    }
    let content_type = content_type.map(str::trim).filter(|t| !t.is_empty());
    match content_type.and_then(of_type) {
        Some(found) => found,
        None if named.is_none() && content_type.is_none() => otherwise,
        None => OTHER,
    }
}

/// The ending for a picture known only by its address, whatever that address ends in (`image.php`).
pub fn picture_extension(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or("");
    ending(path).and_then(known).unwrap_or("png")
}

/// The name a cached file goes by now: itself, unless it was kept under an ending the caches no longer keep.
///
/// Scrollback names files as they were called when a message was stored. One still on disk under its old name is shown
/// from there; one that has gone is fetched again under this name.
pub fn current_name(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, end)) if !stem.is_empty() && known(end).is_none() && ending(name).is_some() => format!("{stem}.{OTHER}"),
        _ => name.to_string(),
    }
}

/// A name for a half-written file that no other writer of the same file is using.
fn part_of(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{name}.{}-{}.part", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// A file being written beside the place it is for. Dropped before `finish`, it leaves nothing behind.
pub struct Partial {
    part: PathBuf,
    target: PathBuf,
    file: Option<tokio::fs::File>,
}

impl Partial {
    /// Starts one, making the folder it goes in if need be.
    pub async fn create(target: &Path) -> io::Result<Self> {
        if let Some(folder) = target.parent() {
            tokio::fs::create_dir_all(folder).await?;
        }
        let part = part_of(target);
        let file = tokio::fs::File::create_new(&part).await?;
        Ok(Self { part, target: target.to_path_buf(), file: Some(file) })
    }

    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        use tokio::io::AsyncWriteExt;
        match &mut self.file {
            Some(file) => file.write_all(bytes).await,
            None => Err(io::Error::other("the file was already finished")),
        }
    }

    /// Marks it as coming from the network and puts it where it goes.
    pub async fn finish(mut self) -> io::Result<()> {
        use tokio::io::AsyncWriteExt;
        if let Some(mut file) = self.file.take() {
            file.flush().await?;
        }
        mark_from_network(&self.part);
        tokio::fs::rename(&self.part, &self.target).await?;
        self.part.clear();
        Ok(())
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        // Closed first: Windows removes no file that is open.
        self.file = None;
        if !self.part.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// Keeps bytes that came from the network at `path`: the name appearing is the whole file appearing.
pub async fn keep(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut partial = Partial::create(path).await?;
    partial.write(bytes).await?;
    partial.finish().await
}

/// A copy of a file here, written as `keep` writes. Answers how many bytes it was.
pub async fn copy(from: &Path, to: &Path) -> io::Result<u64> {
    use tokio::io::AsyncReadExt;
    let mut source = tokio::fs::File::open(from).await?;
    let mut partial = Partial::create(to).await?;
    let mut buffer = vec![0u8; 256 * 1024];
    let mut copied = 0;
    loop {
        let read = source.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        partial.write(&buffer[..read]).await?;
        copied += read as u64;
    }
    partial.finish().await?;
    Ok(copied)
}

/// `keep`, for a caller that is not async.
pub fn keep_now(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let part = part_of(path);
    let done = std::fs::write(&part, bytes).and_then(|()| {
        mark_from_network(&part);
        std::fs::rename(&part, path)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// What Windows reads as "this came from the internet" (the Mark of the Web), which is what makes SmartScreen and
/// Office's Protected View look at a file before it is opened. No address in it: where a file came from is nobody's
/// business who is later handed the file.
#[cfg(any(windows, test))]
const ZONE: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";

/// Where the mark for a file is kept: a second stream of the file itself, which a rename or a copy takes with it.
#[cfg(any(windows, test))]
fn zone_path(path: &Path) -> PathBuf {
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    PathBuf::from(stream)
}

/// Marks a file as coming from the network, on Windows; elsewhere there is no such mark and nothing is done.
///
/// A disk that keeps no such streams (FAT, some network drives) refuses it, and the file is kept all the same, as a
/// browser does.
pub fn mark_from_network(path: &Path) {
    #[cfg(windows)]
    if let Err(e) = std::fs::write(zone_path(path), ZONE) {
        tracing::debug!("marking {} as downloaded: {e}", path.display());
    }
    #[cfg(not(windows))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nobilis-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_id_is_letters_digits_dashes_and_underscores() {
        assert!(is_id("01a20121-8d6d-7206-8819-e1a2c93fa812"));
        assert!(is_id("a_1234"));
        for no in ["", ".", "..", "a/b", "a\\b", "a.b", "a:b", "a b", "%2e%2e", "é", "a\0"] {
            assert!(!is_id(no), "{no:?}");
        }
        assert!(!is_id(&"a".repeat(256)));
    }

    #[test]
    fn a_name_only_ever_lands_in_the_folder() {
        let folder = Path::new("/home/someone/.cache/nobilis/matrix-media");
        assert_eq!(in_folder(folder, "example.org_abc.png"), Some(folder.join("example.org_abc.png")));
        assert_eq!(in_folder(folder, "日本語.png"), Some(folder.join("日本語.png")));
        for refused in [
            "", ".", "..", "../x", "..\\x", "a/../../x", "a\\..\\..\\x", "/etc/passwd", "\\\\host\\share\\x", "//host/share/x", "C:\\x", "C:x", "c:/x", "x.png:evil", "x.png::$DATA",
            "%2e%2e%2fx", "..%5cx", "x%00", "x\0.png", "x\n.png", ".hidden", " x", "x ", "x.", "x...", "a#b", "a?b", "a*b", "a|b", "<x>", "\"x\"", //
            "con", "CON.png", "nul.tar.gz", "Com1", "lpt9.txt", "com\u{b9}", "AUX .png", "conin$", "photo\u{202e}gpj.cpl", "a\u{2066}b",
        ] {
            assert_eq!(in_folder(folder, refused), None, "{refused:?}");
        }
        assert_eq!(in_folder(folder, &"a".repeat(256)), None);
        // Only the devices themselves, not names that begin the same.
        for fine in ["console.png", "com10.png", "nullable", "lpt.png", "auxiliary"] {
            assert!(in_folder(folder, fine).is_some(), "{fine}");
        }
    }

    #[test]
    fn only_media_keeps_its_ending_in_a_cache() {
        assert_eq!(cache_extension(Some("cat.JPG"), None, "bin"), "jpg");
        assert_eq!(cache_extension(Some("song.mp3"), Some("application/octet-stream"), "bin"), "mp3");
        assert_eq!(cache_extension(None, Some("image/webp"), "png"), "webp");
        assert_eq!(cache_extension(None, Some("audio/ogg; codecs=opus"), "bin"), "ogg");
        assert_eq!(cache_extension(None, None, "png"), "png");
        assert_eq!(cache_extension(Some("no ending"), None, "png"), "png");
        for runs in ["invoice.hta", "x.exe", "x.bat", "x.lnk", "x.svg", "x.html", "x.library-ms", "x.cpl", "x.docm", "photo.jpg.scr", "a.appinstaller"] {
            let end = cache_extension(Some(runs), None, "png");
            assert!(MEDIA_EXTENSIONS.contains(&end) || end == OTHER, "{runs} was kept as .{end}");
            if !runs.contains("library-ms") {
                assert_eq!(end, OTHER, "{runs}");
            }
        }
        assert_eq!(cache_extension(Some("report.pdf"), Some("application/pdf"), "png"), OTHER);
        // Said to be a picture under a name that is not one: kept as the picture it is said to be.
        assert_eq!(cache_extension(Some("x.hta"), Some("image/png"), "bin"), "png");
        assert_eq!(picture_extension("https://site.example/a.JPG?x=1.exe"), "jpg");
        assert_eq!(picture_extension("https://site.example/image.php?id=4"), "png");
        assert_eq!(picture_extension("https://site.example/a.hta"), "png");
    }

    #[test]
    fn a_file_kept_under_an_old_ending_goes_by_bin() {
        assert_eq!(current_name("0123456789abcdef.pdf"), "0123456789abcdef.bin");
        assert_eq!(current_name("0123456789abcdef.png"), "0123456789abcdef.png");
        assert_eq!(current_name("0123456789abcdef.bin"), "0123456789abcdef.bin");
        // Matrix's names have dots of their own and no ending.
        assert_eq!(current_name("matrix.example.org_AbC-1_thumb800x600"), "matrix.example.org_AbC-1_thumb800x600");
        assert_eq!(current_name("noending"), "noending");
    }

    #[tokio::test]
    async fn a_kept_file_is_whole_and_leaves_nothing_beside_it() {
        let dir = scratch("keep");
        let path = dir.join("deeper").join("a.png");
        keep(&path, b"one").await.unwrap();
        keep(&path, b"two").await.unwrap();
        keep_now(&path, b"three").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"three");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no .part is left");
        // One given up on leaves neither the file nor its part.
        let mut half = Partial::create(&dir.join("b.png")).await.unwrap();
        half.write(b"hal").await.unwrap();
        drop(half);
        assert!(std::fs::read_dir(&dir).unwrap().all(|e| e.unwrap().file_name() == "deeper"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mark_is_the_one_windows_reads_and_says_nothing_of_where() {
        assert_eq!(ZONE, "[ZoneTransfer]\r\nZoneId=3\r\n");
        assert_eq!(zone_path(Path::new("a/b.png")).to_string_lossy(), "a/b.png:Zone.Identifier");
        #[cfg(windows)]
        {
            let dir = scratch("mark");
            let path = dir.join("a.bin");
            keep_now(&path, b"x").unwrap();
            assert_eq!(std::fs::read_to_string(zone_path(&path)).unwrap(), ZONE, "the mark goes with the rename");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
