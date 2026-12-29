//! What leaves every info, warning and error line before it is written.
//!
//! A log is what gets attached to a bug report. The call sites do not print names or what was said, but an error from
//! the HTTP client prints the whole address it was asking for, and a path under the home directory carries the user's
//! name. So each line is passed through here on its way out: an address keeps its scheme and host, and the home
//! directory reads `~`. What a server wrote can hold line breaks, so every line after an event's first is indented and
//! none of them can pose as an entry (#372 C13). Debug and trace lines keep their addresses: they are only written when
//! somebody asks for them.

use std::borrow::Cow;
use std::io::Write;
use std::sync::LazyLock;

use regex::Regex;
use tracing_subscriber::fmt::MakeWriter;

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    // scheme://, any user:password@ (dropped), the host, then path, query and fragment.
    Regex::new(r#"(?i)\b([a-z][a-z0-9+.-]*://)(?:[^/?#\s"'<>\x1b]*@)?([^/?#\s"'<>()\x1b]*)([/?#][^\s"'<>\x1b]*)?"#).expect("a fixed pattern")
});

static HOME: LazyLock<Option<String>> = LazyLock::new(|| {
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok()?;
    let home = home.trim_end_matches(['/', '\\']).to_string();
    (home.len() > 1).then_some(home)
});

fn scrub_with<'a>(text: &'a str, home: Option<&str>) -> Cow<'a, str> {
    let addresses = ADDRESS.replace_all(text, |found: &regex::Captures| {
        let rest = found.get(3).map_or("", |m| m.as_str());
        // Punctuation the sentence put after the address is not part of it.
        let tail = &rest[rest.trim_end_matches([')', ']', ',', '.', ':', ';']).len()..];
        let path = &rest[..rest.len() - tail.len()];
        // A bare "/" says nothing and stays.
        let cut = if path.len() > 1 { "/\u{2026}" } else { path };
        format!("{}{}{cut}{tail}", &found[1], &found[2])
    });
    match home {
        Some(home) if addresses.contains(home) => Cow::Owned(addresses.replace(home, "~")),
        _ => addresses,
    }
}

pub fn scrub(text: &str) -> Cow<'_, str> {
    scrub_with(text, HOME.as_deref())
}

/// One event, its line breaks indented and any carriage return written out. The break that ends it stays.
fn one_entry(event: &str) -> String {
    let (body, end) = match event.strip_suffix('\n') {
        Some(body) => (body, "\n"),
        None => (event, ""),
    };
    format!("{}{end}", body.replace('\r', "\\r").replace(['\n', '\u{2028}', '\u{2029}'], "\n    "))
}

/// A tracing writer in front of another one.
pub struct Scrubbed<M>(pub M);

pub struct ScrubbedWriter<W> {
    inner: W,
    on: bool,
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Scrubbed<M> {
    type Writer = ScrubbedWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        ScrubbedWriter { inner: self.0.make_writer(), on: true }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        // `Level` orders by verbosity: ERROR < WARN < INFO < DEBUG.
        ScrubbedWriter { inner: self.0.make_writer_for(meta), on: *meta.level() <= tracing::Level::INFO }
    }
}

impl<W: Write> Write for ScrubbedWriter<W> {
    /// One event arrives in one piece: the formatter fills its own buffer and writes it once.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let event = String::from_utf8_lossy(buf);
        let event = if self.on { scrub(&event) } else { event };
        self.inner.write_all(one_entry(&event).as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn an_address_keeps_its_scheme_and_host_only() {
        for (from, to) in [
            (
                "error sending request for url (https://files.example.org/u/ada/holiday%20photo.jpg?token=abc)",
                "error sending request for url (https://files.example.org/\u{2026})",
            ),
            ("got https://ada:hunter2@example.org:8448/x, twice", "got https://example.org:8448/\u{2026}, twice"),
            ("see wss://gateway.example.org.", "see wss://gateway.example.org."),
            ("kept https://example.org/ as is", "kept https://example.org/ as is"),
            ("a https://en.example.org/wiki/Ada_(name) page", "a https://en.example.org/\u{2026}) page"),
            ("media mxc://example.org/AbCdEf", "media mxc://example.org/\u{2026}"),
            ("https://example.org?q=ada", "https://example.org/\u{2026}"),
            ("no address here: 10:30 a/b", "no address here: 10:30 a/b"),
        ] {
            assert_eq!(scrub_with(from, None), to, "{from}");
        }
    }

    #[test]
    fn the_home_directory_reads_as_a_tilde() {
        assert_eq!(scrub_with("sealed /home/ada/.local/share/x", Some("/home/ada")), "sealed ~/.local/share/x");
    }

    #[test]
    fn a_line_break_in_an_event_cannot_start_an_entry() {
        assert_eq!(one_entry("said: a\n2026-01-01 INFO b\rc\n"), "said: a\n    2026-01-01 INFO b\\rc\n");
    }

    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<u8>>>);
    impl Write for Kept {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn what_a_subscriber_writes_is_scrubbed_up_to_info_and_left_whole_below() {
        let kept = Kept::default();
        let to = kept.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(Scrubbed(move || to.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("fetch of https://example.org/secret/warned failed");
            tracing::info!("fetch of https://example.org/secret/told failed");
            tracing::debug!("fetch of https://example.org/secret/asked-for failed");
        });
        let out = String::from_utf8(kept.0.lock().unwrap().clone()).unwrap();
        assert!(!out.contains("secret/warned") && !out.contains("secret/told"), "{out}");
        assert!(out.contains("secret/asked-for"), "{out}");
    }
}
