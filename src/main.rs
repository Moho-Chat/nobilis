// The dispatcher awaits nearly everything the daemon does, as one type deeper than the compiler looks by default.
#![recursion_limit = "256"]
// Nothing in nobilis is unsafe but the two allocator calls below, each allowed
// on its own function. A new `unsafe` anywhere else fails the build (#256).
#![deny(unsafe_code)]
mod account_servers;
mod accounts;
mod apm;
mod atrest;
mod audio;
mod backend;
mod channel_demand;
mod commands;
mod events;
mod export;
mod files;
mod gifs;
mod highlights;
mod ignores;
mod ipc;
mod logfile;
mod logscrub;
mod media_cache;
mod model;
mod notify;
mod net;
mod oggopus;
mod opus_packet;
mod profile;
mod releases;
mod rpc;
mod rsa_keys;
mod runtime;
mod secure;
mod state;
mod store;
mod tls;
mod unfurl;
mod upload;
mod vault;
mod voicenote;

use accounts::AccountStore;
use anyhow::{bail, Context, Result};
use events::EventBus;
use fs2::FileExt;
use runtime::Runtime;
use state::AppState;
use std::path::PathBuf;
use std::sync::Arc;
use store::Store;

struct Options {
    data_dir: PathBuf,
    socket_path: Option<PathBuf>,
    /// Where to keep the log as well as printing it (see logfile.rs).
    log_file: Option<PathBuf>,
    /// The person has said that the files there now are the ones they want, sealed or not (see atrest.rs).
    accept_restored: bool,
}

/// Where this daemon keeps accounts, keys and its lock.
///
/// `dirs::config_dir` rather than a hardcoded `~/.config`, which is an XDG
/// convention and not a universal one: on Windows it produced a dotfile
/// directory in the profile root, which works but is not where anything else
/// on that system looks. Confirmed against a real Windows 11 guest, which put
/// the lock in C:\Users\John\.config rather than in AppData.
///
/// An existing `~/.config/nobilis` still wins, so nobody's accounts move out
/// from under them. That matters on Linux beyond the obvious: the old path
/// ignored XDG_CONFIG_HOME, so a machine that sets it would otherwise find a
/// different directory than the one it has been using all along.
pub fn default_data_dir() -> PathBuf {
    let home = dirs::home_dir().expect("no home directory");
    let legacy = home.join(".config").join("nobilis");
    if legacy.is_dir() {
        return legacy;
    }
    dirs::config_dir().unwrap_or_else(|| home.join(".config")).join("nobilis")
}

fn parse_args() -> Options {
    let mut data_dir = default_data_dir();
    let mut socket_path = None;
    let mut log_file = None;
    let mut accept_restored = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                if let Some(v) = args.next() {
                    data_dir = PathBuf::from(v);
                }
            }
            "--socket-path" => {
                if let Some(v) = args.next() {
                    socket_path = Some(PathBuf::from(v));
                }
            }
            "--log-file" => {
                if let Some(v) = args.next() {
                    log_file = Some(PathBuf::from(v));
                }
            }
            "--accept-restored" => accept_restored = true,
            other => eprintln!("nobilis: ignoring unrecognized argument {other:?}"),
        }
    }

    Options { data_dir, socket_path, log_file, accept_restored }
}

/// Cuts every buffer back to the cap, and gives the space back.
///
/// Split from the cache sweeps above so it can run on its own cadence. The
/// vacuum runs on every pass rather than only after a delete: pages are freed
/// by a message being deleted from a room as well, and the backlog they leave
/// is what kept the file growing when nothing but a prune could reclaim it.
async fn prune_scrollback(state: AppState) {
    // The same settling time the sweeps take: a daemon that has just started
    // is reconnecting and backfilling, and pruning into that is work done
    // twice.
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    loop {
        match state.store.prune_old_messages(SCROLLBACK_KEEP_PER_BUFFER) {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                "scrollback: pruned {n} row(s) beyond {SCROLLBACK_KEEP_PER_BUFFER} kept per buffer"
            ),
            Err(e) => tracing::warn!("scrollback: pruning failed: {e}"),
        }
        match state.store.incremental_vacuum() {
            Ok(0) => {}
            Ok(pages) => tracing::info!("scrollback: handed back {pages} page(s) to the filesystem"),
            Err(e) => tracing::debug!("scrollback: incremental_vacuum failed: {e}"),
        }

        // Kept to the same number the runtime holds, so the list does not
        // grow without bound across restarts while showing only the newest.
        match state.store.prune_transfers(crate::runtime::DCC_KEEP as i64) {
            Ok(0) | Err(_) => {}
            Ok(n) => tracing::info!("transfers: forgot {n} old record(s)"),
        }

        tokio::time::sleep(SCROLLBACK_SWEEP_INTERVAL).await;
    }
}

