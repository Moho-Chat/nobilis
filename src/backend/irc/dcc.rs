//! Receiving a file over DCC, which on IRC is how XDCC bots hand one over.
//!
//! Its own file beside the rest of `irc/`, the way `voice.rs` sits beside the
//! rest of `discord/`: it is a second protocol that rides on the first, with
//! its own sockets and its own state, and folding it into the message loop
//! would bury it.
//!
//! Everything in an offer is chosen by whoever sent it - the name, the size,
//! the address, the port - so the whole module is written against that. Three
//! rules carry it, and each is a test rather than a habit:
//!
//! 1. No string from the network reaches the filesystem. The name we write is
//!    derived here and joined onto our own configured directory, so traversal
//!    is not blocked so much as unrepresentable.
//! 2. Limits are enforced against the stream, never against the claim. The
//!    advertised size is a claim.
//! 3. The route is inherited from the connection that carried the offer. An
//!    account reached through Tor transfers through Tor, and a proxy that will
//!    not carry it is an error rather than a reason to dial direct.
//!
//! Sending is the other direction and a different shape. Receiving only ever
//! dials out; sending has to listen and publish an address, which is why it is
//! the half with conditions on it - refused outright on a connection through a
//! proxy, since the address it would have to give out is the one the proxy
//! exists to keep quiet.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use crate::state::AppState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A DCC message we understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dcc {
    Send(DccSend),
    /// The sender agreeing to start from an offset we asked for.
    ///
    /// The second half of RESUME: we say where we got to, they say where they
    /// will start. Their answer is the one that counts - a sender is free to
    /// answer with a different position, or not to answer at all.
    Accept {
        file_name: String,
        port: u16,
        position: u64,
        /// Only on the answer about a passive offer, where the port is 0 and
        /// the token is what says which offer is meant.
        token: Option<String>,
    },
    /// Recognised but not offered here - DCC CHAT and friends. Kept apart from
    /// "not DCC at all" so it can be answered with a reason rather than shown
    /// as a line of control characters.
    Unsupported(String),
}

/// An offer of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DccSend {
    /// What they called it, kept only to show and to log. Never used to build
    /// a path - `file_name` is.
    pub raw_name: String,
    /// What we would write, already made safe.
    pub file_name: String,
    pub addr: IpAddr,
    pub port: u16,
    pub size: u64,
    /// Present on a passive (reverse) offer, where the sender is asking *us*
    /// to listen. Refused - see `passive` below.
    pub token: Option<String>,
}

impl DccSend {
    /// The sender cannot accept an inbound connection and wants us to listen
    /// instead. Refused: it would mean opening a socket and publishing an
    /// address, which on a Tor-routed account cannot be done without undoing
    /// the tunnel, and which nothing here does yet in any case.
    pub fn passive(&self) -> bool {
        self.port == 0 || self.token.is_some()
    }
}

/// Pulls a DCC message out of a PRIVMSG body, if it is one.
///
/// The body still has its CTCP delimiters on: the `irc` crate answers VERSION
/// and PING itself and passes everything else through untouched, which is why
/// an offer arrives here looking like an ordinary message.
pub fn parse_dcc(body: &str) -> Option<Dcc> {
    let inner = body.strip_prefix('\u{1}')?;
    // The trailing delimiter is supposed to be there and often is not.
    let inner = inner.strip_suffix('\u{1}').unwrap_or(inner);
    let rest = inner.strip_prefix("DCC ").or_else(|| inner.strip_prefix("dcc "))?;
    let rest = rest.trim();

    let (verb, args) = rest.split_once(char::is_whitespace)?;
    if verb.eq_ignore_ascii_case("ACCEPT") {
        return parse_accept(args).or(Some(Dcc::Unsupported("ACCEPT".into())));
    }
    if !verb.eq_ignore_ascii_case("SEND") {
        return Some(Dcc::Unsupported(verb.to_uppercase()));
    }
    parse_send(args).map(Dcc::Send)
}

/// `DCC ACCEPT <filename> <port> <position>`, and for a passive offer
/// `DCC ACCEPT <filename> 0 <position> <token>` (the shape irssi writes and
/// reads, `src/irc/dcc/dcc-resume.c`).
///
/// The filename is echoed back and may be quoted, may contain spaces, and is
/// not to be trusted as a path - it is otherwise ignored. Who sent the answer,
/// the port and the token are what identify the transfer.
fn parse_accept(args: &str) -> Option<Dcc> {
    let args = args.trim();
    let (name, rest) = if let Some(rest) = args.strip_prefix('"') {
        let (name, rest) = rest.split_once('"')?;
        (name.to_string(), rest.to_string())
    } else {
        // The numbers come off the end, where the shape of the line is fixed.
        let fields: Vec<&str> = args.split_whitespace().collect();
        let n = fields.len();
        let passive = n >= 4 && fields[n - 3] == "0" && fields[n - 2].parse::<u64>().is_ok();
        let numbers = if passive { 3 } else { 2 };
        if n <= numbers {
            return None;
        }
        (fields[..n - numbers].join(" "), fields[n - numbers..].join(" "))
    };
    let mut numbers = rest.split_whitespace();
    let port: u16 = numbers.next()?.parse().ok()?;
    let position: u64 = numbers.next()?.parse().ok()?;
    let token = numbers.next().filter(|_| port == 0).map(str::to_string);
    Some(Dcc::Accept { file_name: name, port, position, token })
}

/// `<name> <address> <port> <size> [token]`, where the name may be quoted.
///
/// Unquoted names containing spaces are genuinely ambiguous in this protocol
/// and always have been - mIRC quotes them for exactly that reason. The
/// numeric fields are taken from the end when the simple reading does not fit,
/// which recovers the common case. Getting it wrong costs a refused transfer
/// and nothing else: the name is made safe either way, and the address is
/// checked either way.
fn parse_send(args: &str) -> Option<DccSend> {
    let args = args.trim();
    let (raw_name, tail) = if let Some(rest) = args.strip_prefix('"') {
        let (name, rest) = rest.split_once('"')?;
        (name.to_string(), rest.trim().to_string())
    } else {
        let parts: Vec<&str> = args.split_whitespace().collect();
        // A name of one token followed by the three or four numbers.
        if parts.len() == 4 || parts.len() == 5 {
            (parts[0].to_string(), parts[1..].join(" "))
        } else {
            // Take the numbers off the end and let the name keep its spaces.
            let numeric_tail = parts.iter().rev().take_while(|t| t.chars().all(|c| c.is_ascii_digit())).count();
            let take = numeric_tail.min(4);
            if take < 3 || parts.len() <= take {
                return None;
            }
            let split = parts.len() - take;
            (parts[..split].join(" "), parts[split..].join(" "))
        }
    };

    let fields: Vec<&str> = tail.split_whitespace().collect();
    if fields.len() < 3 {
        return None;
    }
    let addr = parse_address(fields[0])?;
    let port: u16 = fields[1].parse().ok()?;
    let size: u64 = fields[2].parse().ok()?;
    let token = fields.get(3).map(|t| t.to_string());

    Some(DccSend {
        file_name: defused(safe_file_name(&raw_name)),
        raw_name: shown(&raw_name),
        addr,
        port,
        size,
        token,
    })
}

/// The address field, which is conventionally a 32-bit number rather than
/// anything that looks like an address.
///
/// Newer clients send an IPv6 literal instead, and some send dotted quad, so
/// all three are read. Addresses that could only point back into this machine
/// or its own network segment are refused: the only thing this module ever
/// sends is an eight-byte acknowledgement, so the reach is small, but there is
/// no reason for somebody else's offer to name our loopback.
///
/// An IPv4 address written as IPv6 (`::ffff:127.0.0.1`) is judged, and dialled,
/// as the IPv4 address it is. Private addresses (10/8, 192.168/16, `fc00::/7`)
/// are accepted: a file from somebody on the same network is an ordinary thing,
/// and nothing is connected to before the offer is accepted.
fn parse_address(field: &str) -> Option<IpAddr> {
    let addr = if let Ok(n) = field.parse::<u32>() {
        IpAddr::V4(Ipv4Addr::from(n))
    } else {
        field.parse::<IpAddr>().ok()?
    }
    .to_canonical();
    if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
        return None;
    }
    if let IpAddr::V4(v4) = addr {
        // 169.254/16, and 255.255.255.255.
        if v4.is_link_local() || v4.is_broadcast() {
            return None;
        }
    }
    // fe80::/10.
    if let IpAddr::V6(v6) = addr {
        if v6.segments()[0] & 0xffc0 == 0xfe80 {
            return None;
        }
    }
    Some(addr)
}

/// The longest name we will write, in characters.
///
/// Comfortably inside every filesystem's own limit while leaving room for the
/// `.part` suffix and a " (2)" from deduplication.
const MAX_NAME_CHARS: usize = 120;

/// A name safe to join onto the download directory, from one that is not.
///
/// Written to be dull rather than clever, because it is the single thing
/// standing between a stranger's string and the filesystem. It always returns
/// a name: there is no error path to forget to handle, and no input that
/// produces something with a directory in it.
///
/// Deliberately stricter than a Unix-only version would need to be. A name
/// that is harmless here can be a device on Windows, and a trailing dot or
/// space is quietly dropped there - so `evil.exe.` and `evil.exe` are the same
/// file on one platform and not on the other, which is exactly the kind of
/// difference that survives a review.
pub fn safe_file_name(raw: &str) -> String {
    // Both separators regardless of platform: the name came off the network,
    // not off this filesystem, so it may use either.
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    // Drops a drive letter, and an alternate data stream with it.
    let base = base.rsplit(':').next().unwrap_or("");

    let cleaned: String = base
        .chars()
        .filter(|c| !crate::files::draws_as_nothing(*c))
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || c.is_control() || crate::files::reorders_text(c) {
                '_'
            } else {
                c
            }
        })
        .collect();

    // Leading dots would hide it; trailing dots and spaces are dropped by
    // Windows itself, so a name is trimmed here rather than being renamed
    // out from under us later.
    let trimmed = cleaned.trim_start_matches('.').trim_end_matches(['.', ' ']);
    let capped = cap_length(trimmed);

    // Windows keeps these reserved whatever extension follows, and opening one
    // talks to a device instead of a file.
    if crate::files::is_device(&capped) {
        return format!("_{capped}");
    }
    if capped.is_empty() {
        return "download".to_string();
    }
    capped
}

/// The kinds of file Windows Explorer reads by itself, on showing the folder
/// they are in: an icon or a location in one is fetched without it being opened.
const EXPLORER_ENDINGS: &[&str] =
    &["url", "scf", "lnk", "library-ms", "searchconnector-ms", "search-ms", "website", "theme", "themepack", "deskthemepack"];
const EXPLORER_NAMES: &[&str] = &["desktop.ini", "autorun.inf"];

/// A safe name for a file that is arriving: one Explorer would read by itself
/// gets an ending that means nothing.
pub fn defused(name: String) -> String {
    let ending = name.rsplit_once('.').map(|(_, end)| end);
    let read = ending.is_some_and(|end| EXPLORER_ENDINGS.iter().any(|e| end.eq_ignore_ascii_case(e)))
        || EXPLORER_NAMES.iter().any(|n| name.eq_ignore_ascii_case(n));
    if read {
        format!("{name}.download")
    } else {
        name
    }
}

/// What they called it, as it may be shown: in the order it is written, with
/// nothing in it that cannot be seen.
fn shown(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !crate::files::reorders_text(*c) && !crate::files::draws_as_nothing(*c))
        .collect()
}

/// Shortens a long name while keeping what it is a file of.
fn cap_length(name: &str) -> String {
    if name.chars().count() <= MAX_NAME_CHARS {
        return name.to_string();
    }
    // Only a short trailing run counts as an extension; a name with a dot
    // three quarters of the way through has not got one.
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e)
        .filter(|e| !e.is_empty() && e.chars().count() <= 10 && !e.contains(' '))
        .unwrap_or("");
    let room = MAX_NAME_CHARS - ext.chars().count() - if ext.is_empty() { 0 } else { 1 };
    let stem: String = name.chars().take(room).collect();
    if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{ext}")
    }
}

/// Which offer a resume was asked about: who made it, and where.
///
/// A `DCC ACCEPT` is believed only from the nick that was asked, on the same
/// account, for the same port - and, since every passive offer is on port 0,
/// the same token. The filename comes back echoed and quoted differently by
/// every bot, and is not something to match on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AcceptKey {
    account_id: String,
    /// Lowercased, the way nicks are compared.
    nick: String,
    port: u16,
    token: Option<String>,
}

impl AcceptKey {
    fn new(account_id: &str, nick: &str, port: u16, token: Option<&str>) -> Self {
        Self {
            account_id: account_id.to_string(),
            nick: nick.to_lowercase(),
            port,
            // Only a passive offer's answer carries one.
            token: token.filter(|_| port == 0).map(str::to_string),
        }
    }
}

/// Senders that have been asked to resume, and are yet to answer.
static AWAITING_ACCEPT: std::sync::Mutex<Option<std::collections::HashMap<AcceptKey, tokio::sync::oneshot::Sender<u64>>>> =
    std::sync::Mutex::new(None);

/// How long to wait for a `DCC ACCEPT` before starting from nothing.
///
/// Short on purpose. A sender that does not do RESUME says nothing at all
/// rather than refusing, so this is the whole of the protocol's answer to
/// "do you support it", and every second of it is a second the file is not
/// being transferred.
const ACCEPT_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

