//! Secret chats with Telegram: starting one, being asked for one, and messages both ways (see `secret` for the
//! end-to-end layer itself).
//!
//! # As the person sees it
//!
//! A secret chat is a conversation of its own beside the ordinary one with the same person, named with a lock
//! ("🔒 Ada"), under Direct Messages. Somebody asking for one is offered on the Invitations tile. Messages, replies,
//! formatting, files and pictures go both ways; a message cannot be edited (Telegram's apps cannot either) and
//! deleting one deletes it on both sides. The self-destruct timer is the conversation's, set by either person.
//! Closing the conversation ends the chat on both sides, and deletes it here.
//!
//! # Order
//!
//! Each message is numbered, and an official app that sees the numbers out of order asks for a resend or ends the
//! chat. So one account's secret chats are behind one lock, which is held from a message's being numbered to
//! Telegram's having answered: numbering two messages and sending them at the same time could put the second first.
//! What Telegram sends goes through one worker, in arrival order.
//!
//! The file is written before anything is sent, so a number is never given out twice. A message Telegram refused gives
//! its number back; one it did not answer about (the connection went) is kept as `unsent` and sent again, under the
//! same numbers and id, before anything newer.

use super::messages::Own;
use super::secret::{self, Action, Arrival, Chat, Decrypted, Held, HeldFile, Layered, Media, Saved, Stage, Timer};
use super::Handle;
use super::send::explain;
use crate::model::{Attachment, Buffer, ReplyPreview};
use crate::state::AppState;
use grammers_client::{tl, InvocationError};
use grammers_session::types::PeerId;
use grammers_session::Session;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;

/// What a secret chat's buffer is called in `remote_id`: never a number, so nothing mistakes it for a peer.
pub const PREFIX: &str = "secret:";

const ENDED: &str = "This secret chat has ended";
const NOT_REACHED: &str = "Telegram could not be reached, so that was not sent";
/// Telegram's limit on what is said with a file.
const CAPTION_MAX: usize = 1024;
/// How big a picture may be and still be sent as one, rather than as a file.
const PHOTO_MAX: usize = 10 * 1024 * 1024;

pub fn remote_of(chat: i32) -> String {
    format!("{PREFIX}{chat}")
}

pub fn chat_of(buffer: &Buffer) -> Option<i32> {
    buffer.remote_id.as_deref()?.strip_prefix(PREFIX)?.parse().ok()
}

pub fn is_secret(buffer: &Buffer) -> bool {
    chat_of(buffer).is_some()
}

/// One account's chats, and where they are kept.
struct Account {
    /// The account's own number.
    own: i64,
    path: std::path::PathBuf,
    saved: Saved,
    /// Messages of a chat whose key is not agreed yet: read after having been away, a chat's first messages can come
    /// before the news that it was accepted.
    waiting: HashMap<i32, Vec<tl::enums::EncryptedMessage>>,
    /// The account was removed: whoever still holds this writes nothing more.
    gone: bool,
}

impl Account {
    fn open(own: i64, path: std::path::PathBuf) -> Self {
        Account { own, saved: secret::load(&path), path, waiting: HashMap::new(), gone: false }
    }

    fn keep(&self) {
        if self.gone {
            return;
        }
        if let Err(e) = secret::save(&self.path, &self.saved) {
            tracing::warn!("telegram: keeping the secret chats: {e:#}");
        }
    }

    /// The chat, if messages can be sent in it.
    fn ready(&mut self, id: i32) -> Result<&mut Chat, String> {
        match self.saved.chats.get_mut(&id) {
            Some(c) if c.stage == Stage::Ready => Ok(c),
            Some(Chat { stage: Stage::Waiting { .. }, .. }) => Err("They have not accepted this secret chat yet".to_string()),
            _ => Err(ENDED.to_string()),
        }
    }
}

type Shared = Arc<Mutex<Account>>;

fn accounts() -> &'static std::sync::Mutex<HashMap<String, Shared>> {
    static A: OnceLock<std::sync::Mutex<HashMap<String, Shared>>> = OnceLock::new();
    A.get_or_init(Default::default)
}

fn shared_of(account_id: &str, user_id: i64) -> Shared {
    let mut all = accounts().lock().unwrap_or_else(|e| e.into_inner());
    all.entry(account_id.to_string()).or_insert_with(|| Arc::new(Mutex::new(Account::open(user_id, secret::path_for(user_id))))).clone()
}

/// What everything here is done for: an account, its chats, and the way to Telegram.
#[derive(Clone)]
struct Ctx {
    state: AppState,
    account_id: String,
    wire: Wire,
    shared: Shared,
}

impl Ctx {
    fn new(state: &AppState, account_id: &str, handle: &Handle) -> Ctx {
        Ctx { state: state.clone(), account_id: account_id.to_string(), shared: shared_of(account_id, handle.own.user_id), wire: Wire::Telegram(handle.clone()) }
    }

    fn of(state: &AppState, account_id: &str) -> Result<Ctx, String> {
        Ok(Ctx::new(state, account_id, &handle_of(state, account_id)?))
    }

    /// For a conversation that is a secret chat, with which one it is.
    fn chat(state: &AppState, buffer: &Buffer) -> Result<(Ctx, i32), String> {
        let id = chat_of(buffer).ok_or_else(|| "that is not a secret chat".to_string())?;
        Ok((Ctx::of(state, &buffer.account_id)?, id))
    }

    fn own(&self) -> &Own {
        self.wire.own()
    }