/// flock()-based singleton lock, same purpose as
/// daemon/nobilis/nobilis.c's acquire_singleton_lock(): prevent two nobilis
/// processes racing the same socket/account-store. The lock file's fd is
/// deliberately leaked (`std::mem::forget`) for the process lifetime - it
/// releases automatically on exit/crash.
fn acquire_singleton_lock(data_dir: &std::path::Path) -> Result<()> {
    let lock_path = data_dir.join("nobilis.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    if file.try_lock_exclusive().is_err() {
        bail!("another nobilis instance is already running (lock held on {})", lock_path.display());
    }
    std::mem::forget(file); // keep the lock for the process lifetime
    Ok(())
}

/// Logging, at a level somebody can actually see.
///
/// `fmt::init()` on its own filtered almost everything out, so the daemon's
/// own account of what it was doing - which room it joined, why a connection
/// dropped, what a backend made of a frame it did not understand - went
/// nowhere, in a process whose output a frontend already pipes somewhere
/// useful. Two protocol bugs were reasoned about from first principles and got
/// wrong because the thing that would have answered them was switched off.
///
/// So: info by default, and RUST_LOG still wins where somebody sets it.
/// Parsed here rather than through tracing-subscriber's env-filter, which is
/// not one of its default features and is not worth a dependency change to
/// read one word.
fn init_logging() {
    let level = match std::env::var("RUST_LOG").unwrap_or_default().to_lowercase().as_str() {
        "" | "info" => tracing::Level::INFO,
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        // A per-target directive ("nobilis=debug"), which this does not parse.
        // The most useful reading of "somebody asked for more" is more.
        other => {
            if other.contains("trace") {
                tracing::Level::TRACE
            } else if other.contains("debug") {
                tracing::Level::DEBUG
            } else {
                tracing::Level::INFO
            }
        }
    };
    // Colour only for a person at a terminal. Started by the app, stdout is a
    // pipe into moho.log - the file a bug report attaches - where the escape
    // codes are noise wrapped around every line.
    use std::io::IsTerminal;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    tracing_subscriber::registry()
        .with(tracing_subscriber::filter::LevelFilter::from_level(level))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(std::io::stdout().is_terminal())
                // Addresses cut to their host before anything is written (`logscrub`).
                .with_writer(logscrub::Scrubbed(std::io::stdout))
                // A line that cannot be written is dropped, and nothing else. The
                // daemon outlives the window that started it, and takes that window's
                // pipes with it as dead ends: tracing-subscriber's default reports
                // the failed write with `eprintln!`, which panics when stderr is gone
                // too, so every task died at its first log line - which for a
                // connection is the moment it drops, before it can reconnect.
                .log_internal_errors(false),
        )
        // The same lines in the log file, once a frontend has named one.
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(logscrub::Scrubbed(logfile::make_writer)).log_internal_errors(false))
        .init();

    // A panic is the line most worth having, and stderr is the dead pipe above.
    let printed = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}\n{}", std::backtrace::Backtrace::force_capture());
        printed(info);
    }));
}