/// Nothing, when a question with the same key is already out: the answer could
/// not be told apart, so the second transfer starts from nothing instead.
fn park_for_accept(key: &AcceptKey) -> Option<tokio::sync::oneshot::Receiver<u64>> {
    let mut held = AWAITING_ACCEPT.lock().unwrap();
    let map = held.get_or_insert_with(std::collections::HashMap::new);
    if map.contains_key(key) {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    map.insert(key.clone(), tx);
    Some(rx)
}

fn stop_waiting(key: &AcceptKey) {
    if let Some(map) = AWAITING_ACCEPT.lock().unwrap().as_mut() {
        map.remove(key);
    }
}

/// Hands a sender's answer to whoever asked for it.
fn deliver_accept(key: &AcceptKey, position: u64) -> bool {
    let waiting = AWAITING_ACCEPT.lock().unwrap().as_mut().and_then(|m| m.remove(key));
    match waiting {
        Some(tx) => tx.send(position).is_ok(),
        None => false,
    }
}

// --- part files ----------------------------------------------------------

/// Whose a part file is: the account, the nick that offered it, and how big
/// they said it was. It is part of the part file's name, so that a later offer
/// can only continue what the same sender left, also after a restart.
///
/// Not the port or the token: a bot picks new ones for every offer, and a
/// resume is by definition a later offer.
fn sender_tag(account_id: &str, nick: &str, size: u64) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(account_id.as_bytes());
    hash.update([0]);
    hash.update(nick.to_lowercase().as_bytes());
    hash.update([0]);
    hash.update(size.to_be_bytes());
    hex::encode(&hash.finalize()[..6])
}

/// Where a transfer is written while it is still running.
///
/// Alongside the eventual file rather than in a temp directory, so the rename
/// at the end cannot cross a filesystem, and so an abandoned one is obvious.
pub fn part_path(target: &Path, tag: &str) -> PathBuf {
    let mut name = target.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".");
    name.push(tag);
    name.push(".part");
    target.with_file_name(name)
}

/// The part files being written now.
static BUSY: std::sync::Mutex<Option<std::collections::HashSet<PathBuf>>> = std::sync::Mutex::new(None);

/// A part file that one transfer is writing, and no other may until this is
/// dropped.
struct Claim {
    part: PathBuf,
}

impl Claim {
    fn take(part: PathBuf) -> Option<Self> {
        let free = BUSY.lock().unwrap().get_or_insert_with(std::collections::HashSet::new).insert(part.clone());
        // Built only when the insert took: dropping one releases the path.
        free.then(|| Self { part })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(busy) = BUSY.lock().unwrap().as_mut() {
            busy.remove(&self.part);
        }
    }
}

/// A part file to carry on with, and where the sender agreed to start.
pub struct Resume {
    position: u64,
    part: Claim,
}

/// `target`, then "name (2).ext", "name (3).ext"...
fn numbered(target: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name, String::new()),
    };
    std::iter::once(target.to_path_buf()).chain((2..1000).map(move |n| target.with_file_name(format!("{stem} ({n}){ext}"))))
}

/// Whether anything at all is at `path`, a link to nowhere included.
fn taken(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// A name in `dir` for a transfer starting from nothing, and its part file.
///
/// Receiving the same file twice should leave two of them, the way a browser's
/// download does, rather than quietly replacing the first.
fn reserve(dir: &Path, name: &str, tag: &str) -> Result<(PathBuf, Claim)> {
    let wanted = dir.join(name);
    let found = numbered(&wanted).find_map(|target| {
        let part = part_path(&target, tag);
        if taken(&target) || taken(&part) {
            return None;
        }
        Claim::take(part).map(|claim| (target, claim))
    });
    found.context("there are too many files of that name already")
}

/// Moves `from` to `to` only if nothing is there, with no moment in between in
/// which something could appear and be replaced.
fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => {
            // Left behind, it is a second name for a whole file, which nothing
            // resumes into.
            let _ = std::fs::remove_file(from);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        // A disk with no hard links (FAT, some network drives).
        Err(_) => move_over_placeholder(from, to),
    }
}