    fn buffer(&self, chat: i32) -> Option<Buffer> {
        let remote = remote_of(chat);
        self.state.runtime.list_buffers().into_iter().find(|b| b.account_id == self.account_id && b.remote_id.as_deref() == Some(remote.as_str()))
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn handle_of(state: &AppState, account_id: &str) -> Result<Handle, String> {
    state.runtime.telegram_handle(account_id).ok_or_else(|| "that Telegram account is not connected".to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// The way to Telegram.

/// What Telegram made of a message handed to it.
#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    /// It has it, dated; and its own name for the file that went with it.
    Taken { date: i64, file: Option<(i64, i64)> },
    /// It had it already.
    Twice,
    /// It will not have it: nobody was sent anything.
    Refused(String),
    /// It will not have it now: nobody was sent anything, and it may be asked again.
    NotNow(String),
    /// The chat is over.
    Over,
    /// There was no answer: it may have it or not.
    Unsure(String),
}

fn outcome_of(e: &InvocationError) -> Outcome {
    match e {
        InvocationError::Rpc(r) => match r.name.as_str() {
            "RANDOM_ID_DUPLICATE" => Outcome::Twice,
            "ENCRYPTION_DECLINED" | "ENCRYPTION_ID_INVALID" | "CHAT_ID_INVALID" => Outcome::Over,
            _ if r.code == 420 => Outcome::NotNow(explain(e)),
            // The server's own trouble: whether the message got through before it is not said.
            _ if r.code >= 500 || r.code < 0 => Outcome::Unsure(explain(e)),
            _ => Outcome::Refused(explain(e)),
        },
        _ => Outcome::Unsure(explain(e)),
    }
}

/// How a message is handed over.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Service,
    Text,
    File(tl::enums::InputEncryptedFile),
}

/// Telegram, or what stands in for it in a test.
#[derive(Clone)]
enum Wire {
    Telegram(Handle),
    #[cfg(test)]
    Test(Arc<tests::Fake>),
}

// Outside the tests there is only the one.
#[cfg_attr(not(test), allow(clippy::infallible_destructuring_match, irrefutable_let_patterns))]
impl Wire {
    fn own(&self) -> &Own {
        match self {
            Wire::Telegram(h) => &h.own,
            #[cfg(test)]
            Wire::Test(f) => &f.own,
        }
    }

    async fn send(&self, chat: &Chat, random_id: i64, data: Vec<u8>, kind: Kind) -> Outcome {
        use tl::functions::messages as f;
        let handle = match self {
            Wire::Telegram(h) => h,
            #[cfg(test)]
            Wire::Test(f) => {
                tokio::task::yield_now().await;
                return f.take(chat.id, random_id, data, kind);
            }
        };
        let peer = input_chat(chat);
        let sent = match kind {
            Kind::Service => handle.client.invoke(&f::SendEncryptedService { peer, random_id, data }).await,
            Kind::Text => handle.client.invoke(&f::SendEncrypted { silent: false, peer, random_id, data }).await,
            Kind::File(file) => handle.client.invoke(&f::SendEncryptedFile { silent: false, peer, random_id, data, file }).await,
        };
        match sent {
            Ok(tl::enums::messages::SentEncryptedMessage::Message(m)) => Outcome::Taken { date: m.date.into(), file: None },
            Ok(tl::enums::messages::SentEncryptedMessage::SentEncryptedFile(m)) => Outcome::Taken {
                date: m.date.into(),
                file: match m.file {
                    tl::enums::EncryptedFile::File(f) => Some((f.id, f.access_hash)),
                    _ => None,
                },
            },
            Err(e) => outcome_of(&e),
        }
    }

    /// Ends a chat at Telegram, which tells the other side.
    async fn discard(&self, chat: i32, delete_history: bool) -> Outcome {
        let handle = match self {
            Wire::Telegram(h) => h,
            #[cfg(test)]
            Wire::Test(f) => return f.discard(chat),
        };
        match handle.client.invoke(&tl::functions::messages::DiscardEncryption { delete_history, chat_id: chat }).await {
            Ok(_) => Outcome::Taken { date: now(), file: None },
            Err(e) => outcome_of(&e),
        }
    }

    /// The other person's name and picture, as Telegram describes them.
    async fn person(&self, user_id: i64) -> Option<(String, Option<String>)> {
        let handle = match self {
            Wire::Telegram(h) => h,
            #[cfg(test)]
            Wire::Test(_) => return Some((format!("Person {user_id}"), None)),
        };
        let peer_ref = handle.session.peer_ref(PeerId::user_unchecked(user_id)).await.ok().flatten()?;
        let peer = handle.client.resolve_peer(peer_ref).await.ok()?;
        Some((super::messages::name_of(&peer), super::media::avatar_url(handle.own.user_id, &peer)))
    }

    async fn name_of(&self, user_id: i64) -> String {
        self.person(user_id).await.map(|(name, _)| name).unwrap_or_else(|| format!("Telegram user {user_id}"))
    }

    /// Telegram's DH prime and generator, checked once per version and kept.
    async fn dh_config(&self, saved: &mut Saved) -> Result<(i32, Vec<u8>), String> {
        if let Wire::Telegram(handle) = self {
            let got = handle.client.invoke(&tl::functions::messages::GetDhConfig { version: saved.dh_version, random_length: 0 }).await.map_err(|e| explain(&e))?;
            if let tl::enums::messages::DhConfig::Config(c) = got {
                if !secret::good_config(&c.p, c.g) {
                    return Err("Telegram's key-exchange numbers do not check out, so no secret chat was made".to_string());
                }
                saved.dh_version = c.version;
                saved.dh_g = c.g;
                saved.dh_p = hex::encode(&c.p);
            }
        }
        kept_config(saved).ok_or_else(|| "Telegram did not send its key-exchange numbers".to_string())
    }
}

/// The DH prime and generator last checked, if there are any.
fn kept_config(saved: &Saved) -> Option<(i32, Vec<u8>)> {
    hex::decode(&saved.dh_p).ok().filter(|p| p.len() == 256).map(|p| (saved.dh_g, p))
}

/// An exponent of this side's and its public value, one the other side's own checks will accept.
fn dh_pair(g: i32, p: &[u8]) -> (Vec<u8>, Vec<u8>) {
    loop {
        let exponent = secret::random_exponent();
        let public = secret::power(&secret::g_bytes(g), &exponent, p);
        if secret::good_public(&public, p) {
            return (exponent, public);
        }
    }
}

fn input_chat(chat: &Chat) -> tl::enums::InputEncryptedChat {
    tl::types::InputEncryptedChat { chat_id: chat.id, access_hash: chat.access_hash }.into()
}

// ---------------------------------------------------------------------------------------------------------------
// The conversation.

/// The conversation a secret chat is shown as, made if it is not there yet.
async fn buffer_for(cx: &Ctx, chat: &mut Chat) -> Buffer {
    if let Some(found) = cx.buffer(chat.id) {
        return found;
    }
    let (title, avatar) = cx.wire.person(chat.user_id).await.unwrap_or_else(|| (format!("Telegram user {}", chat.user_id), None));
    let runtime = &cx.state.runtime;
    let taken: Vec<String> = runtime.list_buffers().into_iter().filter(|b| b.account_id == cx.account_id).map(|b| b.name).collect();
    let mut name = format!("🔒 {title}");
    let mut n = 2;
    while taken.contains(&name) {
        name = format!("🔒 {title} ({n})");
        n += 1;
    }
    let buffer = runtime.ensure_buffer(&cx.state, &cx.account_id, &name, "dm");
    runtime.set_buffer_remote_id(&cx.state, &buffer.id, &remote_of(chat.id));
    runtime.set_buffer_category(&cx.state, &buffer.id, Some(super::peers::DIRECT_MESSAGES), 0);
    // The lock is in the name already, which also keeps it apart from the ordinary conversation with them.
    if let Some(avatar) = avatar {
        runtime.set_buffer_avatar(&cx.state, &buffer.id, &avatar);
    }
    chat.buffer = buffer.id.clone();
    runtime.get_buffer(&buffer.id).unwrap_or(buffer)
}

/// Who the other person is, from what their conversation is called.
fn who(buffer: &Buffer) -> &str {
    buffer.name.trim_start_matches("🔒 ")
}

/// A line from moho itself in the conversation.
fn note(cx: &Ctx, buffer: &Buffer, text: &str) {
    cx.state.runtime.record_message_at(&cx.state, &cx.account_id, &buffer.name, &buffer.kind, "Telegram", text, false, "system", None, None, false, None, Vec::new(), Vec::new(), None, Some(now()), None, None);
}

/// Ends a chat here: its keys and counters go, its conversation stays with a line that says why.
fn over(cx: &Ctx, account: &mut Account, id: i32, why: &str) {
    account.saved.chats.remove(&id);
    account.waiting.remove(&id);
    account.keep();
    if let Some(buffer) = cx.buffer(id) {
        note(cx, &buffer, why);
    }
}

/// Ends a chat on both sides because it cannot be trusted any longer.
async fn broken(cx: &Ctx, account: &mut Account, id: i32, why: &str) {
    tracing::warn!("telegram[{}]: secret chat {id} ended: {why}", cx.account_id);
    let _ = cx.wire.discard(id, false).await;
    over(cx, account, id, why);
}

const OUT_OF_ORDER: &str = "The secret chat's messages arrived out of all order, so it was ended to be safe.";

/// The asks for a secret chat waiting on the Invitations tile, in the shape every service's invitations share.
fn announce_requests(cx: &Ctx, saved: &Saved, names: &HashMap<i64, String>) {
    let runtime = &cx.state.runtime;
    let shown: Vec<serde_json::Value> = runtime.matrix_invites(&cx.account_id).into_iter().filter(|i| i["roomId"].as_str().is_some_and(|r| r.starts_with(PREFIX))).collect();
    let asking: Vec<&Chat> = saved.chats.values().filter(|c| matches!(c.stage, Stage::Requested { .. })).collect();
    let invites = asking
        .iter()
        .map(|c| {
            let remote = remote_of(c.id);
            // One already shown keeps the name it was shown with.
            let before = shown.iter().find(|i| i["roomId"].as_str() == Some(remote.as_str())).and_then(|i| i["inviter"].as_str()).map(str::to_string);
            let name = names.get(&c.user_id).cloned().or(before).unwrap_or_else(|| format!("Telegram user {}", c.user_id));
            json!({ "roomId": remote, "name": format!("🔒 {name}"), "inviter": name, "avatarUrl": null, "isDirect": true, "secret": true })
        })
        .collect();
    // Asks that were answered (here or on the other side) are taken down with the rest.
    let waiting: HashSet<String> = asking.iter().map(|c| remote_of(c.id)).collect();
    let answered = shown.iter().filter_map(|i| i["roomId"].as_str()).filter(|r| !waiting.contains(*r)).map(str::to_string).collect();
    if runtime.merge_matrix_invites(&cx.account_id, invites, &answered) {
        cx.state.events.emit("matrixInvites", json!({ "accountId": cx.account_id, "invites": runtime.matrix_invites(&cx.account_id) }));
    }
}

/// The asks waiting, for the window's first reading.
pub async fn requests(state: &AppState, account_id: &str) -> Result<serde_json::Value, String> {
    let cx = Ctx::of(state, account_id)?;
    let account = cx.shared.lock().await;
    let mut names = HashMap::new();
    for c in account.saved.chats.values().filter(|c| matches!(c.stage, Stage::Requested { .. })) {
        if let Some((name, _)) = cx.wire.person(c.user_id).await {
            names.insert(c.user_id, name);
        }
    }
    announce_requests(&cx, &account.saved, &names);
    Ok(serde_json::Value::Array(state.runtime.matrix_invites(account_id).into_iter().filter(|i| i["roomId"].as_str().is_some_and(|r| r.starts_with(PREFIX))).collect()))
}

// ---------------------------------------------------------------------------------------------------------------
// The key exchange.

/// Asks somebody for a secret chat. The conversation appears at once, waiting for them to accept on their phone.
pub async fn start(state: &AppState, account_id: &str, user_id: &str) -> Result<String, String> {
    let handle = handle_of(state, account_id)?;
    let cx = Ctx::new(state, account_id, &handle);
    let user: i64 = user_id.trim().parse().map_err(|_| "a secret chat is with one person, named by their number".to_string())?;
    let peer = handle.session.peer_ref(PeerId::user_unchecked(user)).await.ok().flatten().ok_or_else(|| "Telegram has not told this account about that person yet".to_string())?;
    let mut account = cx.shared.lock().await;
    let (g, p) = cx.wire.dh_config(&mut account.saved).await?;
    let (a, g_a) = dh_pair(g, &p);
    let made = handle
        .client
        .invoke(&tl::functions::messages::RequestEncryption { user_id: peer.into(), random_id: rand::random(), g_a })
        .await
        .map_err(|e| match &e {
            InvocationError::Rpc(r) if r.name == "USER_IS_BOT" => "A bot cannot have a secret chat".to_string(),
            InvocationError::Rpc(r) if r.name == "USER_PRIVACY_RESTRICTED" => "Their privacy settings do not let you start a secret chat".to_string(),
            _ => explain(&e),
        })?;
    let (id, hash) = match made {
        tl::enums::EncryptedChat::Waiting(w) => (w.id, w.access_hash),
        tl::enums::EncryptedChat::Chat(c) => (c.id, c.access_hash),
        _ => return Err("Telegram did not start the secret chat".to_string()),
    };
    let mut chat = Chat::new(id, hash, user, true, Stage::Waiting { a: hex::encode(&a) });
    // Kept before anything else is asked: without the exponent the chat cannot be had once they accept.
    account.saved.chats.insert(id, chat.clone());
    account.keep();
    let buffer = buffer_for(&cx, &mut chat).await;
    note(&cx, &buffer, "Waiting for them to accept this secret chat. It works only on the device that accepts it, and only here on this side.");
    account.saved.chats.insert(id, chat);
    account.keep();
    Ok(buffer.id)
}

/// Tells the other side what this one can read, which is the first thing either says in a chat.
async fn say_layer(cx: &Ctx, account: &mut Account, id: i32) {
    if let Err(e) = post_service(cx, account, id, Action::NotifyLayer(secret::LAYER)).await {
        tracing::warn!("telegram[{}]: telling a secret chat what moho can read: {e}", cx.account_id);
    }
}

/// Answers somebody's ask: accepting works out the key and opens the conversation; declining ends it.
pub async fn answer(state: &AppState, account_id: &str, remote: &str, accept: bool) -> Result<Option<String>, String> {
    let handle = handle_of(state, account_id)?;
    let cx = Ctx::new(state, account_id, &handle);
    let id: i32 = remote.strip_prefix(PREFIX).unwrap_or(remote).parse().map_err(|_| "that is not a secret chat".to_string())?;
    let mut account = cx.shared.lock().await;
    let mut chat = account.saved.chats.get(&id).cloned().ok_or_else(|| "that ask is no longer there".to_string())?;
    let Stage::Requested { g_a } = chat.stage.clone() else { return Err("that secret chat was already answered".to_string()) };
    let taken_down = |account: &mut Account| {
        account.saved.chats.remove(&id);
        account.keep();
        announce_requests(&cx, &account.saved, &HashMap::new());
    };
    if !accept {
        if let Outcome::Unsure(why) = cx.wire.discard(id, true).await {
            return Err(why);
        }
        taken_down(&mut account);
        return Ok(None);
    }
    let (g, p) = cx.wire.dh_config(&mut account.saved).await?;
    let g_a = hex::decode(g_a).unwrap_or_default();
    if !secret::good_public(&g_a, &p) {
        let _ = cx.wire.discard(id, true).await;
        taken_down(&mut account);
        return Err("Their key does not check out, so the secret chat was turned down".to_string());
    }
    let (b, g_b) = dh_pair(g, &p);
    let key = secret::power(&g_a, &b, &p);
    let accepted = handle.client.invoke(&tl::functions::messages::AcceptEncryption { peer: input_chat(&chat), g_b, key_fingerprint: secret::fingerprint(&key) }).await;
    match accepted {
        Ok(tl::enums::EncryptedChat::Chat(c)) => chat.access_hash = c.access_hash,
        Ok(_) => {}
        Err(e) => {
            let (over, why) = match &e {
                InvocationError::Rpc(r) if r.name == "ENCRYPTION_ALREADY_ACCEPTED" => (true, "Another of your devices accepted it already".to_string()),
                InvocationError::Rpc(r) if r.name == "ENCRYPTION_ALREADY_DECLINED" || r.name == "ENCRYPTION_DECLINED" => (true, "They took the ask back".to_string()),
                _ => (false, explain(&e)),
            };
            if over {
                taken_down(&mut account);
            }
            return Err(why);
        }
    }
    chat.use_key(&key, now());
    chat.stage = Stage::Ready;
    account.saved.chats.insert(id, chat.clone());
    account.keep();
    let buffer = buffer_for(&cx, &mut chat).await;
    account.saved.chats.insert(id, chat);
    note(&cx, &buffer, "Secret chat started. Messages are encrypted end to end and kept only on this device.");
    say_layer(&cx, &mut account, id).await;
    announce_requests(&cx, &account.saved, &HashMap::new());
    Ok(Some(buffer.id))
}

/// Ends a secret chat on both sides, and deletes what is kept of it.
pub async fn end(state: &AppState, buffer: &Buffer) -> Result<(), String> {
    let (cx, id) = Ctx::chat(state, buffer)?;
    let mut account = cx.shared.lock().await;
    if account.saved.chats.contains_key(&id) {
        if let Outcome::Unsure(why) = cx.wire.discard(id, true).await {
            return Err(why);
        }
    }
    account.saved.chats.remove(&id);
    account.waiting.remove(&id);
    clear(state, &mut account, id, buffer);
    account.keep();
    Ok(())
}

/// Forgets an account's secret chats, on its removal and on a new sign-in: they were made under the sign-in that is
/// gone, and nothing can be sent in them any more. What is still running with them writes nothing after this.
pub async fn forget(account_id: &str, user_id: i64) {
    workers().lock().unwrap_or_else(|e| e.into_inner()).remove(account_id);
    let shared = accounts().lock().unwrap_or_else(|e| e.into_inner()).remove(account_id);
    let path = match shared {
        Some(shared) => {
            let mut account = shared.lock().await;
            account.gone = true;
            account.saved = Saved::default();
            account.waiting.clear();
            account.path.clone()
        }
        None => secret::path_for(user_id),
    };
    if let Err(e) = std::fs::remove_file(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!("telegram: deleting {}: {e}", path.display());
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Sending.

/// How long to wait before each go at a message Telegram did not answer about.
#[cfg(not(test))]
const GOES: [Duration; 3] = [Duration::ZERO, Duration::from_secs(1), Duration::from_secs(3)];
#[cfg(test)]
const GOES: [Duration; 2] = [Duration::ZERO, Duration::ZERO];

/// Encrypts one layered message and hands it to Telegram, more than once if there is no answer: under one id it has it
/// once.
async fn transmit(cx: &Ctx, chat: &Chat, random_id: i64, layered: &[u8], kind: &Kind) -> Outcome {
    let mut last = Outcome::Unsure(NOT_REACHED.to_string());
    for wait in GOES {
        tokio::time::sleep(wait).await;
        last = cx.wire.send(chat, random_id, secret::encrypt(&chat.key_bytes(), chat.x_out(), layered), kind.clone()).await;
        if !matches!(last, Outcome::Unsure(_)) {
            break;
        }
    }
    if let Outcome::Unsure(e) | Outcome::Refused(e) | Outcome::NotNow(e) = &last {
        tracing::warn!("telegram[{}]: sending in secret chat {}: {e}", cx.account_id, chat.id);
    }
    last
}

/// A message already sent, to be sent again: its id, its bytes and how it goes. A file Telegram gave no name for
/// cannot be, so its place is taken by its deletion, which keeps the numbers whole.
fn again(chat: &mut Chat, raw: i32) -> Option<(i64, Vec<u8>, Kind)> {
    let message = secret::decode(&chat.sent_bytes(raw)?).ok()?.message;
    let id = message.random_id().unwrap_or_else(rand::random);
    let kind = match &message {
        Decrypted::Message { media: Some(_), .. } => match chat.sent_files.get(&raw) {
            Some((id, access_hash)) => Kind::File(tl::types::InputEncryptedFile { id: *id, access_hash: *access_hash }.into()),
            None => {
                chat.scrub(id);
                Kind::Service
            }
        },
        Decrypted::Message { .. } => Kind::Text,
        _ => Kind::Service,
    };
    Some((id, chat.sent_bytes(raw)?, kind))
}

/// Sends again, in order, what Telegram never answered about. True when nothing is left.
async fn flush(cx: &Ctx, account: &mut Account, id: i32) -> bool {
    loop {
        let Some(chat) = account.saved.chats.get_mut(&id).filter(|c| c.stage == Stage::Ready) else { return false };
        let Some(raw) = chat.unsent.first().copied() else { return true };
        let Some((random_id, layered, kind)) = again(chat, raw) else {
            chat.unsent.remove(&raw);
            continue;
        };
        let outcome = transmit(cx, chat, random_id, &layered, &kind).await;
        match outcome {
            Outcome::Taken { .. } | Outcome::Twice => {
                chat.unsent.remove(&raw);
                account.keep();
            }
            Outcome::Over => {
                over(cx, account, id, "The secret chat was ended.");
                return false;
            }
            // Its number is taken by now, so something has to go under it.
            Outcome::Refused(_) if kind != Kind::Service => {
                chat.scrub(random_id);
                account.keep();
            }
            Outcome::Refused(_) | Outcome::NotNow(_) | Outcome::Unsure(_) => return false,
        }
    }
}

/// Numbers a message and sends it. `Ok` is when it was sent, by Telegram's clock.
///
/// The exchange's own messages (`service`) are queued when Telegram cannot be reached, since the chat depends on them;
/// what a person says is refused before it is numbered, so that they can say it again.
async fn post(cx: &Ctx, account: &mut Account, id: i32, message: Decrypted, file: Option<tl::enums::InputEncryptedFile>) -> Result<i64, String> {
    let service = matches!(message, Decrypted::Service { .. });
    account.ready(id)?;
    let clear = flush(cx, account, id).await;
    // It may have been ended by that.
    let chat = account.ready(id)?;
    if !clear && !service {
        return Err(NOT_REACHED.to_string());
    }
    let random_id = message.random_id().unwrap_or_default();
    let raw = chat.out_raw;
    let layered = chat.next_out(message);
    chat.unsent.insert(raw);
    let chat = chat.clone();
    account.keep();
    if !clear {
        return Ok(now());
    }
    let kind = match file {
        Some(file) => Kind::File(file),
        None if service => Kind::Service,
        None => Kind::Text,
    };
    let outcome = transmit(cx, &chat, random_id, &layered, &kind).await;
    let chat = account.ready(id)?;
    let done = match outcome {
        Outcome::Taken { date, file } => {
            chat.unsent.remove(&raw);
            chat.sent_files.extend(file.map(|f| (raw, f)));
            Ok(date)
        }
        Outcome::Twice => {
            chat.unsent.remove(&raw);
            Ok(now())
        }
        Outcome::Over => {
            over(cx, account, id, "The secret chat was ended.");
            return Err(ENDED.to_string());
        }
        Outcome::Refused(why) => {
            chat.take_back();
            Err(why)
        }
        Outcome::NotNow(_) if service => Ok(now()),
        Outcome::NotNow(why) => {
            chat.take_back();
            Err(why)
        }
        // A file's place is given up: only its upload could name it, and that does not last.
        Outcome::Unsure(_) if matches!(kind, Kind::File(_)) => Err("Telegram did not answer, so that file may not have arrived".to_string()),
        Outcome::Unsure(_) => Ok(now()),
    };
    account.keep();
    done
}

async fn post_service(cx: &Ctx, account: &mut Account, id: i32, action: Action) -> Result<i64, String> {
    post(cx, account, id, Decrypted::Service { random_id: rand::random(), action }, None).await
}

/// Says one message, as text with formatting, perhaps answering another.
pub async fn send_text(state: &AppState, buffer: &Buffer, body: &str, reply_to: Option<&str>) -> Result<(), String> {
    let (cx, id) = Ctx::chat(state, buffer)?;
    say(&cx, id, buffer, body, reply_to).await
}

async fn say(cx: &Ctx, id: i32, buffer: &Buffer, body: &str, reply_to: Option<&str>) -> Result<(), String> {
    let (text, entities) = super::send::checked(body)?;
    let mut account = cx.shared.lock().await;
    let ttl = account.ready(id)?.ttl;
    let random_id: i64 = rand::random();
    let reply = reply_to.and_then(|r| r.parse::<i64>().ok());
    let date = post(cx, &mut account, id, Decrypted::Message { random_id, ttl, text: text.clone(), media: None, entities: entities.clone(), reply_to: reply, silent: false }, None).await?;
    let html = super::messages::entities_html(&text, &entities).filter(|h| !h.is_empty());
    record(cx, &mut account, id, buffer, Line { mine: true, random_id, text: &text, html, reply_to: reply, attachments: Vec::new(), date, ttl });
    rekey_if_due(cx, &mut account, id).await;
    Ok(())
}

/// A file as a secret chat carries it: how it is described to the other side, and how it is drawn here.
fn media_of(bytes: &[u8], name: &str, mime: &str, voice: Option<f64>, key: &[u8; 32], iv: &[u8; 32], caption: &str) -> (Media, Attachment) {
    let drawn = mime.starts_with("image/").then(|| imagesize::blob_size(bytes).ok()).flatten().map(|s| (s.width as i32, s.height as i32));
    let mut attachment = Attachment {
        kind: super::media::kind_of_mime(mime).into(),
        mimetype: Some(mime.to_string()),
        filename: Some(name.to_string()),
        size: Some(bytes.len() as u64),
        width: drawn.map(|d| d.0 as u32),
        height: drawn.map(|d| d.1 as u32),
        ..Default::default()
    };
    let (key, iv, caption, size) = (key.to_vec(), iv.to_vec(), caption.to_string(), bytes.len() as i64);
    if let Some((w, h)) = drawn.filter(|_| mime == "image/jpeg" && bytes.len() <= PHOTO_MAX) {
        return (Media::Photo { thumb: Vec::new(), w, h, size, key, iv, caption }, attachment);
    }
    let mut attributes: Vec<tl::enums::DocumentAttribute> = Vec::new();
    if let Some(seconds) = voice {
        attributes.push(tl::types::DocumentAttributeAudio { voice: true, duration: seconds.round() as i32, title: None, performer: None, waveform: None }.into());
        attachment.kind = "audio".into();
        attachment.voice = true;
        attachment.duration_secs = Some(seconds);
    } else {
        attributes.push(tl::types::DocumentAttributeFilename { file_name: name.to_string() }.into());
    }
    if let Some((w, h)) = drawn {
        attributes.push(tl::types::DocumentAttributeImageSize { w, h }.into());
    }
    (Media::Document { thumb: Vec::new(), mime: mime.to_string(), size, key, iv, attributes, caption }, attachment)
}

/// Uploads a file encrypted with a key of its own.
async fn upload(handle: &Handle, path: &str, bytes: &[u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<tl::enums::InputEncryptedFile, String> {
    use std::io::Write;
    let sealed = secret::encrypt_file(bytes, key, iv);
    // From a private file of its own: the library uploads from a path.
    let tmp = std::env::temp_dir().join(format!("moho-secret-{}.bin", rand::random::<u64>()));
    let written = crate::secure::create_private_file(&tmp).map_err(|e| e.to_string()).and_then(|mut f| f.write_all(&sealed).map_err(|e| e.to_string()));
    let uploaded = match written {
        Ok(()) => handle.client.upload_file(&tmp).await.map_err(|e| format!("could not upload {path}: {e}")),
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_file(&tmp);
    let key_fingerprint = secret::file_fingerprint(key, iv);
    Ok(match uploaded?.raw {
        tl::enums::InputFile::File(f) => tl::types::InputEncryptedFileUploaded { id: f.id, parts: f.parts, md5_checksum: f.md5_checksum, key_fingerprint }.into(),
        tl::enums::InputFile::Big(f) => tl::types::InputEncryptedFileBigUploaded { id: f.id, parts: f.parts, key_fingerprint }.into(),
        _ => return Err("Telegram would not take that file".to_string()),
    })
}

/// Sends files, each encrypted with a key of its own and uploaded as such, with the caption on the first.
pub async fn send_files(state: &AppState, buffer: &Buffer, caption: &str, files: &[(String, bool)], reply_to: Option<&str>) -> Result<(), String> {
    let (cx, id) = Ctx::chat(state, buffer)?;
    let (text, entities) = if caption.trim().is_empty() { (String::new(), Vec::new()) } else { super::send::checked(caption)? };
    let units = text.encode_utf16().count();
    if units > CAPTION_MAX {
        return Err(format!("A caption can be at most {CAPTION_MAX} characters, and this has {units}"));
    }
    for (i, (path, _spoiler)) in files.iter().enumerate() {
        let first = i == 0;
        let words = if first { (text.as_str(), entities.as_slice()) } else { ("", [].as_slice()) };
        send_file(&cx, id, buffer, path, words, None, reply_to.filter(|_| first)).await?;
    }
    Ok(())
}

/// Sends a recording as a voice message.
pub async fn send_voice(state: &AppState, buffer: &Buffer, path: &std::path::Path, seconds: f64) -> Result<(), String> {
    let (cx, id) = Ctx::chat(state, buffer)?;
    send_file(&cx, id, buffer, &path.to_string_lossy(), ("", &[]), Some(seconds.max(0.0)), None).await
}

async fn send_file(cx: &Ctx, id: i32, buffer: &Buffer, path: &str, (caption, entities): (&str, &[tl::enums::MessageEntity]), voice: Option<f64>, reply_to: Option<&str>) -> Result<(), String> {
    cx.shared.lock().await.ready(id)?;
    let handle = handle_of(&cx.state, &cx.account_id)?;
    let bytes = tokio::fs::read(path).await.map_err(|e| format!("could not read {path}: {e}"))?;
    let name = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
    let mime = if voice.is_some() { "audio/ogg" } else { crate::backend::stoat::send::content_type_of(&name) };
    let (key, iv) = secret::file_key();
    let (media, mut attachment) = media_of(&bytes, &name, mime, voice, &key, &iv, caption);
    // Outside the lock: an upload takes as long as it takes, and has no number yet.
    let file = upload(&handle, path, &bytes, &key, &iv).await?;
    let mut account = cx.shared.lock().await;
    let ttl = account.ready(id)?.ttl;
    let random_id: i64 = rand::random();
    let reply = reply_to.and_then(|r| r.parse::<i64>().ok());
    // The words are the media's caption, and the formatting is about them: the message's own text stays empty.
    let message = Decrypted::Message { random_id, ttl, text: String::new(), media: Some(media), entities: entities.to_vec(), reply_to: reply, silent: false };
    let date = post(cx, &mut account, id, message, Some(file)).await?;
    // What was sent is kept as it is here, without fetching it back.
    let cached = format!("{}full.{}", file_prefix(cx.own().user_id, id, Some(random_id)), super::media::extension_of(Some(&name), Some(mime)));
    if let Err(e) = crate::files::keep_now(&crate::media_cache::dir(super::media::MEDIA).join(&cached), &bytes) {
        tracing::warn!("telegram: keeping what was sent in a secret chat: {e}");
    }
    attachment.path = Some(super::media::local(super::media::MEDIA, &cached));
    let html = super::messages::entities_html(caption, entities).filter(|h| !h.is_empty());
    record(cx, &mut account, id, buffer, Line { mine: true, random_id, text: caption, html, reply_to: reply, attachments: vec![attachment], date, ttl });
    rekey_if_due(cx, &mut account, id).await;
    Ok(())
}

/// Deletes a message on both sides.
pub async fn delete(state: &AppState, buffer: &Buffer, msg_id: &str) -> Result<(), String> {
    let random_id: i64 = msg_id.parse().map_err(|_| "that message cannot be deleted".to_string())?;
    let (cx, id) = Ctx::chat(state, buffer)?;
    let mut account = cx.shared.lock().await;
    // In a chat that is over there is nobody to tell.
    if account.saved.chats.contains_key(&id) {
        post_service(&cx, &mut account, id, Action::Delete(vec![random_id])).await?;
    }
    expunge(state, &mut account, id, &buffer.id, random_id);
    account.keep();
    Ok(())
}

/// Sets how long messages last after they are read; 0 is for good.
pub async fn set_timer(state: &AppState, buffer: &Buffer, seconds: i32) -> Result<(), String> {
    if !(0..=7 * 24 * 3600).contains(&seconds) {
        return Err("A timer is up to a week".to_string());
    }
    let (cx, id) = Ctx::chat(state, buffer)?;
    let mut account = cx.shared.lock().await;
    post_service(&cx, &mut account, id, Action::SetTtl(seconds)).await?;
    account.ready(id)?.ttl = seconds;
    account.keep();
    note(&cx, buffer, &timer_words("You", seconds));
    Ok(())
}

fn timer_words(who: &str, seconds: i32) -> String {
    if seconds <= 0 {
        return format!("{who} turned the self-destruct timer off");
    }
    let (n, unit) = match seconds {
        s if s < 60 => (s, "second"),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86400 => (s / 3600, "hour"),
        s => (s / 86400, "day"),
    };
    let plural = if n == 1 { "" } else { "s" };
    format!("{who} set messages to disappear {n} {unit}{plural} after they are read")
}

pub async fn typing(state: &AppState, buffer: &Buffer) -> Result<(), String> {
    let handle = handle_of(state, &buffer.account_id)?;
    let (cx, id) = Ctx::chat(state, buffer)?;
    let peer = input_chat(cx.shared.lock().await.ready(id)?);
    handle.client.invoke(&tl::functions::messages::SetEncryptedTyping { peer, typing: true }).await.map(drop).map_err(|e| explain(&e))
}

/// Says the conversation was read, and starts the timers of what was read.
pub async fn mark_read(state: &AppState, buffer: &Buffer) -> Result<(), String> {
    state.runtime.set_buffer_unread(state, &buffer.id, 0, 0);
    let (cx, id) = Ctx::chat(state, buffer)?;
    let mut account = cx.shared.lock().await;
    // What is on the screen now, whatever became of the chat it came in.
    let looked_at = start_timers(&cx, &mut account, now(), |t| t.chat == id && !t.mine);
    let Ok(chat) = account.ready(id) else { return Ok(()) };
    let (peer, up_to) = (input_chat(chat), chat.last_date);
    if up_to > chat.read_date {
        // Up to the newest one here, by Telegram's clock: this machine's may be ahead, and would claim what is still
        // on its way.
        let handle = handle_of(state, &buffer.account_id)?;
        handle.client.invoke(&tl::functions::messages::ReadEncryptedHistory { peer, max_date: up_to as i32 }).await.map_err(|e| explain(&e))?;
        account.ready(id)?.read_date = up_to;
        account.keep();
    }
    // Media with a timer is said to have been looked at by name, which is what starts it on the other side.
    if !looked_at.is_empty() {
        let _ = post_service(&cx, &mut account, id, Action::Read(looked_at)).await;
    }
    Ok(())
}

/// The safety picture both people compare, and the timer, for the conversation's settings.
pub async fn info(state: &AppState, buffer: &Buffer) -> Result<serde_json::Value, String> {
    let (cx, id) = Ctx::chat(state, buffer)?;
    let account = cx.shared.lock().await;
    let chat = account.saved.chats.get(&id).ok_or(ENDED)?;
    Ok(json!({
        "ready": chat.stage == Stage::Ready,
        "timer": chat.ttl,
        "fingerprint": chat.visual(),
        "layer": chat.layer,
    }))
}

// ---------------------------------------------------------------------------------------------------------------
// Deleting, and the self-destruct timers.

/// What the files of a chat, or of one message in it, are called in the media cache.
fn file_prefix(own: i64, chat: i32, message: Option<i64>) -> String {
    match message {
        Some(id) => format!("tsec_{own}_{chat}_{}_", id as u64),
        None => format!("tsec_{own}_{chat}_"),
    }
}

/// Deletes the files a chat or a message brought, and the keys to them.
fn erase_files(account: &mut Account, chat: i32, message: Option<i64>) {
    let prefix = file_prefix(account.own, chat, message);
    account.saved.files.retain(|name, _| !name.starts_with(&prefix));
    let Ok(dir) = std::fs::read_dir(crate::media_cache::dir(super::media::MEDIA)) else { return };
    for entry in dir.flatten() {
        if entry.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
            if let Err(e) = std::fs::remove_file(entry.path()) {
                tracing::warn!("telegram: deleting a secret chat's file: {e}");
            }
        }
    }
}

/// Deletes a message and everything of it: the row, its files and their keys, its timer, and the copy kept for a resend.
fn expunge(state: &AppState, account: &mut Account, chat: i32, buffer_id: &str, random_id: i64) {
    state.runtime.delete_message(state, buffer_id, &random_id.to_string());
    erase_files(account, chat, Some(random_id));
    account.saved.timers.retain(|t| t.chat != chat || t.id != random_id);
    if let Some(chat) = account.saved.chats.get_mut(&chat) {
        chat.scrub(random_id);
    }
}

/// Deletes everything said in a chat.
fn clear(state: &AppState, account: &mut Account, chat: i32, buffer: &Buffer) {
    // Each by name, so that a window showing them takes them down.
    loop {
        let some = state.store.get_backlog(&buffer.id, 0, 500).unwrap_or_default();
        if some.is_empty() {
            break;
        }
        for m in &some {
            state.runtime.delete_message(state, &buffer.id, &m.id);
        }
        // Rows that cannot be deleted by name are not asked for again and again.
        if some.iter().any(|m| state.store.get_message(&buffer.id, &m.id).ok().flatten().is_some()) {
            break;
        }
    }
    if let Err(e) = state.store.forget_buffer(&buffer.id) {
        tracing::warn!("telegram: clearing a secret chat: {e:#}");
    }
    erase_files(account, chat, None);
    account.saved.timers.retain(|t| t.chat != chat);
    if let Some(chat) = account.saved.chats.get_mut(&chat) {
        let ids: Vec<i64> = chat.sent.iter().filter_map(|(_, b)| secret::decode(&hex::decode(b).ok()?).ok()?.message.random_id()).collect();
        ids.into_iter().for_each(|id| chat.scrub(id));
    }
}

/// Starts the timers of messages that were just read, counting from `from`. Answers which of them were media sent
/// by the other side.
fn start_timers(cx: &Ctx, account: &mut Account, from: i64, read: impl Fn(&Timer) -> bool) -> Vec<i64> {
    let mut looked_at = Vec::new();
    let mut any = false;
    for timer in account.saved.timers.iter_mut().filter(|t| t.ends.is_none() && read(t)) {
        timer.ends = Some(from.saturating_add(i64::from(timer.seconds.max(1))));
        any = true;
        arm(&cx.state, &cx.shared, timer);
        if timer.media && !timer.mine {
            looked_at.push(timer.id);
        }
    }
    if any {
        account.keep();
    }
    looked_at
}

/// Waits for a timer to run out, and deletes its message then. One that ran out while moho was closed goes at once.
fn arm(state: &AppState, shared: &Shared, timer: &Timer) {
    let Some(ends) = timer.ends else { return };
    let (state, shared, chat, buffer, id) = (state.clone(), shared.clone(), timer.chat, timer.buffer.clone(), timer.id);
    tokio::spawn(async move {
        // By the clock on the wall, looked at now and then: a machine that slept has not counted that time.
        while now() < ends {
            tokio::time::sleep(Duration::from_secs((ends - now()).clamp(1, 60) as u64)).await;
        }
        let mut account = shared.lock().await;
        if account.saved.timers.iter().any(|t| t.chat == chat && t.id == id && t.ends.is_some()) {
            expunge(&state, &mut account, chat, &buffer, id);
            account.keep();
        }
    });
}

/// Takes the running timers up again when moho starts, whether or not the account can be connected.
pub async fn resume(state: &AppState, account_id: &str, user_id: i64) {
    let shared = shared_of(account_id, user_id);
    let account = shared.lock().await;
    account.saved.timers.iter().for_each(|t| arm(state, &shared, t));
}

/// Takes up what is left of the last connection: asks waiting for an answer, messages Telegram never answered about,
/// and gaps still open.
pub async fn connected(state: &AppState, account_id: &str, handle: &Handle) {
    let cx = Ctx::new(state, account_id, handle);
    let _ = requests(state, account_id).await;
    let mut account = cx.shared.lock().await;
    let ids: Vec<i32> = account.saved.chats.values().filter(|c| c.stage == Stage::Ready).map(|c| c.id).collect();
    for id in ids {
        take_up(&cx, &mut account, id).await;
    }
}

async fn take_up(cx: &Ctx, account: &mut Account, id: i32) {
    flush(cx, account, id).await;
    ask_for_gap(cx, account, id).await;
    rekey_if_due(cx, account, id).await;
}

// ---------------------------------------------------------------------------------------------------------------
// Recording.

/// One message as it is written into the conversation.
struct Line<'a> {
    mine: bool,
    random_id: i64,
    text: &'a str,
    html: Option<String>,
    reply_to: Option<i64>,
    attachments: Vec<Attachment>,
    date: i64,
    ttl: i32,
}

fn record(cx: &Ctx, account: &mut Account, chat: i32, buffer: &Buffer, line: Line) {
    let id = line.random_id.to_string();
    let reply = line.reply_to.and_then(|r| cx.state.store.get_message(&buffer.id, &r.to_string()).ok().flatten()).map(|m| ReplyPreview { id: m.id.clone(), from: m.from.clone(), body: m.body.chars().take(200).collect(), ..Default::default() });
    let (from, sender) = if line.mine { (cx.own().name.clone(), Some(cx.own().user_id.to_string())) } else { (who(buffer).to_string(), None) };
    let media = !line.attachments.is_empty();
    cx.state.runtime.record_message_at(&cx.state, &cx.account_id, &buffer.name, &buffer.kind, &from, line.text, false, "chat", reply, Some(id), false, None, Vec::new(), line.attachments, sender, Some(line.date), line.html, None);
    if line.ttl > 0 && !account.saved.timers.iter().any(|t| t.chat == chat && t.id == line.random_id) {
        account.saved.timers.push(Timer { chat, buffer: buffer.id.clone(), id: line.random_id, mine: line.mine, media, sent: line.date, seconds: line.ttl, ends: None });
        account.keep();
    }
}

/// What a received message carries, as attachments and words; a file is fetched and decrypted when it is first looked
/// at.
fn attachments_of(saved: &mut Saved, own: i64, chat: i32, random_id: i64, media: &Media, file: Option<&HeldFile>) -> (Vec<Attachment>, String) {
    let base = file_prefix(own, chat, Some(random_id));
    let thumb_of = |thumb: &[u8]| -> Option<String> {
        if thumb.is_empty() {
            return None;
        }
        let name = format!("{base}thumb.jpg");
        crate::files::keep_now(&crate::media_cache::dir(super::media::MEDIA).join(&name), thumb).ok()?;
        Some(super::media::local(super::media::MEDIA, &name))
    };
    let mut remember = |name: &str, key: &[u8], iv: &[u8], size: i64| -> Result<(), &'static str> {
        let f = file.ok_or("[A file that did not come with its message]")?;
        // The spec's own check, that the key is the one the file was uploaded with.
        if key.len() != 32 || iv.len() != 32 || secret::file_fingerprint(key, iv) != f.fingerprint {
            return Err("[A file whose key does not check out]");
        }
        // The size is the other side's word: no more than Telegram has of it.
        let size = size.clamp(0, f.size.max(0));
        saved.files.insert(name.to_string(), secret::SavedFile { id: f.id, access_hash: f.access_hash, dc_id: f.dc_id, size, key: hex::encode(key), iv: hex::encode(iv) });
        Ok(())
    };
    let with = |label: &str, caption: &str| [label, caption].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
    match media {
        Media::Photo { thumb, w, h, size, key, iv, caption } => {
            let name = format!("{base}full.jpg");
            if let Err(why) = remember(&name, key, iv, *size) {
                return (Vec::new(), with(why, caption));
            }
            (
                vec![Attachment {
                    kind: "image".into(),
                    mimetype: Some("image/jpeg".into()),
                    filename: Some("photo.jpg".into()),
                    size: u64::try_from(*size).ok(),
                    width: u32::try_from(*w).ok(),
                    height: u32::try_from(*h).ok(),
                    path: Some(super::media::local(super::media::MEDIA, &name)),
                    thumbnail_path: thumb_of(thumb),
                    ..Default::default()
                }],
                caption.clone(),
            )
        }
        Media::Document { thumb, mime, size, key, iv, attributes, caption } => {
            use tl::enums::DocumentAttribute as A;
            let file_name = attributes.iter().find_map(|a| match a {
                A::Filename(f) => Some(f.file_name.clone()).filter(|n| !n.is_empty()),
                _ => None,
            });
            let ext = super::media::extension_of(file_name.as_deref(), Some(mime));
            let name = format!("{base}full.{ext}");
            if let Err(why) = remember(&name, key, iv, *size) {
                return (Vec::new(), with(why, caption));
            }
            let (w, h) = attributes
                .iter()
                .find_map(|a| match a {
                    A::ImageSize(s) => Some((s.w, s.h)),
                    A::Video(v) => Some((v.w, v.h)),
                    _ => None,
                })
                .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)))
                .unzip();
            let audio = attributes.iter().find_map(|a| match a {
                A::Audio(a) => Some(a),
                _ => None,
            });
            let duration = attributes.iter().find_map(|a| match a {
                A::Audio(a) => Some(f64::from(a.duration)),
                A::Video(v) => Some(v.duration),
                _ => None,
            });
            (
                vec![Attachment {
                    kind: if audio.is_some() { "audio".into() } else { super::media::kind_of_mime(mime).into() },
                    mimetype: Some(mime.clone()),
                    filename: Some(file_name.unwrap_or_else(|| super::media::made_up_name(mime))),
                    size: u64::try_from(*size).ok(),
                    width: w,
                    height: h,
                    duration_secs: duration,
                    voice: audio.is_some_and(|a| a.voice),
                    path: Some(super::media::local(super::media::MEDIA, &name)),
                    thumbnail_path: thumb_of(thumb),
                    ..Default::default()
                }],
                caption.clone(),
            )
        }
        Media::External { attributes, .. } => {
            let emoji = attributes.iter().find_map(|a| match a {
                tl::enums::DocumentAttribute::Sticker(s) => Some(s.alt.clone()).filter(|e| !e.is_empty()),
                _ => None,
            });
            (Vec::new(), format!("[Sticker{}]", emoji.map(|e| format!(" {e}")).unwrap_or_default()))
        }
        Media::Geo { lat, long } => (Vec::new(), format!("📍 https://www.openstreetmap.org/?mlat={lat}&mlon={long}")),
        Media::Venue { lat, long, title, address } => (Vec::new(), format!("📍 {title}, {address} https://www.openstreetmap.org/?mlat={lat}&mlon={long}")),
        Media::Contact { phone, first, last } => (Vec::new(), format!("👤 {first} {last} {phone}")),
        Media::WebPage { url } => (Vec::new(), url.clone()),
        Media::Unknown => (Vec::new(), CANNOT_SHOW.to_string()),
    }
}

const CANNOT_SHOW: &str = "[Something this version of moho cannot show]";

/// Fetches and decrypts a received file the first time it is looked at (the media cache asks).
pub async fn restore(state: &AppState, name: &str, path: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let base = name.strip_prefix("tsec_").ok_or_else(|| anyhow::anyhow!("not a secret chat's file"))?;
    let account_id = format!("telegram:{}", base.split('_').next().unwrap_or(""));
    let handle = handle_of(state, &account_id).map_err(anyhow::Error::msg)?;
    let shared = shared_of(&account_id, handle.own.user_id);
    let (known_as, file) = held(&shared.lock().await.saved.files, name).ok_or_else(|| anyhow::anyhow!("moho does not know that file"))?;
    let size = usize::try_from(file.size)?;
    let location = Location(tl::types::InputEncryptedFileLocation { id: file.id, access_hash: file.access_hash }.into(), file.dc_id);
    let mut download = handle.client.iter_download(&location);
    let mut bytes = Vec::new();
    while let Some(chunk) = download.next().await.map_err(|e| anyhow::anyhow!(explain(&e)))? {
        bytes.extend(chunk);
        anyhow::ensure!(bytes.len() <= size.saturating_add(PADDING), "Telegram sent more than the file is");
    }
    anyhow::ensure!(bytes.len() >= size, "Telegram sent only part of the file");
    let plain = secret::decrypt_file(bytes, &hex::decode(&file.key)?, &hex::decode(&file.iv)?, size)?;
    // Deleted (its timer ran out, say) while it was on its way: it is not written after all.
    let account = shared.lock().await;
    anyhow::ensure!(account.saved.files.contains_key(&known_as), "that message is gone");
    crate::files::keep_now(path, &plain)?;
    Ok(path.to_path_buf())
}

/// More than an encrypted file is ever padded by.
const PADDING: usize = 4096;

/// What is known of a file by the name it has in the cache, and the name it is known by. One that came before the caches
/// stopped keeping every ending is known by the name it had then.
fn held(files: &std::collections::BTreeMap<String, secret::SavedFile>, name: &str) -> Option<(String, secret::SavedFile)> {
    let found = files.get_key_value(name).or_else(|| files.iter().find(|(kept, _)| crate::files::current_name(kept) == name))?;
    Some((found.0.clone(), found.1.clone()))
}

/// An encrypted file, as something the library can download. It is told no size: what the message gives is the file's
/// own, and what Telegram has is padded past it to a multiple of 16.
struct Location(tl::enums::InputFileLocation, i32);

impl grammers_client::media::Downloadable for Location {
    fn to_raw_input_location(&self) -> Option<tl::enums::InputFileLocation> {
        Some(self.0.clone())
    }
    fn size(&self) -> Option<usize> {
        None
    }
    fn dc_id(&self) -> Option<i32> {
        Some(self.1)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// What Telegram sends: updates, in order.

type Job = (Handle, tl::enums::Update);

fn workers() -> &'static std::sync::Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Job>>> {
    static W: OnceLock<std::sync::Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<Job>>>> = OnceLock::new();
    W.get_or_init(Default::default)
}

/// Takes an update about secret chats, to be handled after the ones before it.
pub fn update(state: &AppState, account_id: &str, handle: &Handle, update: &tl::enums::Update) {
    use tl::enums::Update as U;
    if !matches!(update, U::Encryption(_) | U::NewEncryptedMessage(_) | U::EncryptedChatTyping(_) | U::EncryptedMessagesRead(_)) {
        return;
    }
    let mut all = workers().lock().unwrap_or_else(|e| e.into_inner());
    let sender = all.entry(account_id.to_string()).or_insert_with(|| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let (state, account_id) = (state.clone(), account_id.to_string());
        // The account's chats as they are now: if it is removed, what is still queued finds nothing and keeps nothing.
        let shared = shared_of(&account_id, handle.own.user_id);
        tokio::spawn(async move {
            while let Some((handle, update)) = rx.recv().await {
                let cx = Ctx { state: state.clone(), account_id: account_id.clone(), wire: Wire::Telegram(handle.clone()), shared: shared.clone() };
                handle_one(&cx, &handle, update).await;
            }
        });
        tx
    });
    let _ = sender.send((handle.clone(), update.clone()));
}

async fn handle_one(cx: &Ctx, handle: &Handle, update: tl::enums::Update) {
    use tl::enums::Update as U;
    match update {
        U::Encryption(u) => chat_changed(cx, u.chat).await,
        U::NewEncryptedMessage(u) => {
            arrived(cx, u.message).await;
            // Telegram may let go of what has been had.
            if u.qts > 0 {
                let _ = handle.client.invoke(&tl::functions::messages::ReceivedQueue { max_qts: u.qts }).await;
            }
        }
        U::EncryptedChatTyping(u) => {
            if let Some(buffer) = cx.buffer(u.chat_id) {
                super::updates::say_typing(&cx.state, &cx.account_id, &buffer, who(&buffer).to_string());
            }
        }
        U::EncryptedMessagesRead(u) => read_there(cx, u.chat_id, u.max_date.into(), u.date.into()).await,
        _ => {}
    }
}

/// The other side read what was sent up to a time: those with a timer have started on it.
async fn read_there(cx: &Ctx, chat: i32, up_to: i64, when: i64) {
    let mut account = cx.shared.lock().await;
    // Their reading, by Telegram's clock, but never a time that has not come yet here.
    start_timers(cx, &mut account, when.min(now()), |t| t.chat == chat && t.mine && t.sent <= up_to);
}

/// A secret chat asked for, accepted, or ended.
async fn chat_changed(cx: &Ctx, chat: tl::enums::EncryptedChat) {
    let mut account = cx.shared.lock().await;
    let account = &mut *account;
    match chat {
        tl::enums::EncryptedChat::Requested(r) => {
            if account.gone || account.saved.chats.contains_key(&r.id) {
                return;
            }
            account.saved.chats.insert(r.id, Chat::new(r.id, r.access_hash, r.admin_id, false, Stage::Requested { g_a: hex::encode(&r.g_a) }));
            account.keep();
            let names = HashMap::from([(r.admin_id, cx.wire.name_of(r.admin_id).await)]);
            announce_requests(cx, &account.saved, &names);
        }
        tl::enums::EncryptedChat::Chat(c) => {
            let Some(mut chat) = account.saved.chats.get(&c.id).cloned() else { return };
            let Stage::Waiting { a } = chat.stage.clone() else { return };
            let buffer = buffer_for(cx, &mut chat).await;
            let p = hex::decode(&account.saved.dh_p).unwrap_or_default();
            if !secret::good_public(&c.g_a_or_b, &p) {
                broken(cx, account, c.id, "Their key did not check out, so the secret chat was ended.").await;
                return;
            }
            let key = secret::power(&c.g_a_or_b, &hex::decode(a).unwrap_or_default(), &p);
            if secret::fingerprint(&key) != c.key_fingerprint {
                broken(cx, account, c.id, "The keys did not agree, so the secret chat was ended. Somebody may have been in the middle.").await;
                return;
            }
            chat.use_key(&key, now());
            chat.access_hash = c.access_hash;
            chat.stage = Stage::Ready;
            account.saved.chats.insert(c.id, chat);
            account.keep();
            note(cx, &buffer, "They accepted. Messages are encrypted end to end and kept only on this device.");
            say_layer(cx, account, c.id).await;
            for message in account.waiting.remove(&c.id).unwrap_or_default() {
                take(cx, account, message).await;
            }
        }
        tl::enums::EncryptedChat::Discarded(d) => {
            let Some(chat) = account.saved.chats.get(&d.id) else { return };
            if matches!(chat.stage, Stage::Requested { .. }) {
                account.saved.chats.remove(&d.id);
                account.keep();
                announce_requests(cx, &account.saved, &HashMap::new());
                return;
            }
            // Ended by somebody who asked for what was said to go with it.
            if let Some(buffer) = cx.buffer(d.id).filter(|_| d.history_deleted) {
                clear(&cx.state, account, d.id, &buffer);
            }
            over(cx, account, d.id, if d.history_deleted { "The secret chat was ended, and what was said in it deleted." } else { "The secret chat was ended." });
        }
        _ => {}
    }
}

/// A message in a secret chat: decrypted, put in order, and acted on.
async fn arrived(cx: &Ctx, message: tl::enums::EncryptedMessage) {
    let mut account = cx.shared.lock().await;
    take(cx, &mut account, message).await;
}

/// A message whose turn it is.
struct Next {
    layered: Layered,
    date: i64,
    file: Option<HeldFile>,
    /// It was acted on when it arrived early.
    done: bool,
}

async fn take(cx: &Ctx, account: &mut Account, message: tl::enums::EncryptedMessage) {
    let id = message.chat_id();
    let Some(chat) = account.saved.chats.get(&id) else { return };
    match &chat.stage {
        Stage::Ready => {}
        Stage::Waiting { .. } => {
            let kept = account.waiting.entry(id).or_default();
            if kept.len() < secret::KEEP_HELD {
                kept.push(message);
            }
            return;
        }
        _ => return,
    }
    let (data, date, file) = match message {
        tl::enums::EncryptedMessage::Message(m) => {
            let file = match m.file {
                tl::enums::EncryptedFile::File(f) => Some(HeldFile { id: f.id, access_hash: f.access_hash, size: f.size, dc_id: f.dc_id, fingerprint: f.key_fingerprint }),
                _ => None,
            };
            (m.bytes, i64::from(m.date), file)
        }
        tl::enums::EncryptedMessage::Service(m) => (m.bytes, i64::from(m.date), None),
    };
    let mut chat = chat.clone();
    let buffer = buffer_for(cx, &mut chat).await;
    let opened = chat.open(&data, now());
    let under = secret::fingerprint_of(&data);
    account.saved.chats.insert(id, chat.clone());
    let (plain, layered) = match opened.and_then(|p| Ok((secret::decode(&p)?, p))) {
        Ok((l, p)) => (p, l),
        Err(e) => {
            tracing::warn!("telegram[{}]: a secret message could not be read: {e:#}", cx.account_id);
            note(cx, &buffer, "A message arrived that could not be decrypted.");
            account.keep();
            return;
        }
    };
    let Some(chat) = account.saved.chats.get_mut(&id) else { return };
    // Layer 8: only ever the layer notice, with no sequence numbers.
    if layered.out_seq < 0 && layered.layer == 8 {
        if let Decrypted::Service { action: Action::NotifyLayer(l), .. } = layered.message {
            chat.layer = chat.layer.max(l);
            account.keep();
        }
        return;
    }
    if secret::acknowledged(chat.originator, chat.out_raw, layered.in_seq).is_none() {
        broken(cx, account, id, OUT_OF_ORDER).await;
        return;
    }
    match secret::arrival(chat.originator, chat.in_raw, layered.out_seq) {
        Arrival::Repeat => account.keep(),
        Arrival::Broken => broken(cx, account, id, OUT_OF_ORDER).await,
        Arrival::Early { to, .. } => {
            let raw = to + 1;
            if chat.held.contains_key(&raw) {
                return;
            }
            if chat.held.len() >= secret::KEEP_HELD {
                broken(cx, account, id, OUT_OF_ORDER).await;
                return;
            }
            let first = chat.held.is_empty();
            // A resend is acted on even when it arrives early: each side could be waiting for the other's.
            let resend_of = match &layered.message {
                Decrypted::Service { action: Action::Resend { start, end }, .. } => Some((*start, *end)),
                _ => None,
            };
            chat.held.insert(raw, Held { bytes: hex::encode(plain), date, file, done: resend_of.is_some() });
            account.keep();
            if let Some((start, end)) = resend_of {
                resend(cx, account, id, start, end).await;
            }
            if first {
                ask_for_gap(cx, account, id).await;
            }
        }
        Arrival::Next => {
            chat.last_date = chat.last_date.max(date);
            // One that was sent again carries the time of that. It was said before what waited for it, and is shown there.
            let date = chat.held.values().next().map_or(date, |first| date.min(first.date));
            let mut next = Next { layered, date, file, done: false };
            loop {
                if !in_turn(cx, account, id, &buffer, next).await {
                    return;
                }
                // What arrived early and now follows on.
                let Some(chat) = account.saved.chats.get_mut(&id) else { return };
                let Some(held) = chat.held.remove(&chat.in_raw) else { break };
                let Some(layered) = hex::decode(&held.bytes).ok().and_then(|b| secret::decode(&b).ok()) else {
                    broken(cx, account, id, OUT_OF_ORDER).await;
                    return;
                };
                next = Next { layered, date: held.date, file: held.file, done: held.done };
            }
            let Some(chat) = account.saved.chats.get_mut(&id) else { return };
            // The other side has moved to the new key and nothing older is missing: the old one is of no more use.
            if chat.held.is_empty() && under == Some(secret::fingerprint(&chat.key_bytes())) {
                chat.old_key.clear();
            }
            account.keep();
            rekey_if_due(cx, account, id).await;
        }
    }
}

/// Counts a message whose turn it is, and acts on it. False when the chat ended over it.
async fn in_turn(cx: &Ctx, account: &mut Account, id: i32, buffer: &Buffer, next: Next) -> bool {
    let Some(chat) = account.saved.chats.get_mut(&id) else { return false };
    let had = secret::acknowledged(chat.originator, chat.out_raw, next.layered.in_seq);
    if !had.is_some_and(|had| chat.acknowledge(had)) {
        broken(cx, account, id, OUT_OF_ORDER).await;
        return false;
    }
    chat.in_raw += 1;
    chat.uses += 1;
    chat.layer = chat.layer.max(next.layered.layer);
    chat.last_date = chat.last_date.max(next.date);
    if !next.done {
        act(cx, account, id, buffer, next.layered.message, next.date, next.file.as_ref()).await;
    }
    account.saved.chats.contains_key(&id)
}

/// Asks for what is missing before the first message that is held.
async fn ask_for_gap(cx: &Ctx, account: &mut Account, id: i32) {
    let Some(chat) = account.saved.chats.get(&id) else { return };
    let Some(first) = chat.held.keys().next().copied() else { return };
    let (start, end) = secret::resend_range(chat.originator, chat.in_raw, first - 1);
    if let Err(e) = post_service(cx, account, id, Action::Resend { start, end }).await {
        tracing::warn!("telegram[{}]: asking for a secret chat's missing messages: {e}", cx.account_id);
    }
}

/// Sends again what the other side says it missed, as it was: with the same numbers and the same id.
async fn resend(cx: &Ctx, account: &mut Account, id: i32, start: i32, end: i32) {
    let Some(chat) = account.saved.chats.get(&id) else { return };
    let wanted = secret::resend_wanted(chat.originator, start, end);
    // Only what was sent, and what it has not said it has: the numbers asked for are the other side's word.
    let (first, last) = ((*wanted.start()).max(chat.acked), (*wanted.end()).min(chat.out_raw - 1));
    let here: Vec<i32> = chat.sent.iter().map(|(raw, _)| *raw).filter(|raw| (first..=last).contains(raw)).collect();
    if (here.len() as i64) < i64::from(last) - i64::from(first) + 1 {
        broken(cx, account, id, "They missed messages that are no longer kept here, so the secret chat was ended.").await;
        return;
    }
    for raw in here {
        let Some(chat) = account.saved.chats.get_mut(&id) else { return };
        let Some((random_id, layered, kind)) = again(chat, raw) else { continue };
        let mut outcome = transmit(cx, chat, random_id, &layered, &kind).await;
        if outcome == Outcome::Twice {
            // Telegram has seen that id and will not pass it on again. The id outside is only Telegram's, so another
            // one takes the same message through.
            outcome = transmit(cx, chat, rand::random(), &layered, &kind).await;
        }
        match outcome {
            Outcome::Taken { .. } | Outcome::Twice => {
                chat.unsent.remove(&raw);
            }
            Outcome::Over => {
                over(cx, account, id, "The secret chat was ended.");
                return;
            }
            Outcome::Refused(_) | Outcome::NotNow(_) | Outcome::Unsure(_) => {
                chat.unsent.insert(raw);
            }
        }
    }
    account.keep();
}

/// Acts on a message in its turn. Everything here is under the account's lock, and what it answers is sent before
/// the next message is looked at.
async fn act(cx: &Ctx, account: &mut Account, id: i32, buffer: &Buffer, message: Decrypted, date: i64, file: Option<&HeldFile>) {
    let who = who(buffer).to_string();
    match message {
        Decrypted::Message { random_id, ttl, text, media, entities, reply_to, .. } => {
            let (attachments, extra) = media.as_ref().map(|m| attachments_of(&mut account.saved, cx.own().user_id, id, random_id, m, file)).unwrap_or_default();
            // The formatting is about the words, which with a file are its caption.
            let caption = match &media {
                Some(Media::Photo { caption, .. } | Media::Document { caption, .. }) => caption.as_str(),
                _ => "",
            };
            let words = if text.is_empty() { caption } else { text.as_str() };
            let html = if extra.is_empty() || extra == words { super::messages::entities_html(words, &entities).filter(|h| !h.is_empty()) } else { None };
            let body = if text == extra { text } else { [text.as_str(), extra.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n") };
            record(cx, account, id, buffer, Line { mine: false, random_id, text: &body, html, reply_to, attachments, date, ttl });
        }
        Decrypted::Unreadable { random_id } => {
            record(cx, account, id, buffer, Line { mine: false, random_id: random_id.unwrap_or_else(rand::random), text: CANNOT_SHOW, html: None, reply_to: None, attachments: Vec::new(), date, ttl: 0 });
        }
        Decrypted::Service { action, .. } => match action {
            Action::SetTtl(t) => {
                if let Ok(chat) = account.ready(id) {
                    chat.ttl = t.max(0);
                }
                note(cx, buffer, &timer_words(&who, t));
            }
            Action::Delete(ids) => ids.into_iter().for_each(|m| expunge(&cx.state, account, id, &buffer.id, m)),
            Action::Read(ids) => {
                start_timers(cx, account, now(), |t| t.chat == id && t.mine && ids.contains(&t.id));
            }
            Action::Screenshot(_) => note(cx, buffer, &format!("{who} took a screenshot")),
            Action::Flush => {
                clear(&cx.state, account, id, buffer);
                note(cx, buffer, &format!("{who} cleared the history"));
            }
            Action::Resend { start, end } => resend(cx, account, id, start, end).await,
            Action::NotifyLayer(l) => {
                if let Ok(chat) = account.ready(id) {
                    chat.layer = chat.layer.max(l);
                }
            }
            Action::Typing => super::updates::say_typing(&cx.state, &cx.account_id, buffer, who),
            Action::RequestKey { exchange, g_a } => key_asked_for(cx, account, id, exchange, &g_a).await,
            Action::AcceptKey { exchange, g_b, fingerprint } => key_accepted(cx, account, id, exchange, &g_b, fingerprint).await,
            Action::CommitKey { exchange, fingerprint } => key_committed(cx, account, id, exchange, fingerprint).await,
            Action::AbortKey(exchange) => {
                if let Ok(chat) = account.ready(id) {
                    chat.rekey.take_if(|r| r.exchange == exchange);
                }
            }
            Action::Noop | Action::Unknown => {}
        },
    }
}

const BAD_KEY: &str = "The new key for this secret chat did not check out, so it was ended to be safe.";

/// The other side wants a new key.
async fn key_asked_for(cx: &Ctx, account: &mut Account, id: i32, exchange: i64, g_a: &[u8]) {
    let config = match kept_config(&account.saved) {
        Some(config) => config,
        // A chat this side was asked for keeps the numbers it was accepted with, so this is not usual.
        None => match cx.wire.dh_config(&mut account.saved).await {
            Ok(config) => config,
            Err(e) => {
                tracing::warn!("telegram[{}]: a new key for a secret chat: {e}", cx.account_id);
                return;
            }
        },
    };
    let Ok(chat) = account.ready(id) else { return };
    // Two asking at once: the smaller number gives way, and with the same number both do. Neither is said: the other
    // side sees the same two and works out the same.
    if let Some(mine) = chat.rekey.as_ref().filter(|r| r.mine) {
        if mine.exchange > exchange {
            return;
        }
        if mine.exchange == exchange {
            chat.rekey = None;
            return;
        }
    }
    let (g, p) = config;
    if !secret::good_public(g_a, &p) {
        chat.rekey = None;
        let _ = post_service(cx, account, id, Action::AbortKey(exchange)).await;
        return;
    }
    let (b, g_b) = dh_pair(g, &p);
    let key = secret::power(g_a, &b, &p);
    chat.rekey = Some(secret::Rekey { exchange, mine: false, exponent: String::new(), key: Some(hex::encode(&key)) });
    let _ = post_service(cx, account, id, Action::AcceptKey { exchange, g_b, fingerprint: secret::fingerprint(&key) }).await;
}

/// The other side worked out the new key this one asked for: it is told to take it into use, and so does this side.
async fn key_accepted(cx: &Ctx, account: &mut Account, id: i32, exchange: i64, g_b: &[u8], fingerprint: i64) {
    let p = hex::decode(&account.saved.dh_p).unwrap_or_default();
    let Ok(chat) = account.ready(id) else { return };
    let Some(rekey) = chat.rekey.clone().filter(|r| r.mine && r.exchange == exchange) else { return };
    let key = secret::power(g_b, &hex::decode(&rekey.exponent).unwrap_or_default(), &p);
    if !secret::good_public(g_b, &p) || secret::fingerprint(&key) != fingerprint {
        broken(cx, account, id, BAD_KEY).await;
        return;
    }
    // Under the old key, and the last thing that is.
    if post_service(cx, account, id, Action::CommitKey { exchange, fingerprint }).await.is_ok() {
        if let Ok(chat) = account.ready(id) {
            chat.use_key(&key, now());
            chat.rekey = None;
            account.keep();
        }
    }
}

/// The other side has taken the new key into use.
async fn key_committed(cx: &Ctx, account: &mut Account, id: i32, exchange: i64, fingerprint: i64) {
    let Ok(chat) = account.ready(id) else { return };
    let Some(key) = chat.rekey.as_ref().filter(|r| !r.mine && r.exchange == exchange).and_then(|r| r.key.as_ref()).and_then(|k| hex::decode(k).ok()) else { return };
    if secret::fingerprint(&key) != fingerprint {
        broken(cx, account, id, BAD_KEY).await;
        return;
    }
    chat.use_key(&key, now());
    chat.rekey = None;
    // Nothing else to say: a no-op under the new key tells the other side it was taken.
    let _ = post_service(cx, account, id, Action::Noop).await;
}

/// Starts a new key when the current one has been used enough (perfect forward secrecy).
async fn rekey_if_due(cx: &Ctx, account: &mut Account, id: i32) {
    let config = kept_config(&account.saved);
    let Ok(chat) = account.ready(id) else { return };
    let Some((g, p)) = config.filter(|_| chat.wants_rekey(now())) else { return };
    let (a, g_a) = dh_pair(g, &p);
    let exchange: i64 = rand::random();
    chat.rekey = Some(secret::Rekey { exchange, mine: true, exponent: hex::encode(&a), key: None });
    if let Err(e) = post_service(cx, account, id, Action::RequestKey { exchange, g_a }).await {
        tracing::warn!("telegram[{}]: asking for a new key for a secret chat: {e}", cx.account_id);
        if let Ok(chat) = account.ready(id) {
            chat.rekey = None;
            account.keep();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const CHAT: i32 = 77;

    /// What a side handed to Telegram.
    #[derive(Clone)]
    pub(super) struct Parcel {
        random_id: i64,
        data: Vec<u8>,
        kind: Kind,
    }

    /// Telegram, as one side of a chat sees it: it takes what it is given, unless told what to answer next.
    pub(super) struct Fake {
        pub(super) own: Own,
        taken: std::sync::Mutex<Vec<Parcel>>,
        answers: std::sync::Mutex<VecDeque<Outcome>>,
        discarded: std::sync::Mutex<Vec<i32>>,
    }

    impl Fake {
        pub(super) fn take(&self, chat: i32, random_id: i64, data: Vec<u8>, kind: Kind) -> Outcome {
            assert_eq!(chat, CHAT);
            let answer = self.answers.lock().unwrap().pop_front();
            let outcome = answer.unwrap_or_else(|| Outcome::Taken { date: now(), file: matches!(kind, Kind::File(_)).then_some((random_id, 5)) });
            if matches!(outcome, Outcome::Taken { .. }) {
                self.taken.lock().unwrap().push(Parcel { random_id, data, kind });
            }
            outcome
        }

        pub(super) fn discard(&self, chat: i32) -> Outcome {
            self.discarded.lock().unwrap().push(chat);
            Outcome::Taken { date: now(), file: None }
        }
    }

    /// The prime Telegram publishes with its DH config, which grammers' own tests use too.
    const P: &str = "c71caeb9c6b1c9048e6c522f70f13f73980d40238e3e21c14934d037563d930f48198a0aa7c14058229493d22530f4dbfa336f6e0ac925139543aed44cce7c3720fd51f69458705ac68cd4fe6b6b13abdc9746512969328454f18faf8c595f642477fe96bb2a941d5bcd1d4ac8cc49880708fa9b378e3c4f3a9060bee67cf9a4a4a695811051907e162753b56b0f6b410dba74d8a84b2a14b3144e0ef1284754fd17ed950d5965b4b9dd46582db1178d169c6bc465b0d6ff9ca3928fef5b9ae4e418fc15e83ebea0f87fa9ff5eed70050ded2849f47bf959d956850ce929851f0d8115f635b105ee2e4e15d04b2454bf6f4fadf034b10403119cd8e3b92fcc5b";

    struct Side {
        cx: Ctx,
        fake: Arc<Fake>,
        path: std::path::PathBuf,
    }

    impl Side {
        async fn new(test: &str, own: i64, other: i64, originator: bool) -> Side {
            let name = format!("secret-{test}-{own}");
            let state = crate::backend::kick::testkit::simulated_daemon(&name);
            let path = std::env::temp_dir().join(format!("nobilis-kick-{name}-{}", std::process::id())).join("chats.secret");
            let fake = Arc::new(Fake { own: Own { name: format!("Person {own}"), user_id: own }, taken: Default::default(), answers: Default::default(), discarded: Default::default() });
            let mut account = Account::open(own, path.clone());
            account.saved.dh_g = 3;
            account.saved.dh_p = P.into();
            let mut chat = Chat::new(CHAT, 1, other, originator, Stage::Ready);
            chat.use_key(&(0..256u32).map(|i| (i * 7 + 3) as u8).collect::<Vec<_>>(), now());
            let cx = Ctx { state, account_id: format!("telegram:{own}"), wire: Wire::Test(fake.clone()), shared: Arc::new(Mutex::new(account)) };
            cx.state.runtime.set_own_identity(&cx.account_id, &fake.own.name);
            buffer_for(&cx, &mut chat).await;
            cx.shared.lock().await.saved.chats.insert(CHAT, chat);
            Side { cx, fake, path }
        }

        fn buffer(&self) -> Buffer {
            self.cx.buffer(CHAT).unwrap()
        }

        async fn say(&self, text: &str) -> Result<(), String> {
            say(&self.cx, CHAT, &self.buffer(), text, None).await
        }

        async fn service(&self, action: Action) {
            post_service(&self.cx, &mut *self.cx.shared.lock().await, CHAT, action).await.unwrap();
        }

        fn next_answers(&self, answers: &[Outcome]) {
            self.fake.answers.lock().unwrap().extend(answers.iter().cloned());
        }

        fn taken(&self) -> Vec<Parcel> {
            std::mem::take(&mut *self.fake.taken.lock().unwrap())
        }

        fn lines(&self) -> Vec<crate::model::Message> {
            self.cx.state.store.get_backlog(&self.buffer().id, 0, 500).unwrap()
        }

        /// What was said, by either side.
        fn said(&self) -> Vec<String> {
            self.lines().into_iter().filter(|m| m.kind == "chat").map(|m| m.body).collect()
        }

        async fn receives(&self, parcels: Vec<Parcel>) {
            for p in parcels {
                arrived(&self.cx, message(p, now())).await;
            }
        }

        async fn with<T>(&self, f: impl FnOnce(&mut Chat) -> T) -> T {
            f(self.cx.shared.lock().await.saved.chats.get_mut(&CHAT).expect("the chat goes on"))
        }

        async fn ended(&self) -> bool {
            !self.cx.shared.lock().await.saved.chats.contains_key(&CHAT)
        }
    }

    fn message(p: Parcel, date: i64) -> tl::enums::EncryptedMessage {
        let date = date as i32;
        match p.kind {
            Kind::Service => tl::types::EncryptedMessageService { random_id: p.random_id, chat_id: CHAT, date, bytes: p.data }.into(),
            _ => tl::types::EncryptedMessage { random_id: p.random_id, chat_id: CHAT, date, bytes: p.data, file: tl::enums::EncryptedFile::Empty }.into(),
        }
    }

    async fn pair(test: &str) -> (Side, Side) {
        (Side::new(test, 9001, 9002, true).await, Side::new(test, 9002, 9001, false).await)
    }

    /// Carries what each side sent to the other until neither has any more to say.
    async fn settle(a: &Side, b: &Side) {
        for _ in 0..50 {
            let (from_a, from_b) = (a.taken(), b.taken());
            if from_a.is_empty() && from_b.is_empty() {
                return;
            }
            b.receives(from_a).await;
            a.receives(from_b).await;
        }
        panic!("the two sides never stop answering each other");
    }

    #[test]
    fn a_secret_chats_conversation_is_told_apart_from_a_peer() {
        assert_eq!(remote_of(42), "secret:42");
        assert!(super::super::peers::peer_id_of(&remote_of(42)).is_none(), "never read as a person or a group");
    }

    #[test]
    fn the_timer_is_said_in_words() {
        assert_eq!(timer_words("You", 0), "You turned the self-destruct timer off");
        assert_eq!(timer_words("Ada", 30), "Ada set messages to disappear 30 seconds after they are read");
        assert_eq!(timer_words("Ada", 1), "Ada set messages to disappear 1 second after they are read");
        assert_eq!(timer_words("Ada", 3600), "Ada set messages to disappear 1 hour after they are read");
        assert_eq!(timer_words("Ada", 604800), "Ada set messages to disappear 7 days after they are read");
    }

    #[test]
    fn what_telegram_answers_decides_whether_a_number_was_used() {
        let rpc = |code, name: &str| InvocationError::Rpc(grammers_mtsender::RpcError { code, name: name.into(), value: Some(30), caused_by: None });
        assert_eq!(outcome_of(&rpc(400, "RANDOM_ID_DUPLICATE")), Outcome::Twice);
        assert_eq!(outcome_of(&rpc(400, "ENCRYPTION_DECLINED")), Outcome::Over);
        assert!(matches!(outcome_of(&rpc(400, "DATA_TOO_LONG")), Outcome::Refused(_)));
        assert!(matches!(outcome_of(&rpc(420, "FLOOD_WAIT")), Outcome::NotNow(_)));
        assert!(matches!(outcome_of(&rpc(500, "MSG_WAIT_FAILED")), Outcome::Unsure(_)));
        assert!(matches!(outcome_of(&InvocationError::Dropped("gone")), Outcome::Unsure(_)));
    }

    #[tokio::test]
    async fn two_sides_talk_answer_and_delete() {
        let (a, b) = pair("talk").await;
        a.say("hello **there**").await.unwrap();
        settle(&a, &b).await;
        let got = b.lines().pop().unwrap();
        assert_eq!((got.body.as_str(), got.from.as_str(), got.is_own), ("hello there", "Person 9001", false));
        assert!(got.html.unwrap().contains("there</"));
        say(&b.cx, CHAT, &b.buffer(), "and you", Some(&got.id)).await.unwrap();
        settle(&a, &b).await;
        let answer = a.lines().pop().unwrap();
        assert_eq!(answer.reply_to.unwrap().body, "hello there");
        // Deleted on the other side, and out of what a resend would send again.
        let id: i64 = answer.id.parse().unwrap();
        a.service(Action::Delete(vec![id])).await;
        settle(&a, &b).await;
        assert_eq!(b.said(), vec!["hello there"]);
        let kept = b.with(|c| c.sent.iter().filter_map(|(_, s)| secret::decode(&hex::decode(s).unwrap()).ok()).collect::<Vec<_>>()).await;
        assert!(kept.iter().all(|l| !matches!(&l.message, Decrypted::Message { text, .. } if text == "and you")));
    }

    #[tokio::test]
    async fn messages_said_at_once_go_out_in_the_order_of_their_numbers() {
        let (a, b) = pair("order").await;
        let a = Arc::new(a);
        let all: Vec<_> = (0..20)
            .map(|i| {
                let a = a.clone();
                tokio::spawn(async move { a.say(&format!("{i}")).await })
            })
            .collect();
        for one in all {
            one.await.unwrap().unwrap();
        }
        let parcels = a.taken();
        let mut reader = b.with(|c| c.clone()).await;
        let numbers: Vec<i32> = parcels.iter().map(|p| secret::decode(&reader.open(&p.data, 0).unwrap()).unwrap().out_seq).collect();
        assert_eq!(numbers, (0..20).map(|n| 2 * n + 1).collect::<Vec<_>>());
        assert_eq!(parcels.iter().map(|p| p.random_id).collect::<HashSet<_>>().len(), 20);
    }

    #[tokio::test]
    async fn a_gap_is_asked_for_and_everything_is_then_shown_in_order_with_its_own_date() {
        let (a, b) = pair("gap").await;
        for text in ["one", "two", "three", "four"] {
            a.say(text).await.unwrap();
        }
        let mut parcels = a.taken();
        let lost = parcels.remove(1);
        let start = now() - 1000;
        for (i, p) in parcels.into_iter().enumerate() {
            arrived(&b.cx, message(p, start + i as i64)).await;
        }
        assert_eq!(b.said(), vec!["one"], "what came after the gap waits for it");
        // It waits in the file: a restart in between loses nothing of it.
        *b.cx.shared.lock().await = Account::open(9002, b.path.clone());
        let ask = b.taken();
        assert_eq!(ask.len(), 1, "asked for once, however many are waiting");
        a.receives(ask).await;
        let again = a.taken();
        assert_eq!(again.iter().map(|p| p.random_id).collect::<Vec<_>>(), vec![lost.random_id], "the one that was lost, under the id it had");
        assert_eq!(again[0].kind, Kind::Text, "and as what it was");
        b.receives(again).await;
        assert_eq!(b.said(), vec!["one", "two", "three", "four"]);
        let dates: Vec<i64> = b.lines().iter().filter(|m| ["three", "four"].contains(&m.body.as_str())).map(|m| m.ts).collect();
        assert_eq!(dates, vec![start + 1, start + 2], "each with its own time");
        assert!(b.with(|c| c.held.is_empty() && c.in_raw == 4).await);
        settle(&a, &b).await;
        // The other side has them now, so they are not kept any longer.
        b.say("got it").await.unwrap();
        settle(&a, &b).await;
        assert!(a.with(|c| c.acked >= 4 && c.sent.iter().all(|(raw, _)| *raw >= 4)).await);
    }

    #[tokio::test]
    async fn a_message_nobody_answered_about_goes_again_before_anything_newer() {
        let (a, b) = pair("unsure").await;
        let unsure = Outcome::Unsure("no answer".into());
        a.next_answers(&[unsure.clone(), unsure.clone()]);
        a.say("first").await.unwrap();
        assert!(a.taken().is_empty());
        assert_eq!(a.with(|c| c.unsent.len()).await, 1);
        // Still unreachable: what is said now is refused, before it has a number.
        a.next_answers(&[unsure.clone(), unsure]);
        assert_eq!(a.say("lost").await, Err(NOT_REACHED.to_string()));
        assert_eq!(a.with(|c| c.out_raw).await, 1);
        a.say("second").await.unwrap();
        b.receives(a.taken()).await;
        assert_eq!(b.said(), vec!["first", "second"]);
        assert!(a.with(|c| c.unsent.is_empty()).await);
    }

    #[tokio::test]
    async fn a_message_telegram_refused_gives_its_number_back() {
        let (a, b) = pair("refused").await;
        a.next_answers(&[Outcome::Refused("Telegram refused: no".into())]);
        assert_eq!(a.say("not taken").await, Err("Telegram refused: no".to_string()));
        assert!(a.said().is_empty());
        a.say("taken").await.unwrap();
        b.receives(a.taken()).await;
        assert_eq!(b.said(), vec!["taken"]);
        assert!(b.taken().is_empty(), "no gap to ask about");
        // And a chat the other side ended is over.
        a.next_answers(&[Outcome::Over]);
        assert_eq!(a.say("late").await, Err(ENDED.to_string()));
        assert!(a.ended().await);
    }

    #[tokio::test]
    async fn a_new_key_is_agreed_after_a_hundred_messages_and_the_old_one_let_go() {
        let (a, b) = pair("rekey").await;
        let first = a.with(|c| c.key.clone()).await;
        for i in 0..60 {
            a.say(&format!("a{i}")).await.unwrap();
            b.say(&format!("b{i}")).await.unwrap();
            settle(&a, &b).await;
        }
        let (ka, kb) = (a.with(|c| c.key.clone()).await, b.with(|c| c.key.clone()).await);
        assert_eq!(ka, kb);
        assert_ne!(ka, first);
        assert!(a.with(|c| c.old_key.is_empty() && c.rekey.is_none() && c.first_key == first).await);
        assert!(b.with(|c| c.old_key.is_empty() && c.rekey.is_none() && c.first_key == first).await);
        assert_eq!((a.said().len(), b.said().len()), (120, 120));
    }

    #[tokio::test]
    async fn two_new_keys_asked_for_at_once_come_to_one_or_to_none() {
        for (test, one, two) in [("both-greater", 5, 9), ("both-equal", 7, 7)] {
            let (a, b) = pair(test).await;
            let first = a.with(|c| c.key.clone()).await;
            for (side, exchange) in [(&a, one), (&b, two)] {
                let p = hex::decode(P).unwrap();
                let (exponent, g_a) = dh_pair(3, &p);
                side.with(|c| c.rekey = Some(secret::Rekey { exchange, mine: true, exponent: hex::encode(&exponent), key: None })).await;
                side.service(Action::RequestKey { exchange, g_a }).await;
            }
            settle(&a, &b).await;
            let (ka, kb) = (a.with(|c| c.key.clone()).await, b.with(|c| c.key.clone()).await);
            assert_eq!(ka, kb);
            assert_eq!(ka == first, one == two, "{test}");
            assert!(a.with(|c| c.rekey.is_none()).await && b.with(|c| c.rekey.is_none()).await);
            a.say("still here").await.unwrap();
            settle(&a, &b).await;
            assert_eq!(b.said(), vec!["still here"]);
        }
    }

    #[tokio::test]
    async fn a_message_under_a_new_key_that_does_not_check_out_does_not_switch_to_it() {
        let (a, _b) = pair("forged").await;
        let coming = vec![2u8; 256];
        let old = a.with(|c| c.key.clone()).await;
        a.with(|c| c.rekey = Some(secret::Rekey { exchange: 9, mine: false, exponent: String::new(), key: Some(hex::encode(&coming)) })).await;
        let mut forged = secret::encrypt(&coming, 8, b"whatever");
        let last = forged.len() - 1;
        forged[last] ^= 1;
        assert!(a.with(|c| c.open(&forged, 5)).await.is_err());
        assert!(a.with(|c| c.key == old && c.rekey.is_some()).await);
        assert_eq!(a.with(|c| c.open(&secret::encrypt(&coming, 8, b"real"), 5)).await.unwrap(), b"real");
        assert!(a.with(|c| c.key == hex::encode(&coming) && c.old_key == old && c.rekey.is_none()).await);
    }

    /// A message with numbers of the test's choosing.
    async fn raw(from: &Side, in_seq: i32, out_seq: i32, message: Decrypted) -> Parcel {
        let random_id = message.random_id().unwrap_or(1);
        let bytes = secret::encode(&Layered { layer: 144, in_seq, out_seq, message });
        let data = from.with(|c| secret::encrypt(&c.key_bytes(), c.x_out(), &bytes)).await;
        Parcel { random_id, data, kind: Kind::Service }
    }

    fn noop() -> Decrypted {
        Decrypted::Service { random_id: 3, action: Action::Noop }
    }

    #[tokio::test]
    async fn numbers_that_cannot_be_right_end_the_chat() {
        // They say they have a message that was never sent; the wrong parity; and fewer than they said before.
        for (test, parcels) in [("future", vec![(2, 1)]), ("parity", vec![(1, 1)]), ("negative", vec![(-2, 1)])] {
            let (a, b) = pair(test).await;
            for (i, o) in parcels {
                let p = raw(&a, i, o, noop()).await;
                b.receives(vec![p]).await;
            }
            assert!(b.ended().await, "{test}");
            assert_eq!(*b.fake.discarded.lock().unwrap(), vec![CHAT], "{test}: the other side is told");
        }
        let (a, b) = pair("backwards").await;
        b.say("one").await.unwrap();
        let first = raw(&a, 2, 1, noop()).await;
        let second = raw(&a, 0, 3, noop()).await;
        b.receives(vec![first.clone(), first]).await;
        assert!(!b.ended().await, "the same message twice is only had once");
        b.receives(vec![second]).await;
        assert!(b.ended().await);
    }

    #[tokio::test]
    async fn a_resend_is_only_of_what_was_sent_and_what_is_gone_ends_the_chat() {
        let (a, b) = pair("resend").await;
        b.say("one").await.unwrap();
        b.say("two").await.unwrap();
        b.taken();
        // A range out of all reason is answered with what there is.
        let ask = raw(&a, 0, 1, Decrypted::Service { random_id: 4, action: Action::Resend { start: 0, end: i32::MAX } }).await;
        b.receives(vec![ask]).await;
        assert_eq!(b.taken().len(), 2);
        b.with(|c| c.sent.pop_front()).await;
        let ask = raw(&a, 0, 3, Decrypted::Service { random_id: 5, action: Action::Resend { start: 0, end: 2 } }).await;
        b.receives(vec![ask]).await;
        assert!(b.ended().await);
    }

    #[tokio::test]
    async fn a_message_moho_cannot_read_still_counts() {
        let (a, b) = pair("unreadable").await;
        // A message with a constructor from some later layer.
        let mut bytes = secret::encode(&Layered { layer: 200, in_seq: 0, out_seq: 1, message: noop() });
        let at = bytes.len() - 16;
        bytes[at..at + 4].copy_from_slice(&0x0bad_cafeu32.to_le_bytes());
        let data = a.with(|c| secret::encrypt(&c.key_bytes(), c.x_out(), &bytes)).await;
        a.with(|c| c.out_raw = 1).await;
        b.receives(vec![Parcel { random_id: 1, data, kind: Kind::Text }]).await;
        a.say("after it").await.unwrap();
        b.receives(a.taken()).await;
        assert_eq!(b.said(), vec![CANNOT_SHOW, "after it"]);
        assert!(b.taken().is_empty(), "nothing is missing");
    }

    #[tokio::test]
    async fn a_timer_starts_when_the_message_is_read_and_runs_on_through_a_restart() {
        let (a, b) = pair("timer").await;
        a.with(|c| c.ttl = 30).await;
        a.say("going soon").await.unwrap();
        settle(&a, &b).await;
        let timers = |s: &Side| s.cx.shared.clone();
        assert!(timers(&a).lock().await.saved.timers.iter().all(|t| t.ends.is_none() && t.mine));
        assert!(timers(&b).lock().await.saved.timers.iter().all(|t| t.ends.is_none() && !t.mine));
        // Read here: only what the other side sent starts.
        start_timers(&b.cx, &mut *b.cx.shared.lock().await, now(), |t| t.chat == CHAT && !t.mine);
        assert!(timers(&b).lock().await.saved.timers[0].ends.is_some());
        // Read there up to a time before it was sent, and then after.
        read_there(&a.cx, CHAT, now() - 100, now()).await;
        assert!(timers(&a).lock().await.saved.timers[0].ends.is_none());
        read_there(&a.cx, CHAT, now(), now() - 25).await;
        assert!(timers(&a).lock().await.saved.timers[0].ends.is_some_and(|e| e <= now() + 5), "counted from when they read it");
        // Closed until after it ran out.
        b.cx.shared.lock().await.saved.timers[0].ends = Some(now() - 1);
        b.cx.shared.lock().await.keep();
        let again: Shared = Arc::new(Mutex::new(Account::open(9002, b.path.clone())));
        let timer = again.lock().await.saved.timers[0].clone();
        arm(&b.cx.state, &again, &timer);
        for _ in 0..100 {
            if b.said().is_empty() && again.lock().await.saved.timers.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the message outlived its timer");
    }

    #[tokio::test]
    async fn history_cleared_by_the_other_side_is_cleared_here() {
        let (a, b) = pair("flush").await;
        a.say("one").await.unwrap();
        b.with(|c| c.ttl = 60).await;
        b.say("two").await.unwrap();
        settle(&a, &b).await;
        a.service(Action::Flush).await;
        settle(&a, &b).await;
        assert!(b.said().is_empty());
        assert_eq!(b.lines().last().unwrap().body, "Person 9001 cleared the history");
        assert!(b.cx.shared.lock().await.saved.timers.is_empty());
    }

    #[tokio::test]
    async fn messages_that_come_before_the_news_of_the_key_wait_for_it() {
        let (a, b) = pair("early-start").await;
        let p = hex::decode(P).unwrap();
        let ((x, g_x), (y, g_y)) = (dh_pair(3, &p), dh_pair(3, &p));
        let key = secret::power(&g_x, &y, &p);
        a.with(|c| {
            c.stage = Stage::Waiting { a: hex::encode(&x) };
            c.key = String::new();
            c.first_key = String::new();
        })
        .await;
        b.with(|c| c.key = hex::encode(&key)).await;
        b.say("hi").await.unwrap();
        a.receives(b.taken()).await;
        assert!(a.said().is_empty());
        let news = tl::types::EncryptedChat { id: CHAT, access_hash: 8, date: 0, admin_id: 9001, participant_id: 9002, g_a_or_b: g_y, key_fingerprint: secret::fingerprint(&key) };
        chat_changed(&a.cx, news.into()).await;
        assert_eq!(a.said(), vec!["hi"]);
        settle(&a, &b).await;
        assert_eq!(b.with(|c| c.layer).await, secret::LAYER);
    }

    #[tokio::test]
    async fn an_account_that_was_removed_writes_nothing_more() {
        let (a, _b) = pair("forget").await;
        a.cx.shared.lock().await.keep();
        assert!(a.path.exists());
        accounts().lock().unwrap().insert("telegram:forget-test".into(), a.cx.shared.clone());
        // Somebody still holds the chats, as the worker or a send on its way would.
        let held = a.cx.clone();
        forget("telegram:forget-test", 0).await;
        assert!(!a.path.exists());
        assert!(say(&held, CHAT, &a.buffer(), "late", None).await.is_err());
        held.shared.lock().await.keep();
        assert!(!a.path.exists(), "the keys do not come back");
    }

    #[test]
    fn a_file_is_kept_only_with_the_key_it_was_uploaded_with() {
        let mut saved = Saved::default();
        let (k, iv) = secret::file_key();
        let media = Media::Photo { thumb: Vec::new(), w: 100, h: 100, size: 9_000_000, key: k.to_vec(), iv: iv.to_vec(), caption: "hi".into() };
        let good = HeldFile { id: 1, access_hash: 2, size: 64, dc_id: 2, fingerprint: secret::file_fingerprint(&k, &iv) };
        let bad = HeldFile { fingerprint: good.fingerprint ^ 1, ..good.clone() };
        let (none, words) = attachments_of(&mut saved, 1, 2, 3, &media, Some(&bad));
        assert!(none.is_empty() && saved.files.is_empty() && words.contains("does not check out") && words.ends_with("\nhi"));
        assert!(attachments_of(&mut saved, 1, 2, 3, &media, None).0.is_empty());
        let (one, words) = attachments_of(&mut saved, 1, 2, 3, &media, Some(&good));
        assert_eq!((one.len(), words.as_str()), (1, "hi"));
        assert_eq!(saved.files["tsec_1_2_3_full.jpg"].size, 64, "no larger than Telegram has it");
        // One known since before the caches stopped keeping every ending is found under the ending it has now.
        let old = saved.files["tsec_1_2_3_full.jpg"].clone();
        saved.files.insert("tsec_1_2_4_full.docx".into(), old);
        assert_eq!(held(&saved.files, "tsec_1_2_4_full.bin").unwrap().0, "tsec_1_2_4_full.docx");
        assert_eq!(held(&saved.files, "tsec_1_2_3_full.jpg").unwrap().0, "tsec_1_2_3_full.jpg");
        assert!(held(&saved.files, "tsec_1_2_9_full.bin").is_none());
    }

    #[test]
    fn a_picture_goes_as_a_picture_and_a_recording_as_one() {
        let (k, iv) = secret::file_key();
        // The smallest JPEG header with a size in it: 3 wide, 2 high.
        let jpeg = [0xff, 0xd8, 0xff, 0xc0, 0, 17, 8, 0, 2, 0, 3, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1, 0xff, 0xd9];
        let (media, shown) = media_of(&jpeg, "a.jpg", "image/jpeg", None, &k, &iv, "words");
        assert!(matches!(&media, Media::Photo { w: 3, h: 2, caption, .. } if caption == "words"));
        assert_eq!((shown.kind.as_str(), shown.width), ("image", Some(3)));
        let (media, shown) = media_of(b"OggS", "v.ogg", "audio/ogg", Some(2.6), &k, &iv, "");
        assert!(matches!(&media, Media::Document { attributes, .. } if matches!(&attributes[0], tl::enums::DocumentAttribute::Audio(a) if a.voice && a.duration == 3)));
        assert!(shown.voice);
    }
}
