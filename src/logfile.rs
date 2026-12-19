//! The daemon's own log file, which outlives every window.
//!
//! A frontend that starts the daemon reads its output through a pipe, but the
//! daemon outlives that frontend and is adopted by the next one, whose pipe it
//! never had: from then on every line went into a pipe nobody reads. Moho 2
//! lost the one line that would have said why a file could not be fetched
//! that way. So the daemon writes its lines to a file as well, which a
//! frontend names (`--log-file` when it starts the daemon, `setLogFile` on
//! every connect, so an adopted daemon starts writing there too) - the
//! frontend owns its cache directory and what goes in a bug report; the daemon
//! only keeps the file.
//!
//! Two generations of 4 MB, as Moho 1's own log keeps: enough for a session's
//! chatter and the one before, small enough that nothing fills a disk.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

struct Open {
    path: PathBuf,
    file: std::fs::File,
    written: u64,
}

static CURRENT: Mutex<Option<Open>> = Mutex::new(None);

/// The previous generation of `path`: `nobilis.log` → `nobilis.log.1`.
pub fn previous(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".1");
    path.with_file_name(name)
}

fn open(path: &Path) -> std::io::Result<Open> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Picks up where the last run left off, so a restart keeps the lines that
    // explain why it restarted.
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let written = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok(Open { path: path.to_path_buf(), file, written })
}

/// Writes to `path` from now on. The same path again changes nothing; a
/// different one closes the old file.
pub fn set(path: &Path) -> std::io::Result<()> {
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if current.as_ref().is_some_and(|o| o.path == path) {
        return Ok(());
    }
    *current = Some(open(path)?);
    Ok(())
}

/// Where the log is going, if anywhere.
pub fn path() -> Option<PathBuf> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|o| o.path.clone())
}

fn rotate(o: &mut Open) {
    // Another process may have rotated it already; whatever happens, writing goes on.
    let _ = std::fs::rename(&o.path, previous(&o.path));
    if let Ok(fresh) = open(&o.path) {
        *o = fresh;
        o.written = 0;
    }
}

/// One formatted line (or several), appended whole.
fn append(bytes: &[u8]) {
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    let Some(o) = current.as_mut() else { return };
    if o.written >= MAX_BYTES {
        rotate(o);
    }
    // A line that cannot be written is dropped: logging must never take a task down.
    if o.file.write_all(bytes).is_ok() {
        o.written += bytes.len() as u64;
    }
}

/// The tracing writer for the file: each event is formatted into a buffer and
/// written in one piece when it is done, so lines never interleave.
#[derive(Default)]
pub struct LineWriter(Vec<u8>);

impl Write for LineWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LineWriter {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            append(&self.0);
        }
    }
}

/// What `with_writer` takes: a fresh line buffer per event.
pub fn make_writer() -> LineWriter {
    LineWriter::default()
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *CURRENT.lock().unwrap() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_go_to_the_file_and_it_turns_over_at_its_cap() {
        let dir = std::env::temp_dir().join(format!("nobilis-logfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nobilis.log");
        reset_for_test();
        set(&path).unwrap();
        assert_eq!(super::path().as_deref(), Some(path.as_path()));
        {
            let mut w = make_writer();
            w.write_all(b"first line\n").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first line\n");

        // Past the cap, the next line starts a new file and the old one is kept.
        CURRENT.lock().unwrap().as_mut().unwrap().written = MAX_BYTES;
        {
            let mut w = make_writer();
            w.write_all(b"second line\n").unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second line\n");
        assert_eq!(std::fs::read_to_string(previous(&path)).unwrap(), "first line\n");

        // Naming the same file again keeps it open where it is.
        set(&path).unwrap();
        assert_eq!(CURRENT.lock().unwrap().as_ref().unwrap().written, "second line\n".len() as u64);
        reset_for_test();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