/// The same, by taking the name with an empty file of our own first.
fn move_over_placeholder(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Gives a whole file its name: `target`, or the next free one if something has
/// appeared there since the transfer began.
fn move_into_place(part: &Path, target: &Path) -> std::io::Result<PathBuf> {
    for candidate in numbered(target) {
        match move_new(part, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// How far along, in the width the sender is expecting.
///
/// Four bytes for a file that fits in four bytes, eight for one that does
/// not. The field was 32 bits when DCC was written, and a count that wraps at
/// 4 GiB tells a sender the file has gone backwards in the middle of it - so
/// the width is decided from the size that was offered, before the first byte
/// arrives, and never changes under a sender part way through.
fn acknowledgement(received: u64, size: u64) -> Vec<u8> {
    if size > u64::from(u32::MAX) {
        received.to_be_bytes().to_vec()
    } else {
        (received as u32).to_be_bytes().to_vec()
    }
}

/// Confirms a target really does sit directly inside the download directory.
///
/// Belt and braces over the naming rules above rather than the primary
/// defence: if any of this is ever wrong, it should fail here instead of
/// writing somewhere unintended. Compares the resolved directory rather than
/// the strings, so a symlinked download folder still works while `..` in a
/// name that somehow survived would not.
pub fn assert_inside(dir: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().context("target has no parent directory")?;
    let dir = dir.canonicalize().with_context(|| format!("resolving {}", dir.display()))?;
    let parent = parent.canonicalize().with_context(|| format!("resolving {}", parent.display()))?;
    if dir != parent {
        bail!("refusing to write outside the download folder");
    }
    Ok(())
}

// --- preferences ---------------------------------------------------------

/// What receiving is allowed to do, at ~/.config/nobilis/dcc.toml.
///
/// Lives with the daemon rather than the frontend because the daemon is what
/// writes the file. A download folder held in the renderer would mean a
/// network-driven write aimed by whichever window happened to ask, and the
/// point of keeping it here is that there is only one answer and it is not
/// reachable from a message.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
// Matching VoicePrefs beside it: these go to a frontend as they are, so they
// are named the way the frontend names things rather than being translated at
// every boundary.
#[serde(rename_all = "camelCase")]
pub struct DccPrefs {
    /// None means the platform's own downloads folder, which is what somebody
    /// who has never chosen wants.
    #[serde(default)]
    pub directory: Option<String>,
    /// Refuse anything claiming to be bigger, and stop anything that turns out
    /// to be. Zero means no limit, which is a choice somebody can make.
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    /// Ask again, by itself, when a transfer stops short of the whole file.
    ///
    /// Only where the request that started it can be repeated - an XDCC pack
    /// number somebody typed - and only while each attempt is bringing more
    /// of the file than the last. On by default: a sender that cuts every
    /// transfer off at four minutes makes a large file unobtainable by hand,
    /// and asking again is exactly what a person would do.
    #[serde(default = "default_auto_resume")]
    pub auto_resume: bool,
    #[serde(default = "default_max_transfers")]
    pub max_transfers: usize,
    /// Bytes a second, across all transfers at once. Zero means as fast as it
    /// comes, which is the right default: somebody who needs a limit knows
    /// they need one, and somebody who does not should not be throttled by a
    /// guess about their connection.
    #[serde(default)]
    pub max_rate: u64,
    /// Take offers without asking. Off, and worth keeping off: an offer is a
    /// stranger putting a file on your disk.
    #[serde(default)]
    pub auto_accept: bool,
    /// The address to publish when sending a file, where the machine cannot
    /// work it out for itself. Behind a router it never can: it knows its own
    /// side of the network and not the one the other person has to reach.
    #[serde(default)]
    pub advertised_ip: Option<String>,
}

fn default_max_bytes() -> u64 {
    4 * 1024 * 1024 * 1024
}

fn default_auto_resume() -> bool {
    true
}

/// What somebody typed to make a bot send a file, kept so it can be typed
/// again.
///
/// Keyed by account and by the nick it was said to, lowercased because IRC
/// nicks are compared that way. Only the most recent request to a given bot
/// is kept: asking for pack 5 and then pack 9 means the one still arriving is
/// 9, and a queue of remembered requests would re-ask for things nobody is
/// waiting on.
static LAST_REQUEST: std::sync::Mutex<Option<std::collections::HashMap<(String, String), String>>> =
    std::sync::Mutex::new(None);

/// How many times a file will be asked for again before giving up.
///
/// High, because the case this exists for is a sender that stops every
/// transfer after a fixed time: a large enough file legitimately needs a
/// dozen goes. The real brake is the progress check below, not this.
const MAX_AUTO_RESUMES: u32 = 24;

/// How long to leave a bot alone before asking again.
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(12);

/// Remembers an XDCC request, if that is what this message is.
///
/// Called for everything sent to a person, and quietly ignores the rest. The
/// shape is the one every XDCC bot in the world has used since the nineties:
/// `xdcc send #12`, give or take the hash and the case.
pub(super) fn remember_request(account_id: &str, target: &str, body: &str) {
    if target.starts_with('#') || target.starts_with('&') {
        return;
    }
    let lower = body.trim().to_lowercase();
    let is_request = (lower.starts_with("xdcc send") || lower.starts_with("xdcc get"))
        && lower.split_whitespace().nth(2).is_some_and(|n| n.trim_start_matches('#').parse::<u32>().is_ok());
    if !is_request {
        return;
    }
    let mut held = LAST_REQUEST.lock().unwrap();
    held.get_or_insert_with(std::collections::HashMap::new)
        .insert((account_id.to_string(), target.to_lowercase()), body.trim().to_string());
    tracing::debug!("dcc: remembering \"{}\" to {target}, in case it has to be asked again", body.trim());
}

fn remembered_request(account_id: &str, nick: &str) -> Option<String> {
    LAST_REQUEST.lock().unwrap().as_ref()?.get(&(account_id.to_string(), nick.to_lowercase())).cloned()
}

/// How far each part file has got, and how many times it has been asked for.
///
/// Keyed by the part file, which is the one name that stays the same across
/// attempts at the same file.
static RESUME_ATTEMPTS: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, (u32, u64)>>> =
    std::sync::Mutex::new(None);

/// Whether to ask again, and the bookkeeping that decides it.
///
/// Two brakes, and the second is the one that matters. A cap on attempts
/// stops a loop eventually; requiring that each attempt bring *more* of the
/// file than the last stops it immediately when asking again is not working -
/// a bot that hangs up at the same place every time, or one that has stopped
/// answering, gets asked twice and then left alone.
fn should_ask_again(part: &Path, have: u64) -> bool {
    let mut held = RESUME_ATTEMPTS.lock().unwrap();
    let map = held.get_or_insert_with(std::collections::HashMap::new);
    let (attempts, best) = map.get(part).copied().unwrap_or((0, 0));
    if attempts >= MAX_AUTO_RESUMES || have <= best {
        map.remove(part);
        return false;
    }
    map.insert(part.to_path_buf(), (attempts + 1, have));
    true
}

/// Forgets a file's history, once it is no longer being chased.
fn stop_chasing(part: &Path) {
    if let Some(map) = RESUME_ATTEMPTS.lock().unwrap().as_mut() {
        map.remove(part);
    }
}

fn default_max_transfers() -> usize {
    3
}

impl Default for DccPrefs {
    fn default() -> Self {
        Self {
            directory: None,
            max_bytes: default_max_bytes(),
            max_transfers: default_max_transfers(),
            max_rate: 0,
            auto_accept: false,
            auto_resume: default_auto_resume(),
            advertised_ip: None,
        }
    }
}

impl DccPrefs {
    /// Where files land, resolved.
    pub fn download_dir(&self) -> PathBuf {
        resolve_download_dir(self.directory.as_deref(), dirs::download_dir(), dirs::home_dir())
    }
}

/// The download folder, in the order the answer should be looked for.
///
/// Whatever the platform says first: `XDG_DOWNLOAD_DIR` from user-dirs on
/// Linux, `FOLDERID_Downloads` on Windows. Somewhere of one's own only when
/// somebody has actually named one.
///
/// The last resort is the interesting part. On Linux `dirs` reports nothing at
/// all when user-dirs has no `XDG_DOWNLOAD_DIR` line, which is an ordinary
/// state for a machine that has never run a desktop's first-run setup - and
/// this one is such a machine. Falling through to the home directory there
/// drops downloaded files loose in it. The XDG user-dirs spec gives
/// `$HOME/Downloads` as the default for that entry when it is unset, so that
/// is what is used, which is also what Chromium does for the same question
/// and so what the rest of moho already resolves to.
fn resolve_download_dir(configured: Option<&str>, platform: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    configured
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or(platform)
        .or_else(|| home.map(|h| h.join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod download_dir_tests {
    use super::*;

    fn p(s: &str) -> Option<PathBuf> {
        Some(PathBuf::from(s))
    }

    #[test]
    fn somewhere_chosen_wins() {
        assert_eq!(resolve_download_dir(Some("/srv/files"), p("/home/a/Downloads"), p("/home/a")), PathBuf::from("/srv/files"));
    }

    #[test]
    fn otherwise_the_platform_answers() {
        assert_eq!(resolve_download_dir(None, p("/home/a/Downloads"), p("/home/a")), PathBuf::from("/home/a/Downloads"));
        // An empty setting is not a choice; it is the absence of one.
        assert_eq!(resolve_download_dir(Some(""), p("/home/a/Downloads"), p("/home/a")), PathBuf::from("/home/a/Downloads"));
    }

    #[test]
    fn a_machine_with_no_user_dirs_still_uses_a_downloads_folder() {
        // The case this exists for: no XDG_DOWNLOAD_DIR, so `dirs` says
        // nothing. Files must not end up loose in the home directory.
        assert_eq!(resolve_download_dir(None, None, p("/home/a")), PathBuf::from("/home/a/Downloads"));
    }
}

pub struct DccPrefsStore {
    path: PathBuf,
    inner: std::sync::Mutex<DccPrefs>,
}

impl DccPrefsStore {
    pub fn open(path: PathBuf) -> Self {
        let inner = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            // Defaults are a working configuration, and a daemon that refused
            // to start over a bad preferences file would be worse than one
            // that asks before every transfer.
            .unwrap_or_default();
        Self { path, inner: std::sync::Mutex::new(inner) }
    }

    pub fn get(&self) -> DccPrefs {
        self.inner.lock().unwrap().clone()
    }

    pub fn update(&self, edit: impl FnOnce(&mut DccPrefs)) -> DccPrefs {
        let mut prefs = self.inner.lock().unwrap();
        edit(&mut prefs);
        let out = prefs.clone();
        if let Ok(text) = toml::to_string_pretty(&out) {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = self.path.with_extension("toml.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
        out
    }
}

// --- the transfer --------------------------------------------------------

/// How much to read at once. Large enough not to syscall per packet, small
/// enough that cancelling is felt immediately.
const CHUNK: usize = 64 * 1024;

/// How often to report progress.
///
/// Timed rather than counted in bytes: a byte interval reports constantly on
/// a fast transfer and almost never on a slow one, which is backwards - the
/// slow one is the one somebody is watching to see whether it is moving at
/// all. It also makes the rate below a measurement over a known interval
/// rather than over however long the last half megabyte happened to take.
const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(400);

/// What a transfer tells the world as it runs.
pub struct Progress {
    pub received: u64,
    /// Bytes a second, over the last interval rather than the whole transfer:
    /// an average since the start keeps showing a healthy rate for a transfer
    /// that stalled a minute ago.
    pub rate: u64,
}

/// Holds a transfer to a set number of bytes a second.
///
/// Averaged over a window that restarts rather than over the whole transfer,
/// so a slow start cannot bank credit and then be spent as a burst - which is
/// the failure people notice, because the burst is what saturates the line
/// they set the limit to protect.
struct RateLimiter {
    rate: u64,
    window_start: std::time::Instant,
    window_bytes: u64,
}

impl RateLimiter {
    fn new(rate: u64) -> Self {
        Self { rate, window_start: std::time::Instant::now(), window_bytes: 0 }
    }

    /// How much to ask for at once.
    ///
    /// Small enough under a limit that the waits between reads stay short:
    /// one 64KB read at 32KB/s would be a two second sleep, and a cancel
    /// pressed during it would appear to do nothing.
    fn read_size(&self) -> usize {
        if self.rate == 0 {
            return CHUNK;
        }
        (self.rate / 8).clamp(4096, CHUNK as u64) as usize
    }

    async fn take(&mut self, n: u64) {
        if self.rate == 0 {
            return;
        }
        self.window_bytes += n;
        let owed = std::time::Duration::from_secs_f64(self.window_bytes as f64 / self.rate as f64);
        let spent = self.window_start.elapsed();
        if owed > spent {
            tokio::time::sleep(owed - spent).await;
        }
        if self.window_start.elapsed() >= std::time::Duration::from_secs(1) {
            self.window_start = std::time::Instant::now();
            self.window_bytes = 0;
        }
    }
}

/// Receives one offered file.
///
/// The route comes in as a `Transport` rather than being decided here, which
/// is what makes an account reached through Tor transfer through Tor: it is
/// the same transport the connection that carried this offer is using, and a
/// proxy that will not carry the transfer produces an error rather than a
/// direct connection.
///
/// Written to a `.part` file and renamed only once it is whole, so an
/// interrupted transfer never leaves something that looks like a finished
/// file. A part file is kept after a failure only where it holds something a
/// later resume could continue from.
#[allow(clippy::too_many_arguments)]
pub async fn receive(
    offer: &DccSend,
    transport: &crate::net::tor::Transport,
    dir: &Path,
    max_bytes: u64,
    max_rate: u64,
    // Whose offer this is (`sender_tag`), which names the part file.
    tag: &str,
    // What an earlier attempt left and the sender agreed to carry on from;
    // nothing for an ordinary transfer.
    resume: Option<Resume>,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_progress: impl FnMut(Progress),
) -> Result<PathBuf> {
    // Still refused here: this is the half that dials, and a passive offer
    // has nowhere to dial to. `receive_passive` is the one that answers it.
    if offer.passive() {
        bail!("this is a reverse (passive) offer, which is received by listening rather than by connecting");
    }
    if max_bytes > 0 && offer.size > max_bytes {
        bail!("offered file is {} bytes, over the {max_bytes} byte limit", offer.size);
    }

    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;

    let (target, claim, position) = place(dir, offer, tag, resume)?;
    // Checked before anything is opened, and again on the finished file.
    assert_inside(dir, &target)?;

    let result = stream_to(offer, transport, &claim.part, max_rate, position, cancel, &mut on_progress).await;
    finish(result, claim, &target, dir, cancel).await
}

/// Where a transfer is to be written: the part being continued, or a new one.
/// The last value is where to continue from.
fn place(dir: &Path, offer: &DccSend, tag: &str, resume: Option<Resume>) -> Result<(PathBuf, Claim, Option<u64>)> {
    Ok(match resume {
        // A resume already holds its part file; asking for a free name again
        // would answer with a fresh one beside it.
        Some(Resume { position, part }) => (dir.join(&offer.file_name), part, Some(position)),
        None => {
            let (target, claim) = reserve(dir, &offer.file_name, tag)?;
            (target, claim, None)
        }
    })
}

/// Puts a finished transfer in its place, or decides what to do with what
/// arrived before it stopped.
///
/// Shared by both directions of receiving, because the answer is the same
/// whichever end opened the socket.
async fn finish(
    result: Result<()>,
    // Held until the part file has its final name or is gone.
    claim: Claim,
    target: &Path,
    dir: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<PathBuf> {
    let part = claim.part.as_path();
    match result {
        Ok(()) => {
            // Marked before it has its name, so that it is never there without.
            crate::files::mark_from_network(part);
            let saved = move_into_place(part, target).with_context(|| format!("moving {} into place", part.display()))?;
            assert_inside(dir, &saved)?;
            Ok(saved)
        }
        Err(e) => {
            // What arrived is kept, where keeping it is worth something: a
            // part file is the only thing a later RESUME can continue from,
            // and throwing away most of a gigabyte because the sender hung up
            // is a worse answer than leaving a `.part` beside the folder.
            //
            // Not kept when it holds nothing, and not kept when the transfer
            // was cancelled here - somebody who said stop did not mean
            // "stop and keep it for later".
            let scrap = cancel.load(std::sync::atomic::Ordering::Relaxed)
                || tokio::fs::metadata(part).await.map(|m| m.len() == 0).unwrap_or(true);
            if scrap {
                let _ = tokio::fs::remove_file(part).await;
            } else {
                tracing::info!("dcc: keeping the part file to resume from");
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_to(
    offer: &DccSend,
    transport: &crate::net::tor::Transport,
    part: &Path,
    max_rate: u64,
    resume_from: Option<u64>,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: &mut impl FnMut(Progress),
) -> Result<()> {
    // No context added here: Transport::connect already names the address and
    // the route it tried, so wrapping it printed the address twice in one
    // sentence - which is what a failed transfer showed on the downloads
    // screen, in a line too long to fit because half of it was a repeat.
    let stream = transport.connect(&offer.addr.to_string(), offer.port, false).await?;
    stream_socket(stream, offer, part, max_rate, resume_from, cancel, on_progress).await
}

/// The half that moves bytes, once there is a socket to move them over.
///
/// Which side opened it is not this function's business: an ordinary transfer
/// dialled out, a passive one was dialled into, and from here they are the
/// same file arriving over the same kind of socket.
#[allow(clippy::too_many_arguments)]
async fn stream_socket<S>(
    mut stream: S,
    offer: &DccSend,
    part: &Path,
    max_rate: u64,
    resume_from: Option<u64>,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: &mut impl FnMut(Progress),
) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{

    // create_new unless resuming: if something is already under the name this
    // transfer was given, that is an error rather than two writers sharing a
    // file. A resume holds a part file of its own, and cuts it to the position
    // the sender will send from, so that what follows lands where it belongs.
    let mut file = match resume_from {
        Some(position) => open_to_continue(part, position)
            .await
            .with_context(|| format!("re-opening {} to continue it", part.display()))?,
        None => tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(part)
            .await
            .with_context(|| format!("creating {}", part.display()))?,
    };
    let resume_from = resume_from.unwrap_or(0);

    let moved = pump(&mut stream, &mut file, offer, max_rate, resume_from, cancel, on_progress).await;
    // Flushed however it ended: a write still on its way would otherwise land
    // after the next attempt had looked at the file.
    let flushed = file.flush().await.context("flushing to disk");
    let received = moved?;
    flushed?;
    if received < offer.size {
        bail!("connection ended after {received} of {} bytes", offer.size);
    }
    Ok(())
}

async fn open_to_continue(part: &Path, position: u64) -> Result<tokio::fs::File> {
    use tokio::io::AsyncSeekExt;
    let found = tokio::fs::symlink_metadata(part).await?;
    if !found.is_file() || found.len() < position {
        bail!("it is not the file the resume was agreed for");
    }
    let mut file = tokio::fs::OpenOptions::new().write(true).open(part).await?;
    file.set_len(position).await?;
    file.seek(std::io::SeekFrom::Start(position)).await?;
    Ok(file)
}

/// Copies from the sender to the file until the offered size has arrived or
/// they close, and says how far it got.
#[allow(clippy::too_many_arguments)]
async fn pump<S>(
    stream: &mut S,
    file: &mut tokio::fs::File,
    offer: &DccSend,
    max_rate: u64,
    resume_from: u64,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: &mut impl FnMut(Progress),
) -> Result<u64>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut limiter = RateLimiter::new(max_rate);
    let mut buf = vec![0u8; CHUNK];
    // Counts the whole file, not this attempt: the acknowledgements a sender
    // reads are absolute offsets, and a resumed transfer that counted from
    // zero would tell it the file had gone backwards.
    let mut received: u64 = resume_from;
    // Where the last progress report was taken from, which is what makes the
    // rate a measurement over an interval rather than a running average.
    let mut mark = (std::time::Instant::now(), resume_from);
    // Acknowledgements are advisory, and a sender that has stopped reading
    // them must not be written to again: on a socket the far end has closed,
    // writing provokes a reset, and a reset throws away whatever this side
    // had received but not yet read. That is a lost file, caused by being
    // polite about a byte count nobody was listening for.
    let mut acknowledge = true;

    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("cancelled");
        }
        let want = limiter.read_size();
        let n = stream.read(&mut buf[..want]).await.context("reading from the sender")?;
        if n == 0 {
            break;
        }
        received += n as u64;
        // The size was a claim; this is the check. A sender that keeps going
        // past what it offered is not going to be allowed to fill the disk.
        if received > offer.size {
            bail!("sender sent more than the {} bytes it offered", offer.size);
        }
        file.write_all(&buf[..n]).await.context("writing to disk")?;

        // The acknowledgement every DCC sender expects: how much has arrived
        // so far, big-endian.
        //
        // Four bytes for a file that fits in four bytes, eight for one that
        // does not. The field was 32 bits when DCC was written and a count
        // that wraps at 4 GiB tells a sender the file has gone backwards
        // mid-transfer - so the width is decided from the offered size,
        // before the first byte, and does not change underneath a sender
        // part way through.
        if acknowledge {
            let ack = acknowledgement(received, offer.size);
            if stream.write_all(&ack).await.is_err() {
                tracing::debug!("dcc: sender is not reading acknowledgements; not sending more");
                acknowledge = false;
            }
        }

        let since = mark.0.elapsed();
        if since >= PROGRESS_EVERY || received == offer.size {
            let moved = received - mark.1;
            let rate = if since.as_secs_f64() > 0.0 { (moved as f64 / since.as_secs_f64()) as u64 } else { 0 };
            mark = (std::time::Instant::now(), received);
            on_progress(Progress { received, rate });
        }

        // After the accounting, so a limited transfer still reports what it
        // moved before it waits.
        limiter.take(n as u64).await;

        // Done when what was offered has arrived, rather than when the sender
        // gets around to closing. Waiting for the close would hang against a
        // sender that politely waits for us first, and there is nothing left
        // to read in any case - anything more would be over the offer.
        if received == offer.size {
            break;
        }
    }

    Ok(received)
}

// --- offering a file -----------------------------------------------------

/// How long an offer waits for them to accept before giving up.
///
/// Long enough for somebody to be away from the keyboard when it arrives,
/// short enough that a socket is not left open all day for an offer nobody
/// saw.
const OFFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Sends somebody a file.
///
/// This is the half that listens, which is why it is the half with conditions
/// on it. We open a port, tell them where to find it, and they connect; there
/// is no way to do that without publishing an address, which is why it is
/// refused outright on a connection routed through a proxy. Sending from
/// behind one needs the reverse form of this, where the receiver listens and
/// we dial - and that is a different thing to build, not a flag to flip.
pub async fn offer_file(state: &AppState, account_id: &str, nick: &str, path: &str) -> Result<String> {
    if nick.trim().is_empty() {
        bail!("no one to send it to");
    }
    let transport = state.runtime.irc_transport(account_id).context("that connection is no longer up")?;
    if !matches!(transport, crate::net::tor::Transport::Direct) {
        bail!("this connection goes through a proxy, and sending a file means opening a port on it - which would give away the address the proxy is there to hide");
    }
    let sender = state.runtime.irc_sender(account_id).context("that connection is no longer up")?;

    let meta = tokio::fs::metadata(path).await.with_context(|| format!("reading {path}"))?;
    if !meta.is_file() {
        bail!("only a file can be sent");
    }
    let size = meta.len();
    if size == 0 {
        bail!("that file is empty");
    }
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(safe_file_name)
        .filter(|n| !n.is_empty())
        .context("that file has no usable name")?;

    // Port 0 asks the system for a free one, which is what every client does:
    // a fixed port would collide with the second transfer.
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0)).await.context("opening a port to send from")?;
    let port = listener.local_addr().context("reading the port")?.port();
    let advertise = advertised_address(state, account_id).await?;

    let transfer = crate::runtime::DccTransfer {
        id: format!("dcc-{}", crate::model::next_message_id()),
        account_id: account_id.to_string(),
        outgoing: true,
        from: nick.to_string(),
        file_name: name.clone(),
        raw_name: name.clone(),
        size,
        received: 0,
        rate: 0,
        state: crate::runtime::DccState::Offered,
        path: Some(path.to_string()),
        error: None,
        kind: crate::runtime::TransferKind::Dcc,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        offer: None,
        started_at: now_seconds(),
    };
    let Some(transfer) = state.runtime.add_dcc_offer(transfer) else {
        bail!("too many transfers are already going");
    };
    announce(state, &transfer);

    // A name with a space in it has to be quoted or the receiver reads the
    // rest of it as the address.
    let advertised_name = if name.contains(' ') { format!("\"{name}\"") } else { name.clone() };
    let ip_number = u32::from(advertise);
    let ctcp = format!("\u{1}DCC SEND {advertised_name} {ip_number} {port} {size}\u{1}");
    sender
        .send(irc::proto::Command::PRIVMSG(nick.to_string(), ctcp))
        .map_err(|e| anyhow!("telling {nick} about it: {e}"))?;
    tracing::info!("dcc: offering a file ({size} bytes) on {advertise}:{port}");

    let prefs_rate = state.dcc_prefs.get().max_rate;
    let id = transfer.id.clone();
    // The caller gets the id back so it can follow this transfer; the task
    // needs its own copy, since it outlives this function.
    let task_id = id.clone();
    let state = state.clone();
    let path = path.to_string();
    tokio::spawn(async move {
        let id = task_id;
        let cancel = state.runtime.dcc_transfer(&id).map(|t| t.cancel).unwrap_or_default();
        let accepted_state = state.clone();
        let accepted_id = id.clone();
        let progress_state = state.clone();
        let progress_id = id.clone();
        let result = serve_file(
            listener,
            &path,
            size,
            prefs_rate,
            &cancel,
            || {
                if let Some(t) =
                    accepted_state.runtime.update_dcc(&accepted_id, |t| t.state = crate::runtime::DccState::Sending)
                {
                    announce(&accepted_state, &t);
                }
            },
            |p| {
                if let Some(t) = progress_state.runtime.update_dcc(&progress_id, |t| {
                    t.received = p.received;
                    t.rate = p.rate;
                }) {
                    announce(&progress_state, &t);
                }
            },
        )
        .await;
        match result {
            Ok(()) => {
                if let Some(t) = state.runtime.update_dcc(&id, |t| {
                    t.state = crate::runtime::DccState::Done;
                    t.received = t.size;
                    t.rate = 0;
                }) {
                    announce(&state, &t);
                }
            }
            Err(e) => {
                // The chain names the person and the file; the root says what went wrong.
                tracing::warn!("dcc: sending failed: {}", e.root_cause());
                fail(&state, &id, &format!("{e:#}"));
            }
        }
    });

    Ok(id)
}

/// Waits for whoever the offer was made to, for as long as the offer stands.
///
/// Looks at the cancel flag as it waits. It used to look only once somebody
/// had connected, so cancelling an offer nobody had taken did nothing for the
/// three minutes the offer lasted, with the port open and the transfer shown
/// as still going.
async fn wait_for_taker(
    listener: &tokio::net::TcpListener,
    wait: std::time::Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("cancelled");
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            bail!("they did not accept it within {} seconds", wait.as_secs());
        }
        let slice = left.min(std::time::Duration::from_millis(250));
        match tokio::time::timeout(slice, listener.accept()).await {
            Err(_) => continue,
            Ok(Err(e)) => return Err(anyhow!("waiting for them to connect: {e}")),
            Ok(Ok(pair)) => return Ok(pair),
        }
    }
}

/// Waits for them to connect, then hands the file over.
///
/// Takes what to do about progress rather than the state to do it to, the same
/// way receiving does - which is also what lets the interesting half of this
/// be tested against a real socket without a running daemon around it.
async fn serve_file(
    listener: tokio::net::TcpListener,
    path: &str,
    size: u64,
    max_rate: u64,
    cancel: &std::sync::atomic::AtomicBool,
    on_accepted: impl FnOnce(),
    mut on_progress: impl FnMut(Progress),
) -> Result<()> {
    // The listener is dropped either way once this returns, so an offer that
    // nobody took does not leave a port open behind it.
    let (mut sock, _) = wait_for_taker(&listener, OFFER_TIMEOUT, cancel).await?;
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        bail!("cancelled");
    }
    tracing::info!("dcc: the other side is taking the file");
    on_accepted();

    let mut file = tokio::fs::File::open(path).await.with_context(|| format!("opening {path}"))?;
    // The same limit as receiving, and for a better reason: an upload at full
    // speed is what makes the rest of a home connection unusable, since the
    // line is the narrow way round.
    let mut limiter = RateLimiter::new(max_rate);
    let mut buf = vec![0u8; CHUNK];
    let mut sent: u64 = 0;
    let mut mark = (std::time::Instant::now(), 0u64);

    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("cancelled");
        }
        let want = limiter.read_size();
        let n = file.read(&mut buf[..want]).await.context("reading the file")?;
        if n == 0 {
            break;
        }
        sock.write_all(&buf[..n]).await.context("sending")?;
        sent += n as u64;

        let since = mark.0.elapsed();
        if since >= PROGRESS_EVERY || sent == size {
            let moved = sent - mark.1;
            let rate = if since.as_secs_f64() > 0.0 { (moved as f64 / since.as_secs_f64()) as u64 } else { 0 };
            mark = (std::time::Instant::now(), sent);
            on_progress(Progress { received: sent, rate });
        }
        limiter.take(n as u64).await;
    }

    // Their acknowledgements are not waited on. Every byte is already in the
    // kernel's hands, and a receiver that stops acknowledging - plenty ignore
    // them entirely - would otherwise hold this open until it timed out.
    sock.flush().await.context("finishing the send")?;
    if sent != size {
        bail!("only {sent} of {size} bytes went");
    }
    Ok(())
}

/// The address to tell them to connect to.
///
/// Whatever has been set by hand wins, because nothing else can be right
/// behind a router: the machine only knows its own side of it, and the address
/// worth publishing is the one the router answers on.
///
/// Otherwise it is the address this machine uses to reach the IRC server,
/// found by asking the system which one it would use rather than by sending
/// anything. That is right on a machine facing the internet directly and
/// wrong behind NAT, which is why the setting exists.
async fn advertised_address(state: &AppState, account_id: &str) -> Result<std::net::Ipv4Addr> {
    let prefs = state.dcc_prefs.get();
    if let Some(set) = prefs.advertised_ip.as_deref().filter(|s| !s.is_empty()) {
        return set
            .parse::<std::net::Ipv4Addr>()
            .with_context(|| format!("the address set for sending files, {set:?}, is not an IPv4 address"));
    }

    let config = state.accounts.get_irc(account_id).context("account not connected")?;
    let port = config.port.unwrap_or(if config.ssl { 6697 } else { 6667 });
    // A connected UDP socket picks a route and a source address without
    // sending a packet, which is the portable way to ask "which of my
    // addresses would reach that host".
    let probe = tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await.context("finding this machine's address")?;
    probe
        .connect((config.host.as_str(), port))
        .await
        .with_context(|| format!("finding the address that reaches {}", config.host))?;
    match probe.local_addr().context("reading this machine's address")?.ip() {
        std::net::IpAddr::V4(v4) => Ok(v4),
        std::net::IpAddr::V6(_) => bail!("this connection is IPv6, which the DCC address field cannot carry - set an address by hand in settings"),
    }
}

// --- wiring it to a connection -------------------------------------------

/// The route a transfer for this account must take.
///
/// Built from the same account config the IRC connection itself was built
/// from, which is the whole point: a server reached through a proxy has its
/// transfers reached through the same proxy, and there is no second setting
/// that could disagree with the first.
pub fn transport_for(config: &crate::accounts::IrcAccountConfig) -> crate::net::tor::Transport {
    let router = crate::net::route::router();
    if !router.routed(&config.account_id()) {
        return crate::net::tor::Transport::Direct;
    }
    // Whatever the connection itself went through; nowhere, rather than
    // directly, if that is somehow not up.
    let (host, port) = router.socks_now().unwrap_or_else(|| ("127.0.0.1".to_string(), 9));
    crate::net::tor::Transport::Socks { host, port }
}

/// Handles a DCC message that arrived on a connection.
///
/// Everything that ends in a refusal says so in the conversation it arrived
/// in. An offer that silently disappeared would be indistinguishable from one
/// that never came, and somebody waiting on a file they asked a bot for would
/// have nothing to go on.
pub async fn incoming(state: &AppState, account_id: &str, from: &str, buffer: &str, kind: &str, dcc: Dcc) {
    let offer = match dcc {
        // Not an offer: an answer to one already in flight. Nothing is said
        // in the conversation about it - the transfer itself reports what it
        // is doing, and a line for every step of a handshake would be noise.
        Dcc::Accept { port, position, token, .. } => {
            if !deliver_accept(&AcceptKey::new(account_id, from, port, token.as_deref()), position) {
                tracing::debug!("dcc: a DCC ACCEPT arrived for port {port}, which nothing is waiting on");
            }
            return;
        }
        Dcc::Unsupported(verb) => {
            note(state, account_id, buffer, kind, &format!("{from} offered a DCC {verb}, which moho does not do."));
            return;
        }
        Dcc::Send(offer) => offer,
    };

    let prefs = state.dcc_prefs.get();

    // A passive offer asks moho to listen, which means publishing an address.
    // On a direct connection that address is already how the server sees this
    // machine and the offer can be taken. Through a proxy it is the one thing
    // the proxy exists to hide, so it is refused there and only there - which
    // is the same rule sending a file follows.
    if offer.passive() {
        let direct = matches!(state.runtime.irc_transport(account_id), Some(crate::net::tor::Transport::Direct));
        if !direct {
            note(
                state,
                account_id,
                buffer,
                kind,
                &format!(
                    "{from} offered \"{}\" as a reverse (passive) transfer, which means moho would have to publish this machine's address - and this connection goes through a proxy that exists to hide it. Ask them to send it the ordinary way.",
                    offer.raw_name
                ),
            );
            return;
        }
        if offer.token.is_none() {
            note(
                state,
                account_id,
                buffer,
                kind,
                &format!("{from} offered \"{}\" on port 0 with no token, which is not an offer anything can answer.", offer.raw_name),
            );
            return;
        }
    }
    if prefs.max_bytes > 0 && offer.size > prefs.max_bytes {
        note(
            state,
            account_id,
            buffer,
            kind,
            &format!(
                "{from} offered \"{}\" at {}, over the {} limit in settings.",
                offer.raw_name,
                human_size(offer.size),
                human_size(prefs.max_bytes)
            ),
        );
        return;
    }
    if state.runtime.dcc_active_count() >= prefs.max_transfers {
        note(
            state,
            account_id,
            buffer,
            kind,
            &format!(
                "{from} offered \"{}\", but {} transfers are already going.",
                offer.raw_name, prefs.max_transfers
            ),
        );
        return;
    }

    let transfer = crate::runtime::DccTransfer {
        id: format!("dcc-{}", crate::model::next_message_id()),
        account_id: account_id.to_string(),
        from: from.to_string(),
        file_name: offer.file_name.clone(),
        raw_name: offer.raw_name.clone(),
        size: offer.size,
        outgoing: false,
        received: 0,
        rate: 0,
        state: crate::runtime::DccState::Offered,
        path: None,
        error: None,
        kind: crate::runtime::TransferKind::Dcc,
        cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        offer: Some(offer),
        started_at: now_seconds(),
    };
    let Some(transfer) = state.runtime.add_dcc_offer(transfer) else {
        note(state, account_id, buffer, kind, &format!("{from} is offering more files than moho will queue up."));
        return;
    };

    announce(state, &transfer);

    if prefs.auto_accept {
        tracing::info!("dcc: accepting an offered file automatically");
        accept(state, &transfer.id);
    }
}

/// Starts receiving an offer that has been accepted.
///
/// Spawned rather than awaited: a transfer runs for as long as it runs, and
/// the message loop that accepted it has other messages to read.
pub fn accept(state: &AppState, id: &str) {
    let Some(transfer) = state.runtime.dcc_transfer(id) else { return };
    if transfer.state != crate::runtime::DccState::Offered {
        return;
    }
    let Some(offer) = transfer.offer.clone() else {
        fail(state, id, "the offer is no longer available");
        return;
    };
    // The route the connection that carried this offer is actually using.
    // Absent means that connection has gone, and a transfer belonging to a
    // connection that no longer exists should not quietly start on a new one.
    let Some(transport) = state.runtime.irc_transport(&transfer.account_id) else {
        fail(state, id, "that connection is no longer up");
        return;
    };
    let prefs = state.dcc_prefs.get();
    let dir = prefs.download_dir();
    let state = state.clone();
    let id = id.to_string();

    tokio::spawn(async move {
        if let Some(t) = state.runtime.update_dcc(&id, |t| t.state = crate::runtime::DccState::Receiving) {
            announce(&state, &t);
        }
        tracing::info!("dcc: receiving a file over {}", transport.describe());

        // Where a previous attempt at this exact file got to, and whether
        // the sender will carry on from there. Both answers can be no, and
        // the transfer starts from nothing when they are.
        let tag = sender_tag(&transfer.account_id, &transfer.from, offer.size);
        let resume = negotiate_resume(&state, &transfer.account_id, &transfer.from, &offer, &dir, &tag).await;
        if let Some(from) = resume.as_ref().map(|r| r.position).filter(|p| *p > 0) {
            tracing::info!("dcc: the sender agreed to continue from {}", human_size(from));
            if let Some(t) = state.runtime.update_dcc(&id, |t| t.received = from) {
                announce(&state, &t);
            }
        }

        let cancel = state.runtime.dcc_transfer(&id).map(|t| t.cancel).unwrap_or_default();
        let progress_state = state.clone();
        let progress_id = id.clone();
        let report = |p: Progress| {
            if let Some(t) = progress_state.runtime.update_dcc(&progress_id, |t| {
                t.received = p.received;
                t.rate = p.rate;
            }) {
                announce(&progress_state, &t);
            }
        };
        // Which side opens the socket is the only difference between these,
        // and it is decided by the offer rather than by anything here.
        let result = if offer.passive() {
            receive_passive(
                &state,
                &transfer.account_id,
                &transfer.from,
                &offer,
                &dir,
                prefs.max_bytes,
                prefs.max_rate,
                &tag,
                resume,
                &cancel,
                report,
            )
            .await
        } else {
            receive(&offer, &transport, &dir, prefs.max_bytes, prefs.max_rate, &tag, resume, &cancel, report)
                .await
        };

        match result {
            Ok(path) => {
                tracing::info!("dcc: a file was saved");
                stop_chasing(&part_path(&dir.join(&offer.file_name), &tag));
                if let Some(t) = state.runtime.update_dcc(&id, |t| {
                    t.state = crate::runtime::DccState::Done;
                    t.received = t.size;
                    t.rate = 0;
                    t.path = Some(path.display().to_string());
                }) {
                    announce(&state, &t);
                }
            }
            Err(e) => {
                tracing::warn!("dcc: receiving failed: {}", e.root_cause());
                fail(&state, &id, &format!("{e:#}"));
                // Asked for again, if asking again is likely to help. See
                // `ask_again` for the four things that have to be true.
                ask_again(&state, &transfer.account_id, &transfer.from, &offer, &dir, &tag).await;
            }
        }
        // The address and port are of no further use, and a settled transfer
        // should not still be carrying somewhere to connect to.
        state.runtime.update_dcc(&id, |t| t.offer = None);
    });
}

/// Asks a bot for the same file again, so a transfer that stopped short can
/// pick up where it left off.
///
/// The case this is for: a sender that cuts every transfer off after a fixed
/// time. Four minutes of a five-minute file is not a failure anybody can do
/// anything about by hand except ask again, and again, watching. So moho
/// asks - and the RESUME it already does means each answer continues rather
/// than starting over.
///
/// Four things have to be true, and each is a way this stops rather than
/// loops:
///
/// - the setting is on;
/// - something was kept, so there is a partial worth continuing and the
///   transfer was neither cancelled nor empty;
/// - somebody typed a request to this bot that can be typed again - moho
///   does not invent pack numbers;
/// - the last attempt brought more of the file than the one before it.
///
/// The last is the real brake. A bot that hangs up in the same place every
/// time, or has stopped answering, gets asked twice and then left alone.
async fn ask_again(state: &AppState, account_id: &str, from: &str, offer: &DccSend, dir: &Path, tag: &str) {
    if !state.dcc_prefs.get().auto_resume {
        return;
    }
    let part = part_path(&dir.join(&offer.file_name), tag);
    let Ok(meta) = tokio::fs::metadata(&part).await else { return };
    let have = meta.len();
    if have == 0 || have >= offer.size {
        stop_chasing(&part);
        return;
    }
    let Some(request) = remembered_request(account_id, from) else {
        tracing::debug!("dcc: nothing to re-send to {from}; leaving \"{}\" where it stopped", offer.file_name);
        return;
    };
    if !should_ask_again(&part, have) {
        tracing::info!("dcc: not asking for the file again - the last attempt brought nothing more, or it has been asked enough");
        return;
    }

    // A pause before asking, because the bot has just hung up and a request
    // arriving in the same breath is the kind of thing that gets a client
    // ignored.
    tokio::time::sleep(RETRY_AFTER).await;
    let Some(sender) = state.runtime.irc_sender(account_id) else { return };
    if sender.send(irc::proto::Command::PRIVMSG(from.to_string(), request.clone())).is_err() {
        return;
    }
    tracing::info!("dcc: asking again for a file ({} of {} so far)", human_size(have), human_size(offer.size));
}

/// How long to hold a passive listener open waiting to be dialled.
///
/// Generous: the sender has to read our reply off the server and come back,
/// and a bot working through a queue may take its time. Not unbounded,
/// because an offer nobody ever connects to would otherwise hold a port and
/// a transfer slot for ever.
const PASSIVE_WAIT: std::time::Duration = std::time::Duration::from_secs(180);

/// Receives a passive (reverse) offer: we listen, they dial.
///
/// The shape is the ordinary one turned around. A sender that cannot accept a
/// connection - behind NAT, or a firewall, which is most bots that offer this -
/// sends port 0 and a token, and asks us to publish somewhere to connect
/// to. We open a port, answer with the same token so they can match it to the
/// offer they made, and then wait.
///
/// The token is echoed back untouched and never parsed. It is the sender's
/// own bookkeeping, and the one rule is that it comes back exactly as it went
/// out.
#[allow(clippy::too_many_arguments)]
async fn receive_passive(
    state: &AppState,
    account_id: &str,
    from: &str,
    offer: &DccSend,
    dir: &Path,
    max_bytes: u64,
    max_rate: u64,
    tag: &str,
    resume: Option<Resume>,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_progress: impl FnMut(Progress),
) -> Result<PathBuf> {
    if max_bytes > 0 && offer.size > max_bytes {
        bail!("offered file is {} bytes, over the {max_bytes} byte limit", offer.size);
    }
    let token = offer.token.clone().context("a passive offer with no token is one nothing could answer")?;
    let sender = state.runtime.irc_sender(account_id).context("that connection is no longer up")?;

    tokio::fs::create_dir_all(dir).await.with_context(|| format!("creating {}", dir.display()))?;
    let (target, claim, position) = place(dir, offer, tag, resume)?;
    assert_inside(dir, &target)?;

    // Bound before anything is published, because the reply has to carry the
    // port and there is no port until something is listening on it.
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 0)).await.context("opening a port to receive on")?;
    let port = listener.local_addr().context("reading the port")?.port();
    let advertise = advertised_address(state, account_id).await?;

    let advertised_name =
        if offer.file_name.contains(' ') { format!("\"{}\"", offer.file_name) } else { offer.file_name.clone() };
    let reply = format!(
        "\u{1}DCC SEND {advertised_name} {} {port} {} {token}\u{1}",
        u32::from(advertise),
        offer.size
    );
    sender
        .send(irc::proto::Command::PRIVMSG(from.to_string(), reply))
        .map_err(|e| anyhow!("answering {from}'s passive offer: {e}"))?;
    tracing::info!("dcc: listening on {advertise}:{port} for a file to be sent");

    let accepted = tokio::time::timeout(PASSIVE_WAIT, listener.accept()).await;
    let (stream, peer) = match accepted {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => bail!("waiting for {from} to connect: {e}"),
        Err(_) => bail!("{from} never connected to the port moho opened for them"),
    };
    // Only that the sender is who the offer said, which is all the protocol
    // gives us to check: the address was in the offer, and a connection from
    // anywhere else is somebody who read the reply off the channel.
    if peer.ip() != offer.addr {
        bail!("something at {} connected instead of {}", peer.ip(), offer.addr);
    }

    let result = stream_socket(stream, offer, &claim.part, max_rate, position, cancel, &mut on_progress).await;
    finish(result, claim, &target, dir, cancel).await
}

/// Asks the sender to carry on from where a previous attempt stopped.
///
/// Answers with nothing for every case that cannot resume - which is most of
/// them, and none of which is an error:
///
/// - this sender has left nothing half-finished under that name and size on
///   this account (`sender_tag`), or another transfer is writing it now;
/// - the sender never answered, which is how a client that does not do
///   RESUME declines: the protocol has no "no".
///
/// Appending the wrong 400 MB to the right file produces something of exactly
/// the right length and entirely corrupt, which nothing downstream would
/// catch: hence a part file that only its own sender can continue.
async fn negotiate_resume(
    state: &AppState,
    account_id: &str,
    from: &str,
    offer: &DccSend,
    dir: &Path,
    tag: &str,
) -> Option<Resume> {
    let (claim, have) = resumable(dir, offer, tag)?;
    let sender = state.runtime.irc_sender(account_id)?;

    let key = AcceptKey::new(account_id, from, offer.port, offer.token.as_deref());
    let waiting = park_for_accept(&key)?;
    let ask = resume_request(offer, have);
    if sender.send(irc::proto::Command::PRIVMSG(from.to_string(), ask)).is_err() {
        stop_waiting(&key);
        return None;
    }
    tracing::info!("dcc: asking the sender to continue from {have} of {}", offer.size);

    match tokio::time::timeout(ACCEPT_WAIT, waiting).await {
        Ok(Ok(position)) if position <= have => Some(Resume { position, part: claim }),
        // A sender answering with an offset past what we hold would have us
        // write a hole into the middle of the file.
        Ok(Ok(position)) => {
            tracing::warn!("dcc: the sender wants to start at {position}, past the {have} bytes held; starting over");
            None
        }
        Ok(Err(_)) => None,
        Err(_) => {
            stop_waiting(&key);
            tracing::info!("dcc: the sender did not answer the resume; starting over");
            None
        }
    }
}

/// The part file this offer could continue, claimed, and how much it holds.
fn resumable(dir: &Path, offer: &DccSend, tag: &str) -> Option<(Claim, u64)> {
    let claim = Claim::take(part_path(&dir.join(&offer.file_name), tag))?;
    let found = claim.part.symlink_metadata().ok()?;
    let worth_it = found.is_file() && found.len() > 0 && found.len() < offer.size;
    worth_it.then_some((claim, found.len()))
}

/// `DCC RESUME <name> <port> <position>`, with the offer's token after it when
/// the port is 0 (as irssi's `dcc-resume.c` writes it).
///
/// Quoted, because the name may contain spaces and the sender has to match it
/// against its own record of what it offered.
fn resume_request(offer: &DccSend, have: u64) -> String {
    let token = offer.token.as_ref().filter(|_| offer.port == 0).map(|t| format!(" {t}")).unwrap_or_default();
    format!("\u{1}DCC RESUME \"{}\" {} {have}{token}\u{1}", offer.file_name, offer.port)
}

/// Turns an offer down, or stops one already running.
pub fn cancel(state: &AppState, id: &str, why: &str) {
    let Some(transfer) = state.runtime.dcc_transfer(id) else { return };
    transfer.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    if transfer.kind == crate::runtime::TransferKind::Export {
        return crate::export::cancelled(state, id);
    }
    // A transfer already running ends through its own error path, which is
    // what removes the part file; only an unanswered offer is closed here.
    if transfer.state == crate::runtime::DccState::Offered {
        if let Some(t) = state.runtime.update_dcc(id, |t| {
            t.state = crate::runtime::DccState::Declined;
            t.error = Some(why.to_string());
            t.offer = None;
        }) {
            announce(state, &t);
        }
    }
}

fn fail(state: &AppState, id: &str, why: &str) {
    if let Some(t) = state.runtime.update_dcc(id, |t| {
        t.state = crate::runtime::DccState::Failed;
        t.error = Some(why.to_string());
        t.rate = 0;
    }) {
        announce(state, &t);
    }
}

/// Tells every window what a transfer looks like now, and writes it down.
///
/// The same call for both because they answer the same question - what this
/// transfer looks like - and separating them is how a list ends up disagreeing
/// with itself over a restart. Written on every step rather than only at the
/// end, so a transfer interrupted by the daemon stopping is still in the list
/// afterwards saying what happened, rather than having never existed.
pub fn announce(state: &AppState, t: &crate::runtime::DccTransfer) {
    if let Err(e) = state.store.record_transfer(&crate::store::TransferRow {
        id: t.id.clone(),
        account_id: t.account_id.clone(),
        outgoing: t.outgoing,
        peer: t.from.clone(),
        file_name: t.file_name.clone(),
        raw_name: t.raw_name.clone(),
        size: t.size,
        received: t.received,
        state: t.state.as_str().to_string(),
        path: t.path.clone(),
        error: t.error.clone(),
        ts: t.started_at,
        kind: t.kind.as_str().to_string(),
    }) {
        tracing::debug!("dcc: remembering a transfer: {e}");
    }
    state.events.emit("dccTransfer", transfer_json(t));
}

/// Brings back what was going on before the daemon stopped.
///
/// Anything that was still moving is recorded as failed rather than restored:
/// its socket died with the process, and a row claiming to be in progress
/// would sit at whatever fraction it reached forever, with a cancel button
/// that does nothing.
pub fn restore_transfers(state: &AppState) {
    let rows = match state.store.recent_transfers(crate::runtime::DCC_KEEP as i64) {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("dcc: reading past transfers: {e}");
            return;
        }
    };
    let mut restored = 0usize;
    for row in rows {
        let interrupted = matches!(row.state.as_str(), "offered" | "receiving" | "sending");
        state.runtime.push_dcc_transfer(crate::runtime::DccTransfer {
            id: row.id,
            account_id: row.account_id,
            outgoing: row.outgoing,
            from: row.peer,
            file_name: row.file_name,
            raw_name: row.raw_name,
            size: row.size,
            received: row.received,
            rate: 0,
            state: if interrupted { crate::runtime::DccState::Failed } else { crate::runtime::DccState::from_str(&row.state) },
            path: row.path,
            error: if interrupted { Some("interrupted when moho was last closed".to_string()) } else { row.error },
            kind: crate::runtime::TransferKind::from_str(&row.kind),
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            offer: None,
            started_at: row.ts,
        });
        restored += 1;
    }
    if restored > 0 {
        tracing::info!("dcc: {restored} past transfer(s) remembered");
    }
}

pub fn transfer_json(t: &crate::runtime::DccTransfer) -> serde_json::Value {
    serde_json::json!({
        "id": t.id,
        "accountId": t.account_id,
        "outgoing": t.outgoing,
        "from": t.from,
        "fileName": t.file_name,
        "rawName": t.raw_name,
        "size": t.size,
        "received": t.received,
        "rate": t.rate,
        "state": t.state.as_str(),
        "kind": t.kind.as_str(),
        "path": t.path,
        "error": t.error,
        "startedAt": t.started_at,
    })
}

/// Which settled transfers a clearing of the history takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forget {
    /// The ones named, and nothing else.
    Named,
    /// What failed or was turned down: the rows that are only noise once read.
    Failed,
    /// What arrived, or was sent.
    Finished,
    /// What arrived and is no longer where it was put - moved, renamed or deleted since.
    Missing,
    /// Everything that is over.
    All,
}