/// Stops a long-running daemon from keeping every byte it has ever needed.
///
/// glibc gives each thread that allocates its own arena, up to eight per core,
/// and never gives an arena's free pages back to the system on its own. A
/// process with a tokio worker per core - thirty-three of them on the machine
/// this was measured on - therefore spreads its allocation over dozens of
/// arenas, and its resident size becomes the high-water mark of everything it
/// has ever done at once rather than what it is holding. Measured on a daemon
/// that had been up half a day: fourteen megabytes in the main heap and two
/// hundred and seventy-seven megabytes across a hundred and forty-seven
/// anonymous mappings, thirty-two of them full-size arenas.
///
/// This is the half that has to happen before there is a second thread to have
/// an arena - which is why main is not `#[tokio::main]` any more. The macro
/// builds the runtime, and therefore every worker thread, before a line of the
/// body runs; setting the cap in there set it after the arenas it was meant to
/// prevent had already been handed out. Measured that way round too: still
/// thirty-two of them.
///
/// Linux and glibc only. A musl build has neither symbol and needs neither -
/// its allocator returns memory as it goes.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
fn cap_malloc_arenas() {
    // SAFETY: mallopt takes two ints and touches nothing of ours. Fewer arenas
    // mean more threads sharing one, which a daemon that spends its life
    // waiting on sockets can afford - and glibc's per-thread cache still
    // absorbs the small allocations without reaching an arena at all.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 4);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn cap_malloc_arenas() {}

/// And the half that hands the free pages back, once the runtime exists.
///
/// Capping the arenas stops the spread; nothing in glibc returns what is
/// already free inside one. `malloc_trim` walks them releasing whole free
/// pages - a few milliseconds, and nothing else in the process notices.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
fn trim_the_heap_periodically() {
    tokio::spawn(async {
        // Not on startup and not often: the point is what a long day leaves
        // behind, and trimming what a busy minute is about to reuse would be
        // work for nothing.
        let mut every = tokio::time::interval(std::time::Duration::from_secs(300));
        every.tick().await;
        loop {
            every.tick().await;
            // SAFETY: releases free pages held by the allocator; nothing that
            // is still allocated moves or is touched.
            unsafe {
                libc::malloc_trim(0);
            }
        }
    });
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_the_heap_periodically() {}

/// How much stack each runtime thread gets.
///
/// tokio's default is 2 MiB, and an unoptimized build does not fit in it.
/// `rpc::methods::dispatch` is one async fn with an arm per method, and without
/// optimization every arm keeps stack slots of its own: its poll frame measured
/// 2.4 MiB (`sub $0x261000,%r11` in the prologue) against 20 KiB for the same
/// function in a release build. The prologue probes the whole frame, so a debug
/// daemon died of a stack overflow on its first request of any kind - the
/// first one anybody noticed was `addAccount`.
///
/// 16 MiB leaves the debug frame room to grow with the methods still to come.
/// It is address space, not memory: a thread only touches the pages it uses,
/// which in a release build is what it always was.
const RUNTIME_THREAD_STACK: usize = 16 * 1024 * 1024;

/// The runtime as the daemon builds it, so a test can run on the same one.
fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(RUNTIME_THREAD_STACK)
        .build()
}

/// The runtime, built by hand so the allocator can be spoken to first.
fn main() -> Result<()> {
    cap_malloc_arenas();
    runtime().context("building the async runtime")?.block_on(run())
}

/// Formats the startup version banner logged by `nobilis` so any attached log
/// immediately identifies the daemon version, git commit, target OS/arch, and
/// build profile.
fn format_startup_banner(version: &str, commit: &str, os: &str, arch: &str, is_debug: bool) -> String {
    let profile = if is_debug { "debug" } else { "release" };
    format!("nobilis {version} ({commit}, {os}/{arch}, {profile})")
}

fn startup_banner() -> String {
    format_startup_banner(
        env!("NOBILIS_VERSION_LABEL"),
        env!("NOBILIS_BUILD_COMMIT"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(debug_assertions),
    )
}

async fn run() -> Result<()> {
    let opts = parse_args();
    if let Some(path) = &opts.log_file {
        if let Err(e) = logfile::set(path) {
            eprintln!("nobilis: cannot write the log to {}: {e}", path.display());
        }
    }
    init_logging();
    tracing::info!("{}", startup_banner());
    trim_the_heap_periodically();

    // Both the `irc` crate's tls-rust feature and the Discord backend's
    // websocket/HTTP clients pull in rustls, but via different transitive
    // paths that don't agree on a default crypto backend (ring vs
    // aws-lc-rs) - left unresolved, rustls refuses to guess and panics on
    // the first TLS handshake of the process. Pin one explicitly, once.
    crate::tls::install_ring_default();

    // There is deliberately no migration from the directories this daemon used
    // when it was called `chatd` and lived in the moho repository. Both halves
    // of it named a path the *client* now owns - `~/.config/moho` is Electron's
    // userData, and `~/.cache/moho` is where the client writes its log - so
    // each was a rename of somebody else's live directory waiting for the day
    // the destination happened not to exist. Old state at either path is left
    // where it is; caches are re-derivable, and accounts.toml and
    // matrix-crypto/ can be carried across by hand.
    std::fs::create_dir_all(&opts.data_dir)
        .with_context(|| format!("creating {}", opts.data_dir.display()))?;

    if let Err(e) = acquire_singleton_lock(&opts.data_dir) {
        tracing::info!("{e}, exiting");
        return Ok(());
    }

    // Before anything sealed is read: accounts.toml, Telegram sessions, OMEMO keys.
    vault::set_key_dir(opts.data_dir.clone());

    let store = Store::open(&opts.data_dir.join("scrollback.db"))
        .context("opening scrollback store")?;
    if opts.accept_restored {
        tracing::info!("the files there now are accepted, sealed or not");
        atrest::ledger().accept_what_is_there().context("noting that the restored files are accepted")?;
    }
    let accounts = match AccountStore::open(opts.data_dir.join("accounts.toml")).context("opening account store") {
        Ok(accounts) => accounts,
        Err(e) => {
            let Some(problem) = atrest::startup_problem(&opts.data_dir, &e) else { return Err(e) };
            tracing::error!("{e:#}");
            println!("{problem}");
            use std::io::Write;
            let _ = std::io::stdout().flush();
            std::process::exit(atrest::NEEDS_THE_PERSON);
        }
    };

    let tor = Arc::new(net::tor::TorManager::new(&opts.data_dir));
    // The network settings used to live on each Sneedchat account, which left
    // them nowhere to be with no Sneedchat account. The first account's are
    // carried over the first time `net.toml` does not exist yet.
    let carried = accounts.all_sneedchat().into_iter().next().map(|a| net::route::NetSettings {
        tor_mode: a.tor_mode.clone(),
        proxy: a.proxy.clone(),
        tunnel_all: false,
    });
    net::route::install(Arc::new(net::route::Router::open(opts.data_dir.join("net.toml"), tor.clone(), carried)));
    // Mark every stored account (including disconnected ones) and their tokens
    // before any connection or RPC runs, so unknown-token fail-closed routing
    // knows genuinely direct accounts and never leaks disconnected routed ones.
    accounts.mark_all_in_router(net::route::router());
    let state = AppState {
        store: Arc::new(store),
        accounts: Arc::new(accounts),
        events: EventBus::new(),
        runtime: Arc::new(Runtime::new()),
        tor,
        shutdown: Arc::new(tokio::sync::Notify::new()),
        voice: Arc::new(backend::discord::voice::VoiceState::new()),
        voice_prefs: Arc::new(crate::audio::VoicePrefsStore::open(opts.data_dir.join("voice.toml"))),
        dcc_prefs: Arc::new(backend::irc::dcc::DccPrefsStore::open(opts.data_dir.join("dcc.toml"))),
        irc_sts: Arc::new(backend::irc::sts::StsStore::open(opts.data_dir.join("irc-sts.toml"))),
        highlights: Arc::new(highlights::HighlightStore::open(opts.data_dir.join("highlights.toml"))),
        ignores: Arc::new(ignores::IgnoreStore::open(opts.data_dir.join("ignores.toml"))),
        notify_levels: Arc::new(crate::notify::NotifyStore::open(opts.data_dir.join("notify.toml"))),
    };
    media_cache::init(state.store.clone(), opts.data_dir.clone());
    // Before any account connects, so the first client to attach sees every
    // conversation it saw last time - see Runtime::restore_layout.
    state.runtime.restore_layout(&state);

    // Reconnect every saved account that the user has not explicitly
    // disconnected, same as daemon/nobilis/actions.c's
    // nobilis_reconnect_saved_accounts() - without this, an account created in
    // a previous run just sits there after a restart.
    for cfg in state.accounts.all_irc() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::irc::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_discord() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::discord::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_sneedchat() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::sneedchat::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_matrix() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::matrix::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_kick() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::kick::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_steam() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::steam::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_twitch() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::twitch::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_telegram() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::telegram::connect::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_stoat() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::stoat::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_fluxer() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::fluxer::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_mattermost() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::mattermost::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_rocketchat() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::rocketchat::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_slack() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::slack::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_googlechat() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::googlechat::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_signal() {
        // An account that is not to connect still has messages due to disappear.
        backend::signal::expiry::watch(&state);
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::signal::spawn(state.clone(), cfg);
        }
    }
    for cfg in state.accounts.all_xmpp() {
        if !state.accounts.is_disconnected(&cfg.account_id()) {
            backend::xmpp::spawn(state.clone(), cfg);
        }
    }

    // What was going on last time, before anything is served: a window that
    // connects immediately should see the same list it was looking at.
    backend::irc::dcc::restore_transfers(&state);

    tokio::spawn(run_housekeeping(state.clone()));
    tokio::spawn(keep_layout(state.clone()));
    tokio::spawn(reap_idle_channels(state.clone()));
    tokio::spawn(atrest::announce(state.clone()));

    let socket_path = opts.socket_path.unwrap_or_else(rpc::default_socket_path);
    let rpc_state = state.clone();

    let shutdown_rpc = state.shutdown.clone();
    let ended = tokio::select! {
        result = rpc::start(rpc_state, opts.data_dir, socket_path) => result,
        // Either route - a signal, or a client asking over the socket -
        // takes the same clean exit below.
        _ = shutdown_signal() => {
            // A bare process kill just drops every TCP connection without
            // telling the server - confirmed live against Libera.Chat, an
            // account killed this way can leave a "ghost" session holding
            // the nick hostage until the network's own ping-timeout
            // notices the dead peer, causing the *next* connect attempt to
            // fail with "Nickname is already in use". Send real QUITs and
            // give them a moment to reach the network before exiting.
            tracing::info!("shutting down, sending QUIT to all connected accounts");
            state.runtime.quit_all("Leaving");
            state.runtime.save_layout(&state);
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            Ok(())
        }
        _ = shutdown_rpc.notified() => {
            tracing::info!("shutdown requested over the socket, sending QUIT to all connected accounts");
            state.runtime.quit_all("Leaving");
            state.runtime.save_layout(&state);
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            Ok(())
        }
    };
    ipc::part();
    ended
}

/// Moves on-demand Kick and Twitch channels back to idle once an hour has
/// passed after the last window stopped showing them (and no stream player is
/// open on them).
async fn reap_idle_channels(state: AppState) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(15));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        state.runtime.demand_reap_idle(&state);
    }
}

