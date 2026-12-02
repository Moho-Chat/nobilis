//! The daemon outlives the window that started it, whose pipes then lead
//! nowhere. Logging into them must cost the line and nothing else: it used to
//! panic whatever task was logging, so connections died without reconnecting.

#![cfg(unix)]

use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn runs_with_nobody_reading_its_output() {
    // Short, and under /tmp: a unix socket's path has to fit in 108 bytes.
    let base = std::path::PathBuf::from(format!("/tmp/nobilis-pipes-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    // Closed before the daemon starts, so its very first line fails.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_nobilis"))
        .env("HOME", &base)
        .env("XDG_CONFIG_HOME", base.join("c"))
        .env("XDG_DATA_HOME", base.join("d"))
        .env("XDG_CACHE_HOME", base.join("k"))
        .env("XDG_RUNTIME_DIR", &base)
        .stdin(Stdio::null())
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .spawn()
        .unwrap();

    let socket = base.join("nobilis").join("nobilis.sock");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut exited = None;
    let listening = loop {
        if UnixStream::connect(&socket).is_ok() {
            break true;
        }
        exited = daemon.try_wait().unwrap();
        if exited.is_some() || Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(&base);
    assert!(listening, "the daemon did not come up with its output closed: {exited:?}");
}