impl Forget {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "failed" => Some(Self::Failed),
            "finished" => Some(Self::Finished),
            "missing" => Some(Self::Missing),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// Whether one settled transfer is among those being cleared.
///
/// `older_than` narrows any of them to what started before that moment, so "failed, and more than a week old" is one
/// request. `exists` is asked only for `Missing`, and only of a transfer that says where it landed.
pub fn forgets(which: Forget, ids: &[String], older_than: Option<i64>, t: &crate::runtime::DccTransfer, exists: impl Fn(&str) -> bool) -> bool {
    use crate::runtime::DccState;
    if older_than.is_some_and(|before| t.started_at >= before) {
        return false;
    }
    match which {
        Forget::Named => ids.contains(&t.id),
        Forget::Failed => matches!(t.state, DccState::Failed | DccState::Declined),
        Forget::Finished => t.state == DccState::Done,
        Forget::Missing => t.state == DccState::Done && !t.outgoing && t.path.as_deref().is_some_and(|p| !exists(p)),
        Forget::All => true,
    }
}

/// Clears transfers from the history, in memory and on disk, and tells every window which went.
///
/// The files themselves are left exactly where they are: this forgets that a transfer happened, and deletes nothing
/// anybody downloaded.
pub fn forget(state: &AppState, which: Forget, ids: &[String], older_than: Option<i64>) -> Vec<String> {
    let gone = state.runtime.forget_dcc(|t| forgets(which, ids, older_than, t, |p| std::path::Path::new(p).exists()));
    if gone.is_empty() {
        return gone;
    }
    if let Err(e) = state.store.forget_transfers(&gone) {
        tracing::warn!("dcc: forgetting transfers: {e}");
    }
    state.events.emit("transfersForgotten", serde_json::json!({ "ids": gone }));
    gone
}

/// A line in the conversation the offer arrived in.
fn note(state: &AppState, account_id: &str, buffer: &str, kind: &str, text: &str) {
    state.runtime.record_message(
        state,
        account_id,
        buffer,
        kind,
        "",
        text,
        false,
        "system",
        None,
        None,
        false,
        None,
        Vec::new(),
        Vec::new(),
        None,
    );
}

pub fn now_seconds() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

/// Sizes as a person reads them.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    /// The whole point of the module, so it gets the widest table.
    #[test]
    fn a_name_can_never_carry_a_directory() {
        for raw in [
            "../../etc/passwd",
            "..\\..\\Windows\\System32\\drivers\\etc\\hosts",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "C:evil.txt",
            "....//....//evil",
            "dir/sub/file.txt",
        ] {
            let safe = safe_file_name(raw);
            assert!(!safe.contains('/'), "{raw:?} -> {safe:?}");
            assert!(!safe.contains('\\'), "{raw:?} -> {safe:?}");
            assert!(!safe.contains(':'), "{raw:?} -> {safe:?}");
            assert_ne!(safe, "..", "{raw:?}");
            assert_ne!(safe, ".", "{raw:?}");
            assert!(!safe.is_empty(), "{raw:?}");
        }
    }