/// Writes the layout - every conversation and rail entry - whenever it has
/// changed, so the next start can show it at once (Runtime::restore_layout).
///
/// Compared on what the window draws, not on activity: a busy channel bumps
/// its last-activity time on every message, and rewriting the whole layout
/// for that would be work for nothing.
async fn keep_layout(state: AppState) {
    let mut last: Option<u64> = None;
    let mut every = tokio::time::interval(std::time::Duration::from_secs(20));
    loop {
        every.tick().await;
        let print = state.runtime.layout_fingerprint();
        if last != Some(print) {
            state.runtime.save_layout(&state);
            last = Some(print);
        }
    }
}

/// How often the scrollback is cut back to its cap.
///
/// Its own interval, because it used to share the six-hourly one the media
/// caches use and they are not the same kind of growth. A cache grows with how
/// many distinct people you have seen; scrollback grows with how fast they are
/// talking. Measured on a live daemon, the busiest buffer takes three messages
/// a second - so six hours after a prune that correctly cut it to 5000 it held
/// 24,000 rows, and a full interval reaches something like 65,000. Thirteen
/// times the cap the setting names.
///
/// Fifteen minutes keeps the worst case near 2,700 rows over. It also keeps
/// each pass small, which matters because the prune holds the database while
/// it runs: the once-per-six-hours pass had 44,131 rows to delete and took
/// 2.1 seconds, where a quarter-hourly one has a few thousand.
const SCROLLBACK_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// The number of messages kept per buffer. What the pruning is for.
const SCROLLBACK_KEEP_PER_BUFFER: i64 = 5000;