    #[test]
    fn the_ordinary_case_is_left_alone() {
        assert_eq!(safe_file_name("Some.Show.S01E01.mkv"), "Some.Show.S01E01.mkv");
        assert_eq!(safe_file_name("a file with spaces.txt"), "a file with spaces.txt");
        // Not everyone names files in English.
        assert_eq!(safe_file_name("日本語のファイル.zip"), "日本語のファイル.zip");
    }

    #[test]
    fn nothing_is_hidden_and_nothing_trails() {
        assert_eq!(safe_file_name(".bashrc"), "bashrc");
        assert_eq!(safe_file_name("..."), "download");
        // Windows drops these itself, so they are dropped here where it can
        // still be seen happening.
        assert_eq!(safe_file_name("evil.exe."), "evil.exe");
        assert_eq!(safe_file_name("evil.exe "), "evil.exe");
        assert_eq!(safe_file_name("report.txt   "), "report.txt");
    }

    #[test]
    fn windows_devices_are_not_openable_by_accident() {
        // Reserved with any extension, which is the part that surprises people.
        for raw in ["CON", "con.txt", "NUL", "COM1", "com9.log", "LPT1.tar.gz", "AUX", "PRN"] {
            let safe = safe_file_name(raw);
            let stem = safe.split('.').next().unwrap();
            assert!(
                !crate::files::is_device(stem),
                "{raw:?} -> {safe:?} still names a device"
            );
        }
        // A name that merely starts with one is fine and must not be mangled.
        assert_eq!(safe_file_name("console.log"), "console.log");
        assert_eq!(safe_file_name("com10.txt"), "com10.txt");
    }

    #[test]
    fn control_characters_cannot_reach_a_terminal_or_a_filesystem() {
        let safe = safe_file_name("evil\u{0}\u{1b}[2Jname\n.txt");
        assert!(!safe.chars().any(|c| (c as u32) < 0x20), "{safe:?}");
        assert!(!safe.contains('\u{0}'), "{safe:?}");
    }

    #[test]
    fn an_absurd_name_is_shortened_but_still_says_what_it_is() {
        let raw = format!("{}.mkv", "a".repeat(500));
        let safe = safe_file_name(&raw);
        assert!(safe.chars().count() <= MAX_NAME_CHARS, "{}", safe.chars().count());
        assert!(safe.ends_with(".mkv"), "{safe:?}");
    }

    #[test]
    fn a_long_name_without_an_extension_is_still_shortened() {
        let safe = safe_file_name(&"b".repeat(400));
        assert!(safe.chars().count() <= MAX_NAME_CHARS);
    }

    #[test]
    fn shortening_does_not_split_a_character_in_half() {
        // Multi-byte throughout, so a byte-wise truncation would panic.
        let safe = safe_file_name(&"é".repeat(400));
        assert!(safe.chars().count() <= MAX_NAME_CHARS);
    }

    #[test]
    fn nothing_ever_comes_back_empty() {
        for raw in ["", "   ", "...", "/", "\\", "//", ".", ".."] {
            assert!(!safe_file_name(raw).is_empty(), "{raw:?}");
        }
    }
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// A sender that hands over exactly these bytes and then closes.
    ///
    /// Receiving never listens - that is the sending half's job - so testing
    /// it needs something that does.
    async fn serve(bytes: Vec<u8>) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock.write_all(&bytes).await;
                // Closes the write half so the receiver sees the end of the
                // data, while the read half stays open to absorb
                // acknowledgements until the receiver goes away. Dropping the
                // socket outright instead resets the connection and discards
                // whatever the receiver had not yet read, which is a real way
                // to lose a file and is how this test first failed.
                let _ = sock.shutdown().await;
                let mut sink = [0u8; 64];
                while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
            }
        });
        port
    }

    fn offer_of(port: u16, name: &str, size: u64) -> DccSend {
        DccSend {
            raw_name: name.to_string(),
            file_name: safe_file_name(name),
            addr: "127.0.0.1".parse().unwrap(),
            port,
            size,
            token: None,
        }
    }

    const TAG: &str = "0123456789ab";

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nobilis-dcc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn run(dir: &Path, offer: &DccSend, max: u64) -> Result<PathBuf> {
        let cancel = AtomicBool::new(false);
        receive(offer, &crate::net::tor::Transport::Direct, dir, max, 0, TAG, None, &cancel, |_| {}).await
    }

    #[tokio::test]
    async fn a_whole_file_arrives_and_is_renamed_into_place() {
        let dir = temp_dir("whole");
        let body = vec![7u8; 200_000];
        let port = serve(body.clone()).await;
        let path = run(&dir, &offer_of(port, "thing.bin", body.len() as u64), 0).await.expect("should arrive");

        assert_eq!(path, dir.join("thing.bin"));
        assert_eq!(std::fs::read(&path).unwrap(), body);
        // Nothing half-finished is left beside it.
        assert!(!part_path(&path, TAG).exists(), "the part file should be gone");
    }

    #[tokio::test]
    async fn a_sender_that_overruns_its_offer_is_cut_off() {
        let dir = temp_dir("overrun");
        // Offers 10 bytes, sends 100_000. The size was a claim; this is what
        // stops the claim being the limit.
        let port = serve(vec![1u8; 100_000]).await;
        let err = run(&dir, &offer_of(port, "liar.bin", 10), 0).await.unwrap_err();

        assert!(format!("{err:#}").contains("more than"), "{err:#}");
        assert!(!dir.join("liar.bin").exists(), "nothing should have been kept");
        assert!(!part_path(&dir.join("liar.bin"), TAG).exists(), "no part file should survive");
    }

    #[tokio::test]
    async fn a_transfer_that_stops_early_keeps_what_it_got() {
        let dir = temp_dir("short");
        let port = serve(vec![2u8; 50]).await;
        let err = run(&dir, &offer_of(port, "short.bin", 5_000), 0).await.unwrap_err();

        assert!(format!("{err:#}").contains("ended after"), "{err:#}");
        // Still not left looking whole - that half has not changed.
        assert!(!dir.join("short.bin").exists(), "a partial file must not wear the final name");
        // But kept, because it is the only thing a later RESUME can continue
        // from, and a sender hanging up two thirds of the way through a large
        // file is the ordinary case rather than the strange one.
        let part = part_path(&dir.join("short.bin"), TAG);
        assert!(part.exists(), "the part file should be kept to resume from");
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 50);
    }

    #[tokio::test]
    async fn a_cancelled_transfer_keeps_nothing() {
        // Somebody who pressed stop did not mean "stop and keep it for
        // later", so this is the one failure that still cleans up.
        let dir = temp_dir("cancelled");
        let port = serve(vec![3u8; 100_000]).await;
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let offer = offer_of(port, "stopped.bin", 100_000);
        let err = receive(&offer, &crate::net::tor::Transport::Direct, &dir, 0, 0, TAG, None, &cancel, |_| {})
            .await
            .unwrap_err();

        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(!part_path(&dir.join("stopped.bin"), TAG).exists(), "a cancelled transfer leaves nothing");
    }

    #[tokio::test]
    async fn a_resumed_transfer_appends_rather_than_starting_over() {
        let dir = temp_dir("resume");
        std::fs::create_dir_all(&dir).unwrap();
        let part = part_path(&dir.join("half.bin"), TAG);
        std::fs::write(&part, vec![7u8; 40]).unwrap();

        // The sender picks up at 40, so it sends only the remaining 60.
        let port = serve(vec![9u8; 60]).await;
        let offer = offer_of(port, "half.bin", 100);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let resume = Resume { position: 40, part: Claim::take(part).unwrap() };
        let got = receive(&offer, &crate::net::tor::Transport::Direct, &dir, 0, 0, TAG, Some(resume), &cancel, |_| {})
            .await
            .expect("the transfer should complete");

        let whole = std::fs::read(&got).unwrap();
        assert_eq!(whole.len(), 100, "the two halves should make one file");
        assert_eq!(&whole[..40], &[7u8; 40], "what was already there is untouched");
        assert_eq!(&whole[40..], &[9u8; 60], "the rest is appended after it");
    }

    #[tokio::test]
    async fn too_big_is_refused_without_connecting() {
        let dir = temp_dir("toobig");
        // Port 1 would refuse the connection, so reaching the size check is
        // the only way this can pass.
        let err = run(&dir, &offer_of(1, "huge.bin", 10_000), 1_000).await.unwrap_err();
        assert!(format!("{err:#}").contains("over the"), "{err:#}");
    }

    #[test]
    fn an_acknowledgement_is_as_wide_as_the_file_needs() {
        // The ordinary case, and the one every sender since 1994 expects.
        assert_eq!(acknowledgement(1024, 5_000), 1024u32.to_be_bytes().to_vec());
        // Right on the boundary: still four bytes, because the count can
        // still be said in four.
        assert_eq!(acknowledgement(7, u64::from(u32::MAX)), 7u32.to_be_bytes().to_vec());

        // One byte past it, and the width changes for the whole transfer -
        // including while the count is still small, which is the point. A
        // sender reading eight bytes must get eight from the first ack, not
        // from whenever the file happens to pass 4 GiB.
        let big = u64::from(u32::MAX) + 1;
        assert_eq!(acknowledgement(7, big), 7u64.to_be_bytes().to_vec());
        assert_eq!(acknowledgement(big, big).len(), 8);

        // What the old code did to a count past 4 GiB: wrapped to zero, and
        // told the sender the file had gone backwards.
        assert_eq!(big as u32, 0);
        assert_ne!(acknowledgement(big, big), 0u32.to_be_bytes().to_vec());
    }

    #[test]
    fn a_passive_offer_is_recognised_by_either_half() {
        // Port 0 with a token is the ordinary shape.
        let passive = DccSend {
            raw_name: "f.bin".into(),
            file_name: "f.bin".into(),
            addr: "198.51.100.7".parse().unwrap(),
            port: 0,
            size: 10,
            token: Some("12345".into()),
        };
        assert!(passive.passive());
        // A token with a real port is still passive - some senders do this,
        // and answering it as an ordinary offer would dial a port that is
        // not listening.
        assert!(DccSend { port: 5000, ..passive.clone() }.passive());
        // Neither is an ordinary offer.
        assert!(!DccSend { port: 5000, token: None, ..passive }.passive());
    }

    #[tokio::test]
    async fn a_reverse_offer_is_refused() {
        let dir = temp_dir("passive");
        let mut offer = offer_of(0, "f.bin", 10);
        offer.token = Some("123".into());
        let err = run(&dir, &offer, 0).await.unwrap_err();
        assert!(format!("{err:#}").contains("reverse"), "{err:#}");
    }

    /// The sending half, driven directly: offer_file needs a live IRC
    /// connection to announce itself over, but what it announces is only
    /// useful if this part works.
    #[tokio::test]
    async fn a_file_goes_out_whole_to_whoever_connects() {
        let dir = temp_dir("serve");
        let path = dir.join("outgoing.bin");
        let body: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&path, &body).unwrap();

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // The receiving side, which is what a real client would be.
        let got = tokio::spawn(async move {
            let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = sock.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        });

        let cancel = AtomicBool::new(false);
        serve_file(listener, path.to_str().unwrap(), body.len() as u64, 0, &cancel, || {}, |_| {})
            .await
            .expect("should send");

        assert_eq!(got.await.unwrap(), body, "what arrived is not what was sent");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_offer_nobody_takes_gives_up_rather_than_waiting_forever() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let cancel = AtomicBool::new(false);
        let began = std::time::Instant::now();
        let err = wait_for_taker(&listener, std::time::Duration::from_millis(300), &cancel).await.unwrap_err();
        assert!(format!("{err:#}").contains("did not accept"), "{err:#}");
        assert!(began.elapsed() < std::time::Duration::from_secs(3), "it waited {:?}", began.elapsed());
    }

    #[tokio::test]
    async fn cancelling_an_offer_nobody_has_taken_ends_it_at_once() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let began = std::time::Instant::now();
        // An hour's patience, so only the cancel can be what ends it.
        let err = wait_for_taker(&listener, std::time::Duration::from_secs(3600), &cancel).await.unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(began.elapsed() < std::time::Duration::from_secs(3), "it waited {:?}", began.elapsed());
    }

    #[tokio::test]
    async fn someone_who_connects_is_the_one_taken() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
        });
        let cancel = AtomicBool::new(false);
        let (_, peer) = wait_for_taker(&listener, std::time::Duration::from_secs(5), &cancel).await.expect("should accept");
        assert!(peer.ip().is_loopback());
    }

    #[tokio::test]
    async fn a_rate_limit_actually_slows_it_down() {
        let dir = temp_dir("rate");
        // 40KB at 20KB/s is about two seconds; unlimited it is instant over
        // loopback. Asserting only the floor, because a machine under load
        // can always be slower and a test that fails for that is worthless.
        let body = vec![4u8; 40 * 1024];
        let port = serve(body.clone()).await;
        let cancel = AtomicBool::new(false);

        let began = std::time::Instant::now();
        let offer = offer_of(port, "slow.bin", body.len() as u64);
        receive(&offer, &crate::net::tor::Transport::Direct, &dir, 0, 20 * 1024, TAG, None, &cancel, |_| {})
            .await
            .expect("should still arrive");
        let took = began.elapsed();

        assert!(took >= std::time::Duration::from_millis(900), "took {took:?}, so the limit did nothing");
        assert_eq!(std::fs::read(dir.join("slow.bin")).unwrap().len(), body.len());
    }

    #[tokio::test]
    async fn progress_reports_a_rate() {
        let dir = temp_dir("progress");
        let body = vec![5u8; 60 * 1024];
        let port = serve(body.clone()).await;
        let cancel = AtomicBool::new(false);
        let seen = std::sync::Mutex::new(Vec::new());

        let offer = offer_of(port, "measured.bin", body.len() as u64);
        receive(&offer, &crate::net::tor::Transport::Direct, &dir, 0, 16 * 1024, TAG, None, &cancel, |p| {
            seen.lock().unwrap().push((p.received, p.rate));
        })
        .await
        .unwrap();

        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "a transfer should report progress at least once");
        // The last report is the whole file, which is what a finished bar
        // needs in order to reach the end.
        assert_eq!(seen.last().unwrap().0, body.len() as u64);
        assert!(seen.iter().any(|(_, rate)| *rate > 0), "no report carried a rate: {seen:?}");
    }

    #[tokio::test]
    async fn the_same_file_twice_leaves_two_of_them() {
        let dir = temp_dir("twice");
        let body = vec![3u8; 64];

        let port = serve(body.clone()).await;
        let first = run(&dir, &offer_of(port, "dup.bin", 64), 0).await.unwrap();
        let port = serve(body.clone()).await;
        let second = run(&dir, &offer_of(port, "dup.bin", 64), 0).await.unwrap();

        assert_eq!(first, dir.join("dup.bin"));
        assert_eq!(second, dir.join("dup (2).bin"), "the first must not be replaced");
        assert!(first.exists() && second.exists());
    }

    #[tokio::test]
    async fn a_hostile_name_lands_in_the_download_folder_and_nowhere_else() {
        let dir = temp_dir("traversal");
        let body = vec![9u8; 32];
        let port = serve(body).await;
        let path = run(&dir, &offer_of(port, "../../../../tmp/escaped.bin", 32), 0).await.unwrap();

        assert_eq!(path.parent().unwrap(), dir, "it must sit directly in the download folder");
        assert_eq!(path.file_name().unwrap(), "escaped.bin");
    }
}