/// Keeps the stores that grow with use from growing forever: the scrollback
/// database, and the media caches (every distinct poster ever seen leaves a
/// cached avatar - see backend/sneedchat/mod.rs's cached_avatar_path).
///
/// Two loops rather than one, on two intervals, because the two answer to
/// different things - see SCROLLBACK_SWEEP_INTERVAL. Neither is a one-time
/// startup cost, so both re-run for as long as the daemon is up.
async fn run_housekeeping(state: AppState) {
    tokio::spawn(prune_scrollback(state.clone()));

    // Ahead of the wait: this is a one-time local correction, and holding it
    // back a minute would only mean a minute of pictures that should move
    // sitting still.
    backend::discord::retire_still_thumbnails().await;
    backend::sneedchat::remove_retired_caches().await;

    // Let the initial reconnect burst above settle before the first pass.
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    loop {
        media_cache::sweep_all().await;

        tokio::time::sleep(media_cache::SWEEP_INTERVAL).await;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok(); };
    #[cfg(unix)]
    let terminate = async {
        let mut sig = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => return,
        };
        sig.recv().await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod runtime_tests {
    /// A request answered on a worker thread of the daemon's own runtime.
    ///
    /// Tests are built unoptimized, which is the build whose dispatch frame
    /// outgrew tokio's default stack: run there, this is the overflow the
    /// daemon had, and it fails the moment the frame outgrows the stack again.
    /// Spawned rather than run with `block_on`, which would poll on the test's
    /// own thread instead of a worker.
    #[test]
    fn a_request_fits_on_a_runtime_thread() {
        let rt = super::runtime().expect("runtime");
        let answer = rt.block_on(async {
            tokio::spawn(async {
                let state = crate::backend::kick::testkit::simulated_daemon("runtime-stack");
                let subscriptions: crate::rpc::Subscriptions = Default::default();
                crate::rpc::methods::dispatch(&state, "listAccounts", &serde_json::json!({}), &subscriptions).await
            })
            .await
            .expect("the request's task")
        });
        assert!(answer.1.is_none(), "listAccounts failed: {:?}", answer.1);
    }

    #[test]
    fn startup_banner_formats_version_commit_os_arch_and_profile() {
        assert_eq!(
            super::format_startup_banner("1.6.2", "abc1234", "linux", "x86_64", false),
            "nobilis 1.6.2 (abc1234, linux/x86_64, release)"
        );
        assert_eq!(
            super::format_startup_banner("development", "abc1234-modified", "windows", "x86_64", true),
            "nobilis development (abc1234-modified, windows/x86_64, debug)"
        );

        let live = super::startup_banner();
        assert!(live.starts_with("nobilis "), "unexpected banner: {live}");
        assert!(live.contains(env!("NOBILIS_VERSION_LABEL")), "missing version label: {live}");
        assert!(live.contains(env!("NOBILIS_BUILD_COMMIT")), "missing commit: {live}");
        assert!(
            live.contains(&format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)),
            "missing os/arch: {live}"
        );
        let expected_profile = if cfg!(debug_assertions) { "debug" } else { "release" };
        assert!(live.ends_with(&format!(", {expected_profile})")), "missing profile: {live}");
    }
}