/// D10: what a resume may continue, and what completion may replace.
#[cfg(test)]
mod part_file_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::net::TcpListener;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nobilis-dcc-part-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn offer(port: u16, size: u64) -> DccSend {
        DccSend { raw_name: "f.bin".into(), file_name: "f.bin".into(), addr: "127.0.0.1".parse().unwrap(), port, size, token: None }
    }

    async fn serve(body: Vec<u8>) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&body).await.unwrap();
            let mut sink = [0u8; 4096];
            while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        port
    }

    async fn run(dir: &Path, offer: &DccSend, tag: &str, resume: Option<Resume>) -> Result<PathBuf> {
        let cancel = AtomicBool::new(false);
        receive(offer, &crate::net::tor::Transport::Direct, dir, 0, 0, tag, resume, &cancel, |_| {}).await
    }

    #[tokio::test]
    async fn a_resume_cuts_the_part_to_the_agreed_position() {
        let dir = temp_dir("cut");
        let tag = sender_tag("irc:a", "bot", 100);
        std::fs::write(part_path(&dir.join("f.bin"), &tag), [7u8; 60]).unwrap();
        let o = offer(serve(vec![9u8; 70]).await, 100);
        let (part, have) = resumable(&dir, &o, &tag).unwrap();
        assert_eq!(have, 60);
        // The sender starts earlier than what is held.
        let got = run(&dir, &o, &tag, Some(Resume { position: 30, part })).await.unwrap();
        let whole = std::fs::read(got).unwrap();
        assert_eq!(whole.len(), 100);
        assert_eq!((&whole[..30], &whole[30..]), (&[7u8; 30][..], &[9u8; 70][..]));
    }

    #[tokio::test]
    async fn a_resume_that_stops_early_keeps_nothing_past_what_came() {
        let dir = temp_dir("cutshort");
        let part = part_path(&dir.join("f.bin"), "aa");
        std::fs::write(&part, [7u8; 60]).unwrap();
        let o = offer(serve_and_close(vec![9u8; 10]).await, 100);
        let (held, _) = resumable(&dir, &o, "aa").unwrap();
        run(&dir, &o, "aa", Some(Resume { position: 30, part: held })).await.unwrap_err();
        let kept = std::fs::read(&part).unwrap();
        assert_eq!(kept, [[7u8; 30].as_slice(), &[9u8; 10]].concat(), "bytes past the agreed position stayed");
    }

    /// Sends `body` and hangs up.
    async fn serve_and_close(body: Vec<u8>) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&body).await.unwrap();
            sock.shutdown().await.unwrap();
            let mut sink = [0u8; 4096];
            while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        port
    }

    #[test]
    fn only_the_same_sender_can_continue_a_part_and_only_one_at_a_time() {
        let dir = temp_dir("whose");
        let o = offer(5000, 100);
        let tag = sender_tag("irc:a", "Bot", 100);
        std::fs::write(part_path(&dir.join("f.bin"), &tag), [1u8; 40]).unwrap();
        // Another nick, account or size is another file.
        for other in [sender_tag("irc:a", "stranger", 100), sender_tag("irc:b", "bot", 100), sender_tag("irc:a", "bot", 101)] {
            assert!(resumable(&dir, &o, &other).is_none());
        }
        // A part from before senders were recorded is nobody's.
        std::fs::write(dir.join("f.bin.part"), [1u8; 40]).unwrap();
        assert!(resumable(&dir, &o, &sender_tag("irc:a", "stranger", 100)).is_none());
        // The same nick, however it is capitalised.
        let held = resumable(&dir, &o, &sender_tag("irc:a", "BOT", 100)).unwrap();
        assert!(resumable(&dir, &o, &tag).is_none(), "a part being written was handed out twice");
        drop(held);
        assert!(resumable(&dir, &o, &tag).is_some());
    }

    #[test]
    fn two_transfers_at_once_never_share_a_part() {
        let dir = temp_dir("shared");
        // Neither has made its file yet.
        let (first, one) = reserve(&dir, "f.bin", "aa").unwrap();
        let (second, two) = reserve(&dir, "f.bin", "aa").unwrap();
        assert_ne!(one.part, two.part);
        assert_eq!((first, second), (dir.join("f.bin"), dir.join("f (2).bin")));
    }

    #[tokio::test]
    async fn completion_replaces_nothing_that_appeared_meanwhile() {
        let dir = temp_dir("appeared");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = dir.join("f.bin");
        let appears = taken.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // The transfer has its name by now; somebody else takes it.
            std::fs::write(appears, b"mine").unwrap();
            sock.write_all(&[5u8; 10]).await.unwrap();
            let mut sink = [0u8; 64];
            while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        let got = run(&dir, &offer(port, 10), "aa", None).await.unwrap();
        assert_eq!(got, dir.join("f (2).bin"));
        assert_eq!(std::fs::read(taken).unwrap(), b"mine");
        assert_eq!(std::fs::read(&got).unwrap(), [5u8; 10]);
        assert!(!part_path(&dir.join("f.bin"), "aa").exists());
    }

    #[test]
    fn a_disk_without_hard_links_replaces_nothing_either() {
        let dir = temp_dir("nolink");
        let (from, to) = (dir.join("part"), dir.join("whole"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"old").unwrap();
        assert_eq!(move_over_placeholder(&from, &to).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        std::fs::remove_file(&to).unwrap();
        move_over_placeholder(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
    }

    #[tokio::test]
    async fn an_answer_counts_only_from_whoever_was_asked() {
        let asked = AcceptKey::new("irc:accept", "Bot", 0, Some("11"));
        let waiting = park_for_accept(&asked).unwrap();
        assert!(park_for_accept(&asked).is_none());
        for other in [
            AcceptKey::new("irc:accept", "stranger", 0, Some("11")),
            AcceptKey::new("irc:other", "bot", 0, Some("11")),
            AcceptKey::new("irc:accept", "bot", 0, Some("12")),
            AcceptKey::new("irc:accept", "bot", 5000, None),
        ] {
            assert!(!deliver_accept(&other, 1), "{other:?}");
        }
        assert!(deliver_accept(&AcceptKey::new("irc:accept", "bot", 0, Some("11")), 42));
        assert_eq!(waiting.await.unwrap(), 42);
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    fn send(body: &str) -> DccSend {
        match parse_dcc(body) {
            Some(Dcc::Send(s)) => s,
            other => panic!("expected an offer, got {other:?}"),
        }
    }

    #[test]
    fn an_ordinary_offer() {
        let s = send("\u{1}DCC SEND file.zip 3232235777 5000 1234\u{1}");
        assert_eq!(s.file_name, "file.zip");
        assert_eq!(s.addr, "192.168.1.1".parse::<IpAddr>().unwrap());
        assert_eq!(s.port, 5000);
        assert_eq!(s.size, 1234);
        assert!(!s.passive());
    }

    #[test]
    fn a_quoted_name_keeps_its_spaces() {
        let s = send("\u{1}DCC SEND \"my great file.mkv\" 3232235777 5000 99\u{1}");
        assert_eq!(s.file_name, "my great file.mkv");
    }

    #[test]
    fn an_unquoted_name_with_spaces_is_still_recovered() {
        let s = send("\u{1}DCC SEND my great file.mkv 3232235777 5000 99\u{1}");
        assert_eq!(s.file_name, "my great file.mkv");
    }

    #[test]
    fn a_dotted_quad_and_an_ipv6_literal_both_read() {
        assert_eq!(send("\u{1}DCC SEND f 203.0.113.5 1 2\u{1}").addr, "203.0.113.5".parse::<IpAddr>().unwrap());
        assert_eq!(send("\u{1}DCC SEND f 2001:db8::1 1 2\u{1}").addr, "2001:db8::1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn a_missing_trailing_delimiter_is_tolerated() {
        // Real clients omit it often enough that refusing would lose files.
        assert_eq!(send("\u{1}DCC SEND f.bin 3232235777 5000 1").file_name, "f.bin");
    }

    #[test]
    fn a_passive_offer_is_recognised_as_one() {
        let s = send("\u{1}DCC SEND f.bin 3232235777 0 100 812345\u{1}");
        assert!(s.passive(), "port 0 with a token is a reverse offer");
    }

    #[test]
    fn an_address_pointing_back_at_us_is_refused() {
        for body in [
            "\u{1}DCC SEND f 2130706433 5000 1\u{1}", // 127.0.0.1
            "\u{1}DCC SEND f 127.0.0.1 5000 1\u{1}",
            "\u{1}DCC SEND f 0 5000 1\u{1}",
            "\u{1}DCC SEND f 2851995649 5000 1\u{1}", // 169.254.0.1
            "\u{1}DCC SEND f ::1 5000 1\u{1}",
            "\u{1}DCC SEND f ::ffff:127.0.0.1 5000 1\u{1}",
            "\u{1}DCC SEND f ::ffff:0.0.0.0 5000 1\u{1}",
            "\u{1}DCC SEND f ::ffff:169.254.1.1 5000 1\u{1}",
            "\u{1}DCC SEND f ::ffff:224.0.0.1 5000 1\u{1}",
            "\u{1}DCC SEND f fe80::1 5000 1\u{1}",
            "\u{1}DCC SEND f febf::1 5000 1\u{1}",
        ] {
            assert!(parse_dcc(body).is_none(), "{body:?} should not parse into an offer");
        }
    }

    #[test]
    fn addresses_on_the_local_network_are_still_taken() {
        for (field, read) in [("192.168.1.20", "192.168.1.20"), ("10.1.2.3", "10.1.2.3"), ("fd00::5", "fd00::5"), ("::ffff:192.168.1.20", "192.168.1.20")] {
            let s = send(&format!("\u{1}DCC SEND f {field} 5000 1\u{1}"));
            assert_eq!(s.addr, read.parse::<IpAddr>().unwrap(), "{field}");
        }
    }

    #[test]
    fn a_passive_resume_carries_the_token_both_ways() {
        assert_eq!(
            parse_dcc("\u{1}DCC ACCEPT \"two words.bin\" 0 4096 77\u{1}"),
            Some(Dcc::Accept { file_name: "two words.bin".into(), port: 0, position: 4096, token: Some("77".into()) })
        );
        assert_eq!(
            parse_dcc("\u{1}DCC ACCEPT two words.bin 0 4096 77\u{1}"),
            Some(Dcc::Accept { file_name: "two words.bin".into(), port: 0, position: 4096, token: Some("77".into()) })
        );
        let mut offer = send("\u{1}DCC SEND f.bin 3232235777 0 100 812345\u{1}");
        assert_eq!(resume_request(&offer, 40), "\u{1}DCC RESUME \"f.bin\" 0 40 812345\u{1}");
        offer.port = 5000;
        offer.token = None;
        assert_eq!(resume_request(&offer, 40), "\u{1}DCC RESUME \"f.bin\" 5000 40\u{1}");
    }

    #[test]
    fn a_name_is_shown_as_it_is_written_and_hides_nothing() {
        let s = send("\u{1}DCC SEND photo\u{202e}gpj\u{200b}.exe 3232235777 5000 1\u{1}");
        assert_eq!(s.raw_name, "photogpj.exe");
        assert_eq!(s.file_name, "photo_gpj.exe");
        assert_eq!(send("\u{1}DCC SEND NUL\u{feff}.txt 3232235777 5000 1\u{1}").file_name, "_NUL.txt");
        assert_eq!(send("\u{1}DCC SEND \"NUL .txt\" 3232235777 5000 1\u{1}").file_name, "_NUL .txt");
    }

    #[test]
    fn a_name_explorer_would_read_by_itself_is_defused() {
        for name in ["a.url", "a.SCF", "a.library-ms", "a.lnk", "a.theme", "Desktop.ini", "autorun.inf"] {
            let s = send(&format!("\u{1}DCC SEND {name} 3232235777 5000 1\u{1}"));
            assert_eq!(s.file_name, format!("{name}.download"));
        }
        assert_eq!(send("\u{1}DCC SEND settings.ini 3232235777 5000 1\u{1}").file_name, "settings.ini");
    }

    #[test]
    fn a_name_carrying_a_path_is_safe_by_the_time_it_is_an_offer() {
        let s = send("\u{1}DCC SEND ../../.ssh/authorized_keys 3232235777 5000 1\u{1}");
        assert_eq!(s.file_name, "authorized_keys");
        // The original is kept, but only to show.
        assert_eq!(s.raw_name, "../../.ssh/authorized_keys");
    }

    #[test]
    fn other_dcc_verbs_are_named_rather_than_shown_as_control_codes() {
        assert_eq!(parse_dcc("\u{1}DCC CHAT chat 1 2\u{1}"), Some(Dcc::Unsupported("CHAT".into())));
        // RESUME is what *we* send; a sender asking us to resume would mean
        // moho was the one sending, which it does not do.
        assert_eq!(parse_dcc("\u{1}DCC RESUME f 5000 100\u{1}"), Some(Dcc::Unsupported("RESUME".into())));

        // ACCEPT is the answer to ours, and is read.
        assert_eq!(
            parse_dcc("\u{1}DCC ACCEPT file.bin 5000 4096\u{1}"),
            Some(Dcc::Accept { file_name: "file.bin".into(), port: 5000, position: 4096, token: None })
        );
        // Quoted, which is how every sender echoes a name with a space in it.
        assert_eq!(
            parse_dcc("\u{1}DCC ACCEPT \"two words.bin\" 5000 4096\u{1}"),
            Some(Dcc::Accept { file_name: "two words.bin".into(), port: 5000, position: 4096, token: None })
        );
        // Unquoted with spaces, which some senders do: the two numbers are
        // taken from the end, where the shape of the line is fixed, and
        // everything before them is the name.
        assert_eq!(
            parse_dcc("\u{1}DCC ACCEPT two words.bin 5000 4096\u{1}"),
            Some(Dcc::Accept { file_name: "two words.bin".into(), port: 5000, position: 4096, token: None })
        );
        // Not a resume at all, and not to be mistaken for one.
        assert_eq!(parse_dcc("\u{1}DCC ACCEPT nonsense\u{1}"), Some(Dcc::Unsupported("ACCEPT".into())));
    }

    #[test]
    fn things_that_are_not_dcc_are_left_alone() {
        for body in [
            "hello",
            "\u{1}ACTION waves\u{1}",
            "\u{1}VERSION\u{1}",
            "\u{1}DCC\u{1}",
            "\u{1}DCC SEND\u{1}",
            "\u{1}DCC SEND onlyname\u{1}",
            "\u{1}DCC SEND f notanaddress 5000 1\u{1}",
            "\u{1}DCC SEND f 3232235777 notaport 1\u{1}",
            "\u{1}DCC SEND f 3232235777 5000 notasize\u{1}",
            "\u{1}DCC SEND f 3232235777 99999 1\u{1}",
        ] {
            assert!(
                !matches!(parse_dcc(body), Some(Dcc::Send(_))),
                "{body:?} must not be read as an offer"
            );
        }
    }
}

#[cfg(test)]
mod auto_resume_tests {
    use super::*;

    #[test]
    fn an_xdcc_request_is_remembered_and_nothing_else_is() {
        let acct = "irc:test";
        remember_request(acct, "bot", "xdcc send #42");
        assert_eq!(remembered_request(acct, "bot").as_deref(), Some("xdcc send #42"));
        // Nicks are compared without case, the way IRC compares them.
        assert_eq!(remembered_request(acct, "BOT").as_deref(), Some("xdcc send #42"));

        // The later request wins: whatever is arriving now is the one worth
        // asking for again.
        remember_request(acct, "bot", "XDCC SEND 9");
        assert_eq!(remembered_request(acct, "bot").as_deref(), Some("XDCC SEND 9"));

        // Ordinary conversation is not a request, and a channel is not a bot.
        remember_request(acct, "friend", "did you get the xdcc send working");
        assert!(remembered_request(acct, "friend").is_none());
        remember_request(acct, "#channel", "xdcc send #1");
        assert!(remembered_request(acct, "#channel").is_none());
        // A pack number is what makes it a request.
        remember_request(acct, "bot2", "xdcc send please");
        assert!(remembered_request(acct, "bot2").is_none());
    }

    #[test]
    fn asking_again_stops_when_it_stops_helping() {
        let part = std::path::PathBuf::from("/tmp/moho-test-asking-again.part");
        stop_chasing(&part);

        // Each attempt bringing more of the file keeps it going.
        assert!(should_ask_again(&part, 100));
        assert!(should_ask_again(&part, 500));
        assert!(should_ask_again(&part, 900));

        // One that brought nothing more ends it, however many attempts are
        // left - a sender hanging up in the same place will do it again.
        assert!(!should_ask_again(&part, 900));
        // And the count is forgotten with it, so a later transfer of the same
        // file starts with a clean slate rather than inheriting a giving-up.
        assert!(should_ask_again(&part, 1_000));
        stop_chasing(&part);
    }

    #[test]
    fn a_file_is_not_chased_for_ever() {
        let part = std::path::PathBuf::from("/tmp/moho-test-chase-cap.part");
        stop_chasing(&part);
        // Always making progress, so only the cap can stop it.
        let mut asked = 0;
        for n in 1..100u64 {
            if !should_ask_again(&part, n * 1000) {
                break;
            }
            asked += 1;
        }
        assert_eq!(asked, MAX_AUTO_RESUMES, "the cap is what ended it");
        stop_chasing(&part);
    }
}

#[cfg(test)]
mod forget_tests {
    use super::{forgets, Forget};
    use crate::runtime::{DccState, DccTransfer, TransferKind};

    fn row(id: &str, state: DccState, started_at: i64, path: Option<&str>) -> DccTransfer {
        DccTransfer {
            id: id.to_string(),
            account_id: "irc:a".to_string(),
            outgoing: false,
            from: "bot".to_string(),
            file_name: "f.mkv".to_string(),
            raw_name: "f.mkv".to_string(),
            size: 10,
            received: 10,
            rate: 0,
            state,
            path: path.map(str::to_string),
            error: None,
            kind: TransferKind::from_str("dcc"),
            cancel: Default::default(),
            paused: Default::default(),
            offer: None,
            started_at,
        }
    }

    #[test]
    fn each_kind_of_clearing_takes_only_its_own() {
        let done = row("d", DccState::Done, 100, Some("/here"));
        let gone = row("g", DccState::Done, 100, Some("/moved"));
        let failed = row("f", DccState::Failed, 100, None);
        let declined = row("x", DccState::Declined, 100, None);
        let exists = |p: &str| p == "/here";
        let takes = |which, t: &DccTransfer| forgets(which, &[], None, t, exists);

        assert!(takes(Forget::Failed, &failed) && takes(Forget::Failed, &declined));
        assert!(!takes(Forget::Failed, &done));
        assert!(takes(Forget::Finished, &done) && !takes(Forget::Finished, &failed));
        assert!(takes(Forget::Missing, &gone), "a file no longer where it landed");
        assert!(!takes(Forget::Missing, &done), "one that is still there stays");
        assert!(!takes(Forget::Missing, &failed), "and one that never landed is not missing");
        assert!([&done, &gone, &failed, &declined].iter().all(|t| takes(Forget::All, t)));
    }

    #[test]
    fn named_takes_the_ones_named_and_age_narrows_any_of_them() {
        let old = row("old", DccState::Failed, 100, None);
        let new = row("new", DccState::Failed, 900, None);
        let ids = vec!["new".to_string()];
        assert!(forgets(Forget::Named, &ids, None, &new, |_| true));
        assert!(!forgets(Forget::Named, &ids, None, &old, |_| true));
        // Older than the moment 500: the old one goes, the new one stays.
        assert!(forgets(Forget::Failed, &[], Some(500), &old, |_| true));
        assert!(!forgets(Forget::Failed, &[], Some(500), &new, |_| true));
    }

    #[test]
    fn the_list_only_ever_gives_up_what_is_over() {
        let rt = crate::runtime::Runtime::new();
        rt.push_dcc_transfer(row("moving", DccState::Receiving, 3, None));
        rt.push_dcc_transfer(row("offered", DccState::Offered, 2, None));
        rt.push_dcc_transfer(row("done", DccState::Done, 1, Some("/p")));
        let gone = rt.forget_dcc(|_| true);
        assert_eq!(gone, vec!["done".to_string()]);
        assert_eq!(rt.dcc_transfers().len(), 2);
    }
}
