//! Who a session ends up trusting, with a homeserver in the test that can lie.
//!
//! The rest of the backend is the real one: `CryptoSession`, `tick` and the calls the window makes, over HTTP. What is
//! made up is the homeserver, which keeps keys and passes messages on - honestly in the first tests, and in the others
//! doing what matrix-sdk-crypto's advisories of December 2026 describe (RUSTSEC-2026-0699 to -0702, #371). Under each
//! advisory at least one test fails on 0.19.1, the version before the fixes; they were run on it to be sure. The others
//! there hold for both, and are about moho's own ways into the same thing.

use super::crypto::{self, CryptoSession};
use super::verification::{self, ActiveVerification};
use crate::accounts::MatrixAccountConfig;
use crate::state::AppState;
use matrix_sdk_crypto::matrix_sdk_qrcode::QrVerificationData;
use matrix_sdk_crypto::store::types::CrossSigningKeyExport;
use matrix_sdk_crypto::{LocalTrust, SasState, ScanError};
use ruma_common::{DeviceId, OwnedUserId, UserId};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ALICE: &str = "@alice:example.org";
const MALLORY: &str = "@mallory:example.org";

/// What the homeserver holds. Tests reach in and change it.
#[derive(Default)]
struct Held {
    /// By user, then device.
    devices: BTreeMap<String, BTreeMap<String, Value>>,
    /// By "user|device", then key id.
    one_time: BTreeMap<String, BTreeMap<String, Value>>,
    /// `master_key`, `self_signing_key` and `user_signing_key`, by user.
    signing: BTreeMap<String, BTreeMap<String, Value>>,
    /// Undelivered to-device events, by "user|device".
    inbox: BTreeMap<String, Vec<Value>>,
    backup: Option<(Value, Value)>,
}

#[derive(Clone)]
struct Homeserver {
    held: Arc<Mutex<Held>>,
    url: String,
}

impl Homeserver {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let held = Arc::new(Mutex::new(Held::default()));
        let server = held.clone();
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let held = server.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 16384];
                    let (head, body) = loop {
                        let n = tcp.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                        let head = String::from_utf8_lossy(&raw[..split]).to_string();
                        let header = |name: &str| head.lines().find_map(|l| l.split_once(": ").filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()));
                        let length: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                        if raw.len() >= split + 4 + length {
                            break (head.clone(), raw[split + 4..split + 4 + length].to_vec());
                        }
                    };
                    let who = head.lines().find_map(|l| l.to_lowercase().starts_with("authorization: bearer ").then(|| l[22..].trim().to_string())).unwrap_or_default();
                    let path = head.split(' ').nth(1).unwrap_or("").to_string();
                    let answer = answer(&mut held.lock().unwrap(), &who, &path, serde_json::from_slice(&body).unwrap_or(Value::Null)).to_string();
                    let _ = tcp.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len()).as_bytes()).await;
                    let _ = tcp.shutdown().await;
                });
            }
        });
        Self { held, url }
    }

    fn change<T>(&self, change: impl FnOnce(&mut Held) -> T) -> T {
        change(&mut self.held.lock().unwrap())
    }

    /// Puts an event in a device's next sync, as the homeserver can at any time.
    fn slip_in(&self, to: &Session, from: &str, kind: &str, content: Value) {
        self.change(|h| h.inbox.entry(to.token()).or_default().push(json!({ "sender": from, "type": kind, "content": content })));
    }
}

/// `who` is "user|device", which is what these sessions use as an access token.
fn answer(held: &mut Held, who: &str, path: &str, body: Value) -> Value {
    let user = who.split('|').next().unwrap_or("").to_string();
    let device = who.split('|').nth(1).unwrap_or("").to_string();
    let path = path.trim_start_matches("/_matrix/client/v3").split('?').next().unwrap_or("").to_string();
    match path.as_str() {
        "/keys/upload" => {
            if body["device_keys"].is_object() {
                held.devices.entry(user).or_default().insert(device, body["device_keys"].clone());
            }
            let mine = held.one_time.entry(who.to_string()).or_default();
            for (id, key) in body["one_time_keys"].as_object().into_iter().flatten() {
                mine.insert(id.clone(), key.clone());
            }
            json!({ "one_time_key_counts": { "signed_curve25519": mine.len() } })
        }
        "/keys/query" => {
            let mut out = json!({ "device_keys": {}, "master_keys": {}, "self_signing_keys": {}, "user_signing_keys": {}, "failures": {} });
            for asked in body["device_keys"].as_object().into_iter().flatten().map(|(u, _)| u) {
                if let Some(devices) = held.devices.get(asked) {
                    out["device_keys"][asked] = json!(devices);
                }
                for (name, key) in held.signing.get(asked).into_iter().flatten() {
                    if name != "user_signing_key" || *asked == user {
                        out[format!("{name}s")][asked] = key.clone();
                    }
                }
            }
            out
        }
        "/keys/claim" => {
            let mut out = json!({});
            for (u, devices) in body["one_time_keys"].as_object().into_iter().flatten() {
                for d in devices.as_object().into_iter().flatten().map(|(d, _)| d) {
                    if let Some((id, key)) = held.one_time.get_mut(&format!("{u}|{d}")).and_then(|keys| keys.pop_first()) {
                        out[u][d] = json!({ id: key });
                    }
                }
            }
            json!({ "one_time_keys": out, "failures": {} })
        }
        "/keys/device_signing/upload" => {
            held.signing.insert(user, body.as_object().unwrap().iter().filter(|(k, _)| k.ends_with("_key")).map(|(k, v)| (k.clone(), v.clone())).collect());
            json!({})
        }
        "/keys/signatures/upload" => {
            for (u, signed) in body.as_object().into_iter().flatten() {
                for (id, object) in signed.as_object().into_iter().flatten() {
                    let target = match held.devices.get_mut(u).and_then(|d| d.get_mut(id)) {
                        Some(device) => Some(device),
                        None => held.signing.get_mut(u).and_then(|k| k.get_mut("master_key")),
                    };
                    let Some(target) = target else { continue };
                    for (by, signatures) in object["signatures"].as_object().into_iter().flatten() {
                        for (key, signature) in signatures.as_object().into_iter().flatten() {
                            target["signatures"][by][key] = signature.clone();
                        }
                    }
                }
            }
            json!({ "failures": {} })
        }
        "/room_keys/version" => held.backup.as_ref().map(|(info, _)| info.clone()).unwrap_or(json!({})),
        "/room_keys/keys" => held.backup.as_ref().map(|(_, keys)| keys.clone()).unwrap_or(json!({ "rooms": {} })),
        to_device if to_device.starts_with("/sendToDevice/") => {
            let kind = to_device.split('/').nth(2).unwrap_or("").to_string();
            for (u, devices) in body["messages"].as_object().into_iter().flatten() {
                for (d, content) in devices.as_object().into_iter().flatten() {
                    let to: Vec<String> = if d == "*" { held.devices.get(u).into_iter().flatten().map(|(d, _)| d.clone()).collect() } else { vec![d.clone()] };
                    for d in to {
                        held.inbox.entry(format!("{u}|{d}")).or_default().push(json!({ "sender": user, "type": kind, "content": content }));
                    }
                }
            }
            json!({})
        }
        other => panic!("the test's homeserver was asked for {other}"),
    }
}

/// One signed-in session: a daemon's state, and the crypto store of the one account in it.
struct Session {
    state: AppState,
    events: Mutex<tokio::sync::broadcast::Receiver<crate::events::Event>>,
    account_id: String,
    user: OwnedUserId,
    device: String,
    crypto: Arc<CryptoSession>,
    server: Homeserver,
    _dir: tempfile::TempDir,
}

impl Session {
    async fn sign_in(server: &Homeserver, user: &str, device: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::backend::kick::testkit::simulated_daemon(&format!("matrix-trust-{}", uuid::Uuid::new_v4()));
        let events = Mutex::new(state.events.subscribe());
        let cfg = config(server, user, device);
        crate::net::route::router().mark(&cfg.access_token, cfg.use_tor);
        let account_id = state.accounts.add_matrix(cfg).unwrap().account_id();
        crate::net::route::router().mark(&account_id, false);
        let user = UserId::parse(user).unwrap();
        let crypto = Arc::new(CryptoSession::open(dir.path(), &account_id, &user, <&DeviceId>::from(device)).await.unwrap());
        state.runtime.set_matrix_machine(&account_id, crypto.clone());
        crypto.machine.update_tracked_users([&*user]).await.unwrap();
        let session = Self { state, events, account_id, user, device: device.to_string(), crypto, server: server.clone(), _dir: dir };
        session.sync().await;
        session
    }

    fn token(&self) -> String {
        format!("{}|{}", self.user, self.device)
    }

    /// One turn of the sync loop: what run_sync does with the crypto machine.
    async fn sync(&self) {
        let token = self.token();
        self.crypto.process_outgoing_requests(&self.server.url, &token).await;
        let events = self.server.change(|h| h.inbox.remove(&token).unwrap_or_default());
        crypto::receive_sync_changes(&self.crypto, &json!({ "to_device": { "events": events } })).await;
        self.crypto.process_outgoing_requests(&self.server.url, &token).await;
        verification::tick(&self.state, &self.account_id, &self.crypto, &self.user, &self.server.url, &token).await;
    }

    /// Asks the homeserver again about everybody.
    async fn look_again(&self) {
        self.crypto.machine.mark_all_tracked_users_as_dirty().await.unwrap();
        self.sync().await;
    }

    async fn set_up_cross_signing(&self) {
        verification::bootstrap_cross_signing(&self.state, &self.account_id, "hunter2").await.unwrap();
        self.look_again().await;
    }

    /// Whether this session trusts the identity published for its own account.
    async fn trusts_own_identity(&self) -> bool {
        self.crypto.machine.get_identity(&self.user, None).await.unwrap().is_some_and(|i| i.is_verified())
    }

    async fn trusts_device(&self, device: &str) -> bool {
        self.crypto.machine.get_device(&self.user, <&DeviceId>::from(device), None).await.unwrap().is_some_and(|d| d.is_cross_signing_trusted())
    }

    async fn holds_all_keys(&self) -> bool {
        self.crypto.cross_signing_status().await.is_complete()
    }

    fn verifying(&self, id: &str) -> Option<ActiveVerification> {
        self.state.runtime.get_matrix_verification(&self.account_id, id)
    }

    /// The events the window was sent since the last time this was asked, by name.
    fn told(&self, name: &str) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.lock().unwrap().try_recv() {
            if event.name == name {
                out.push(event.data);
            }
        }
        out
    }

    fn emoji(&self, id: &str) -> Vec<&'static str> {
        self.verifying(id).and_then(|v| v.sas).and_then(|sas| sas.emoji()).map(|e| e.iter().map(|e| e.symbol).collect()).unwrap_or_default()
    }

    async fn they_match(&self, id: &str) -> anyhow::Result<()> {
        verification::confirm_sas(&self.state, &self.account_id, id, true).await
    }

    async fn send(&self, request: matrix_sdk_crypto::types::requests::OutgoingVerificationRequest) {
        self.crypto.send_verification_request(&self.server.url, &self.token(), request).await.unwrap();
    }
}

fn config(server: &Homeserver, user: &str, device: &str) -> MatrixAccountConfig {
    MatrixAccountConfig {
        use_tor: false,
        strict_route: false,
        homeserver_url: server.url.clone(),
        user_id: user.to_string(),
        password: String::new(),
        access_token: format!("{user}|{device}"),
        device_id: device.to_string(),
        next_batch: None,
        used_sliding_sync: false,
        oauth_refresh_token: String::new(),
        oauth_client_id: String::new(),
        prefer_sliding_sync: false,
        dehydration_enabled: false,
        display_name: None,
        rtc_focus_url: None,
    }
}

async fn turns(sessions: &[&Session], times: usize) {
    for _ in 0..times {
        for session in sessions {
            session.sync().await;
        }
    }
}

/// Alice's phone, which made her signing keys, and a second session of hers that knows about it and them.
async fn phone_and_moho(server: &Homeserver) -> (Session, Session) {
    named_phone_and_moho(server, "PHONE").await
}

async fn named_phone_and_moho(server: &Homeserver, name: &str) -> (Session, Session) {
    let phone = Session::sign_in(server, ALICE, name).await;
    phone.set_up_cross_signing().await;
    let moho = Session::sign_in(server, ALICE, "MOHO").await;
    phone.look_again().await;
    moho.look_again().await;
    (phone, moho)
}

/// `asks` starts, `answers` accepts, and both get as far as the emoji.
async fn as_far_as_the_emoji(asks: &Session, answers: &Session) -> String {
    let id = verification::start_verification(&asks.state, &asks.account_id, None, &answers.device).await.unwrap();
    answers.sync().await;
    verification::respond_to_request(&answers.state, &answers.account_id, &id, true).await.unwrap();
    turns(&[asks, answers], 4).await;
    assert_eq!(asks.emoji(&id).len(), 7, "no emoji on the asking side");
    assert_eq!(asks.emoji(&id), answers.emoji(&id));
    id
}

/// Signing keys the homeserver made for itself, published in Alice's name.
///
/// They are complete and consistent - made by a session the homeserver runs - which is what makes them worth refusing.
async fn the_servers_own_identity() -> BTreeMap<String, Value> {
    let elsewhere = Homeserver::start().await;
    let theirs = Session::sign_in(&elsewhere, ALICE, "SERVER").await;
    theirs.set_up_cross_signing().await;
    elsewhere.change(|h| h.signing.remove(ALICE).unwrap())
}

// ---- an honest homeserver -------------------------------------------------------------------------------------------

#[tokio::test]
async fn emoji_make_a_new_session_trusted_and_bring_it_the_signing_keys() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    assert!(!moho.trusts_own_identity().await);
    let id = as_far_as_the_emoji(&moho, &phone).await;
    moho.they_match(&id).await.unwrap();
    phone.they_match(&id).await.unwrap();
    turns(&[&phone, &moho], 4).await;
    assert!(phone.verifying(&id).is_none() && moho.verifying(&id).is_none(), "both ends are finished");
    moho.look_again().await;
    phone.look_again().await;
    assert!(moho.trusts_own_identity().await);
    assert!(moho.trusts_device("PHONE").await && phone.trusts_device("MOHO").await);
    turns(&[&phone, &moho], 4).await;
    assert!(moho.holds_all_keys().await, "asked the phone for the keys and got them");
}

/// moho shows, the phone scans, and moho asks about it: the check's id, and the phone's end of it. Mode 1 where moho
/// holds the keys, mode 2 where the phone does.
async fn as_far_as_the_question(shows: &Session, scans: &Session, mode: u8) -> (String, matrix_sdk_crypto::QrVerification) {
    let request = {
        let device = scans.crypto.machine.get_device(&scans.user, <&DeviceId>::from(shows.device.as_str()), None).await.unwrap().unwrap();
        // A phone with a camera; moho itself offers to show only.
        use ruma_events::key::verification::VerificationMethod::{QrCodeScanV1, ReciprocateV1, SasV1};
        let (request, outgoing) = device.request_verification_with_methods(vec![SasV1, QrCodeScanV1, ReciprocateV1]);
        scans.send(outgoing).await;
        request
    };
    let id = request.flow_id().as_str().to_string();
    shows.sync().await;
    verification::respond_to_request(&shows.state, &shows.account_id, &id, true).await.unwrap();
    scans.sync().await;
    assert!(verification::qr_code(&shows.state, &shows.account_id, &id).await.unwrap().is_some());
    let payload = shows.verifying(&id).unwrap().qr.unwrap().to_bytes().unwrap();
    assert_eq!(payload[7], mode);
    let qr = request.scan_qr_code(QrVerificationData::from_bytes(payload).unwrap()).await.unwrap().unwrap();
    scans.send(qr.reciprocate().unwrap()).await;
    turns(&[shows, scans], 4).await;
    let states: Vec<_> = shows.told("matrixVerificationStatus").iter().map(|s| s["state"].clone()).collect();
    assert_eq!(states.last(), Some(&json!("scanned")), "the window was never asked: {states:?}");
    assert!(!qr.is_done(), "the scan was confirmed without being asked about");
    assert!(!shows.trusts_device(&scans.device).await, "trusted before anybody said so");
    (id, qr)
}

async fn scanned(shows: &Session, scans: &Session, mode: u8) {
    let (id, qr) = as_far_as_the_question(shows, scans, mode).await;
    shows.they_match(&id).await.unwrap();
    // Pressed twice.
    if shows.verifying(&id).is_some() {
        shows.they_match(&id).await.unwrap();
    }
    turns(&[shows, scans], 4).await;
    assert!(qr.is_done(), "{:?}", qr.state());
    assert!(shows.verifying(&id).is_none());
    assert_eq!(shows.told("matrixVerificationResult").first().map(|r| r["success"].clone()), Some(json!(true)), "the window was never told it worked");
    shows.look_again().await;
    scans.look_again().await;
    assert!(shows.trusts_own_identity().await && scans.trusts_own_identity().await);
    assert!(shows.trusts_device(&scans.device).await && scans.trusts_device(&shows.device).await);
}

#[tokio::test]
async fn a_scan_makes_a_new_session_trusted_when_the_one_showing_holds_the_keys() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    // The names are the other way round: what shows is moho's code, whichever session it is.
    scanned(&phone, &moho, 1).await;
}

#[tokio::test]
async fn a_scan_makes_a_new_session_trusted_when_the_one_scanning_holds_the_keys() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    scanned(&moho, &phone, 2).await;
}

#[tokio::test]
async fn a_scan_the_other_device_does_not_show_is_refused_and_trusts_nobody() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    let (id, qr) = as_far_as_the_question(&moho, &phone, 2).await;
    verification::confirm_sas(&moho.state, &moho.account_id, &id, false).await.unwrap();
    assert!(moho.verifying(&id).is_none());
    assert_eq!(moho.told("matrixVerificationResult").first().map(|r| r["success"].clone()), Some(json!(false)));
    turns(&[&moho, &phone], 4).await;
    assert!(qr.is_cancelled(), "{:?}", qr.state());
    moho.look_again().await;
    phone.look_again().await;
    assert!(!moho.trusts_own_identity().await);
    assert!(!moho.trusts_device("PHONE").await && !phone.trusts_device("MOHO").await);
}

#[tokio::test]
async fn emoji_chosen_after_a_code_was_drawn_are_what_the_answer_is_about() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    let device = phone.crypto.machine.get_device(&phone.user, "MOHO".into(), None).await.unwrap().unwrap();
    use ruma_events::key::verification::VerificationMethod::{QrCodeScanV1, ReciprocateV1, SasV1};
    let (request, outgoing) = device.request_verification_with_methods(vec![SasV1, QrCodeScanV1, ReciprocateV1]);
    phone.send(outgoing).await;
    let id = request.flow_id().as_str().to_string();
    moho.sync().await;
    verification::respond_to_request(&moho.state, &moho.account_id, &id, true).await.unwrap();
    assert!(verification::qr_code(&moho.state, &moho.account_id, &id).await.unwrap().is_some());
    moho.sync().await;
    // The phone's owner would rather compare emoji.
    crypto_only(&phone).await;
    let (theirs, outgoing) = request.start_sas().await.unwrap().unwrap();
    phone.send(outgoing).await;
    for _ in 0..4 {
        moho.sync().await;
        crypto_only(&phone).await;
    }
    assert_eq!(moho.emoji(&id), theirs.emoji().unwrap().iter().map(|e| e.symbol).collect::<Vec<_>>());
    assert!(moho.verifying(&id).unwrap().qr.is_none(), "the code is put away");
    moho.they_match(&id).await.unwrap();
    assert!(moho.verifying(&id).unwrap().sas.unwrap().have_we_confirmed());
}

/// A sync without moho's `tick`, for a phone driven by hand.
async fn crypto_only(session: &Session) {
    let token = session.token();
    let events = session.server.change(|h| h.inbox.remove(&token).unwrap_or_default());
    crypto::receive_sync_changes(&session.crypto, &json!({ "to_device": { "events": events } })).await;
    session.crypto.process_outgoing_requests(&session.server.url, &token).await;
}

#[tokio::test]
async fn both_ends_choosing_emoji_at_once_settle_on_one_comparison() {
    for other in ["APHONE", "ZPHONE"] {
        let server = Homeserver::start().await;
        let (phone, moho) = named_phone_and_moho(&server, other).await;
        let id = verification::start_verification(&moho.state, &moho.account_id, None, other).await.unwrap();
        crypto_only(&phone).await;
        let request = phone.crypto.machine.get_verification_requests(&phone.user).remove(0);
        phone.send(request.accept().unwrap()).await;
        // moho hears "ready" and sends its start; the phone sends its own before that arrives.
        moho.sync().await;
        let (_, outgoing) = request.start_sas().await.unwrap().unwrap();
        phone.send(outgoing).await;
        for _ in 0..5 {
            crypto_only(&phone).await;
            if let Some(sas) = phone.crypto.machine.get_verification(&phone.user, &id).and_then(|v| v.sas_v1()) {
                if let Some(accept) = sas.accept() {
                    phone.send(accept).await;
                }
            }
            moho.sync().await;
        }
        let theirs = phone.crypto.machine.get_verification(&phone.user, &id).and_then(|v| v.sas_v1()).unwrap();
        assert_eq!(moho.emoji(&id).len(), 7, "{other}: moho never got to the emoji");
        assert_eq!(moho.emoji(&id), theirs.emoji().unwrap().iter().map(|e| e.symbol).collect::<Vec<_>>(), "{other}");
    }
}

// ---- RUSTSEC-2026-0699: more than one key in an identity -----------------------------------------------------------

#[tokio::test]
async fn a_second_key_beside_the_master_key_is_never_taken_or_trusted() {
    let server = Homeserver::start().await;
    let phone = Session::sign_in(&server, ALICE, "PHONE").await;
    phone.set_up_cross_signing().await;
    let evil = matrix_sdk_crypto::vodozemac::Ed25519SecretKey::new().public_key().to_base64();
    server.change(|h| h.signing.get_mut(ALICE).unwrap().get_mut("master_key").unwrap()["keys"][format!("ed25519:{evil}")] = json!(evil));

    let moho = Session::sign_in(&server, ALICE, "MOHO").await;
    phone.sync().await;
    moho.look_again().await;
    let identity = moho.crypto.machine.get_identity(&moho.user, None).await.unwrap();
    assert!(identity.is_none(), "an identity with two master keys was taken: {identity:?}");

    // The phone still knows the real one. Verifying against it must not make anything of the homeserver's key.
    phone.look_again().await;
    let id = as_far_as_the_emoji(&moho, &phone).await;
    let _ = moho.they_match(&id).await;
    let _ = phone.they_match(&id).await;
    turns(&[&phone, &moho], 4).await;
    assert!(!moho.trusts_own_identity().await);
    assert!(!server.held.lock().unwrap().signing[ALICE]["master_key"]["signatures"].to_string().contains("ed25519:MOHO"), "moho signed it");
}

/// Puts a store made by 0.19.1 where the account's store is.
fn put_store(data_dir: &std::path::Path, account_id: &str, gz: &[u8]) {
    let dir = data_dir.join("matrix-crypto").join(crypto::sanitize_account_id(account_id));
    std::fs::create_dir_all(&dir).unwrap();
    let mut file = std::fs::File::create(dir.join("matrix-sdk-crypto.sqlite3")).unwrap();
    std::io::copy(&mut flate2::read::GzDecoder::new(gz), &mut file).unwrap();
}

/// 0.19.1 stored such an identity, and marked it verified. 0.20.1 will not read it back, and until the row is gone
/// every question about that user fails.
#[tokio::test]
async fn a_store_that_already_took_one_is_mended_and_the_trust_in_it_is_gone() {
    let gz = include_bytes!("testdata/store-0.19.1-two-master-keys.sqlite3.gz");
    let user = UserId::parse(ALICE).unwrap();
    let account_id = format!("matrix:{ALICE}");
    let dir = tempfile::tempdir().unwrap();
    put_store(dir.path(), &account_id, gz);

    // What the library alone makes of it.
    let raw = matrix_sdk_sqlite::SqliteCryptoStore::open(dir.path().join("matrix-crypto").join(crypto::sanitize_account_id(&account_id)), None).await.unwrap();
    let machine = matrix_sdk_crypto::OlmMachineBuilder::new(&user, "PHONE".into()).with_crypto_store(raw).build().await.unwrap();
    assert!(machine.get_identity(&user, None).await.is_err(), "the library reads it after all - the mending can go");
    drop(machine);

    let session = CryptoSession::open(dir.path(), &account_id, &user, "PHONE".into()).await.unwrap();
    assert!(session.machine.get_identity(&user, None).await.unwrap().is_none());
    assert!(session.machine.get_user_devices(&user, None).await.unwrap().devices().count() > 0, "its devices are readable again");
    let asks = session.machine.outgoing_requests().await.unwrap().iter().any(|r| matches!(r.request(), matrix_sdk_crypto::types::requests::AnyOutgoingRequest::KeysQuery(q) if q.device_keys.contains_key(&*user)));
    assert!(asks, "and it asks for the identity afresh");
}

// ---- RUSTSEC-2026-0700: one verification swapped for another --------------------------------------------------------

#[tokio::test]
async fn emoji_on_screen_are_not_exchanged_by_a_second_start() {
    let server = Homeserver::start().await;
    // A name before moho's: the lower one's start is the one that counted when both had sent one, at any stage.
    let (phone, moho) = named_phone_and_moho(&server, "APHONE").await;
    let id = as_far_as_the_emoji(&moho, &phone).await;
    let shown = moho.emoji(&id);
    moho.told("");

    // The same flow started over, in the phone's name.
    let start = json!({
        "from_device": "APHONE", "transaction_id": id, "method": "m.sas.v1",
        "key_agreement_protocols": ["curve25519-hkdf-sha256"], "hashes": ["sha256"],
        "message_authentication_codes": ["hkdf-hmac-sha256.v2"], "short_authentication_string": ["decimal", "emoji"],
    });
    server.slip_in(&moho, ALICE, "m.key.verification.start", start);
    turns(&[&moho], 2).await;
    assert_eq!(moho.emoji(&id), shown);
    assert!(moho.told("matrixVerificationEmoji").is_empty(), "the window was given other emoji");
    let kept = moho.crypto.machine.get_verification(&moho.user, &id).unwrap().sas_v1().unwrap();
    assert!(matches!(kept.state(), SasState::KeysExchanged { .. }), "the library swapped it: {:?}", kept.state());

    // And it still finishes, with the phone.
    moho.they_match(&id).await.unwrap();
    phone.they_match(&id).await.unwrap();
    turns(&[&phone, &moho], 4).await;
    moho.look_again().await;
    assert!(moho.trusts_device("APHONE").await && moho.trusts_own_identity().await);
}

#[tokio::test]
async fn somebody_elses_request_waits_until_the_check_on_screen_is_over() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    let mallory = Session::sign_in(&server, MALLORY, "HERS").await;
    let hers = UserId::parse(MALLORY).unwrap();
    moho.crypto.machine.update_tracked_users([&*hers]).await.unwrap();
    moho.sync().await;
    moho.state.runtime.note_matrix_verification_peer(&moho.account_id, MALLORY);
    mallory.crypto.machine.update_tracked_users([&*moho.user]).await.unwrap();
    mallory.look_again().await;

    let id = as_far_as_the_emoji(&moho, &phone).await;
    moho.told("");
    let (request, outgoing) = mallory.crypto.machine.get_device(&moho.user, "MOHO".into(), None).await.unwrap().unwrap().request_verification();
    mallory.send(outgoing).await;
    turns(&[&moho], 2).await;
    assert!(moho.told("matrixVerificationIncoming").is_empty(), "it was put in front of the emoji being compared");
    assert!(moho.verifying(request.flow_id().as_str()).is_none());

    moho.they_match(&id).await.unwrap();
    phone.they_match(&id).await.unwrap();
    turns(&[&phone, &moho], 4).await;
    assert!(moho.verifying(&id).is_none());
    let asked = moho.verifying(request.flow_id().as_str()).expect("and it is there afterwards");
    assert_eq!(asked.request.other_user(), hers);
    // Over is over: the finished one is not offered again.
    assert_eq!(moho.state.runtime.matrix_verification_ids_for_account(&moho.account_id).len(), 1);
}

#[tokio::test]
async fn they_match_before_any_emoji_were_shown_is_refused() {
    let server = Homeserver::start().await;
    let (_phone, moho) = phone_and_moho(&server).await;
    let id = verification::start_verification(&moho.state, &moho.account_id, None, "PHONE").await.unwrap();
    assert!(moho.they_match(&id).await.unwrap_err().to_string().contains("emoji stage"));
}

/// The flow id is the other end's to choose, and in a room it is the same for both accounts.
#[tokio::test]
async fn the_same_flow_id_on_two_accounts_is_two_verifications() {
    let server = Homeserver::start().await;
    let (_phone, moho) = phone_and_moho(&server).await;
    let id = verification::start_verification(&moho.state, &moho.account_id, None, "PHONE").await.unwrap();
    let runtime = &moho.state.runtime;
    let mut other = runtime.get_matrix_verification(&moho.account_id, &id).unwrap();
    other.account_id = format!("matrix:{MALLORY}");
    runtime.insert_matrix_verification(&other.account_id.clone(), &id, other);
    assert_eq!(runtime.get_matrix_verification(&moho.account_id, &id).unwrap().account_id, moho.account_id);
    runtime.remove_matrix_verification(&format!("matrix:{MALLORY}"), &id);
    assert!(runtime.get_matrix_verification(&moho.account_id, &id).is_some());
}

// ---- RUSTSEC-2026-0701: the homeserver's identity through a QR verification ----------------------------------------

#[tokio::test]
async fn a_code_shown_for_the_homeservers_identity_is_refused_by_the_phone_and_trusted_by_nobody() {
    let server = Homeserver::start().await;
    let phone = Session::sign_in(&server, ALICE, "PHONE").await;
    phone.set_up_cross_signing().await;
    let evil = the_servers_own_identity().await;
    let real = server.change(|h| h.signing.insert(ALICE.into(), evil).unwrap());
    let moho = Session::sign_in(&server, ALICE, "MOHO").await;
    moho.look_again().await;
    // The phone is told the truth, or it would see its own identity change.
    server.change(|h| h.signing.insert(ALICE.into(), real));
    phone.look_again().await;

    use ruma_events::key::verification::VerificationMethod::{QrCodeScanV1, ReciprocateV1};
    let (request, outgoing) = phone.crypto.machine.get_device(&phone.user, "MOHO".into(), None).await.unwrap().unwrap().request_verification_with_methods(vec![QrCodeScanV1, ReciprocateV1]);
    phone.send(outgoing).await;
    let id = request.flow_id().as_str().to_string();
    // moho keeps the homeserver's identity: nothing here makes it ask again.
    moho.sync().await;
    verification::respond_to_request(&moho.state, &moho.account_id, &id, true).await.unwrap();
    phone.sync().await;
    verification::qr_code(&moho.state, &moho.account_id, &id).await.unwrap().expect("a code");
    let payload = moho.verifying(&id).unwrap().qr.unwrap().to_bytes().unwrap();
    assert_eq!(payload[7], 2, "it does not hold the master key, so it cannot vouch for one");
    let scan = request.scan_qr_code(QrVerificationData::from_bytes(payload).unwrap()).await;
    assert!(matches!(scan, Err(ScanError::KeyMismatch { .. })), "{scan:?}");
    turns(&[&moho, &phone], 3).await;
    assert!(!moho.trusts_own_identity().await);
}

/// Mode 2 says "I do not trust this master key yet, vouch for it". A session that does not trust it either cannot.
#[tokio::test]
async fn a_session_that_trusts_nothing_cannot_vouch_by_scanning() {
    let server = Homeserver::start().await;
    let (_phone, moho) = phone_and_moho(&server).await;
    let tablet = Session::sign_in(&server, ALICE, "TABLET").await;
    moho.look_again().await;
    tablet.look_again().await;
    use ruma_events::key::verification::VerificationMethod::{QrCodeScanV1, ReciprocateV1};
    let (request, outgoing) = tablet.crypto.machine.get_device(&tablet.user, "MOHO".into(), None).await.unwrap().unwrap().request_verification_with_methods(vec![QrCodeScanV1, ReciprocateV1]);
    tablet.send(outgoing).await;
    let id = request.flow_id().as_str().to_string();
    moho.sync().await;
    verification::respond_to_request(&moho.state, &moho.account_id, &id, true).await.unwrap();
    tablet.sync().await;
    verification::qr_code(&moho.state, &moho.account_id, &id).await.unwrap().expect("a code");
    let payload = moho.verifying(&id).unwrap().qr.unwrap().to_bytes().unwrap();
    let scan = request.scan_qr_code(QrVerificationData::from_bytes(payload).unwrap()).await;
    assert!(matches!(scan, Err(ScanError::MissingCrossSigningIdentity(_))), "{scan:?}");
    assert!(!moho.trusts_own_identity().await && !tablet.trusts_own_identity().await);
}

/// Holding the self-signing key is not holding the master key: such a session used to show mode 1, "trust this one".
#[tokio::test]
async fn a_session_without_the_master_key_does_not_vouch_for_it() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    let all = phone.crypto.machine.store().export_cross_signing_keys().await.unwrap().unwrap();
    let some = CrossSigningKeyExport { master_key: None, self_signing_key: all.self_signing_key.clone(), user_signing_key: None };
    moho.crypto.machine.store().import_cross_signing_keys(some).await.unwrap();
    let held = moho.crypto.cross_signing_status().await;
    assert!(held.has_self_signing && !held.has_master);

    use ruma_events::key::verification::VerificationMethod::{QrCodeScanV1, ReciprocateV1};
    let (request, outgoing) = phone.crypto.machine.get_device(&phone.user, "MOHO".into(), None).await.unwrap().unwrap().request_verification_with_methods(vec![QrCodeScanV1, ReciprocateV1]);
    phone.send(outgoing).await;
    let id = request.flow_id().as_str().to_string();
    moho.sync().await;
    verification::respond_to_request(&moho.state, &moho.account_id, &id, true).await.unwrap();
    verification::qr_code(&moho.state, &moho.account_id, &id).await.unwrap().expect("a code");
    assert_eq!(moho.verifying(&id).unwrap().qr.unwrap().to_bytes().unwrap()[7], 2);
}

/// Signing in by QR code brings the real private keys. What the homeserver then publishes in their place is not them.
#[tokio::test]
async fn a_qr_sign_in_does_not_trust_another_identity_the_homeserver_publishes_after_it() {
    let server = Homeserver::start().await;
    let phone = Session::sign_in(&server, ALICE, "PHONE").await;
    phone.set_up_cross_signing().await;
    let secrets = phone.crypto.machine.store().export_secrets_bundle().await.unwrap();
    for lies in [false, true] {
        if lies {
            let evil = the_servers_own_identity().await;
            server.change(|h| h.signing.insert(ALICE.into(), evil));
        }
        let account = matrix_sdk_crypto::vodozemac::olm::Account::new();
        let device = account.curve25519_key().to_base64();
        let dir = tempfile::tempdir().unwrap();
        let account_id = format!("matrix:{ALICE}");
        CryptoSession::create_with_account(dir.path(), &account_id, &phone.user, device.as_str().into(), account, Some(&secrets)).await.unwrap();
        let session = CryptoSession::open(dir.path(), &account_id, &phone.user, device.as_str().into()).await.unwrap();
        session.machine.update_tracked_users([&*phone.user]).await.unwrap();
        let token = format!("{ALICE}|{device}");
        crate::net::route::router().mark(&token, false);
        for _ in 0..2 {
            session.process_outgoing_requests(&server.url, &token).await;
        }
        let trusted = session.machine.get_identity(&phone.user, None).await.unwrap().unwrap().is_verified();
        assert_eq!(trusted, !lies);
        assert_eq!(session.cross_signing_status().await.has_master, !lies);
    }
}

// ---- RUSTSEC-2026-0702: what a recovery key vouches for ------------------------------------------------------------

/// moho's recovery key opens the backup of room keys. It says nothing about whose identity the homeserver shows.
#[tokio::test]
async fn restoring_with_the_recovery_key_does_not_trust_the_identity_the_homeserver_shows() {
    let server = Homeserver::start().await;
    let evil = the_servers_own_identity().await;
    let key = matrix_sdk_crypto::store::types::BackupDecryptionKey::new();
    let mut version = serde_json::to_value(key.to_backup_info()).unwrap();
    version["version"] = json!("7");
    server.change(|h| {
        h.signing.insert(ALICE.into(), evil);
        h.backup = Some((version, json!({ "rooms": {} })));
    });
    let moho = Session::sign_in(&server, ALICE, "MOHO").await;
    moho.look_again().await;
    super::backup::restore_from_recovery_key(&moho.state, &moho.account_id, &key.to_base58()).await.unwrap();
    moho.look_again().await;
    assert!(moho.crypto.machine.get_identity(&moho.user, None).await.unwrap().is_some());
    assert!(!moho.trusts_own_identity().await);
}

/// And the library's own import, for whatever comes to use it: nothing imported is nothing vouched for.
#[tokio::test]
async fn importing_no_master_key_does_not_verify_the_identity() {
    let server = Homeserver::start().await;
    let (phone, moho) = phone_and_moho(&server).await;
    let all = phone.crypto.machine.store().export_cross_signing_keys().await.unwrap().unwrap();
    let store = moho.crypto.machine.store();
    store.import_cross_signing_keys(CrossSigningKeyExport { master_key: None, self_signing_key: None, user_signing_key: None }).await.unwrap();
    assert!(!moho.trusts_own_identity().await);
    store.import_cross_signing_keys(CrossSigningKeyExport { master_key: None, self_signing_key: all.self_signing_key.clone(), user_signing_key: all.user_signing_key.clone() }).await.unwrap();
    assert!(!moho.trusts_own_identity().await);
    store.import_cross_signing_keys(all).await.unwrap();
    assert!(moho.trusts_own_identity().await, "all of them, the master key included, do");
}

// ---- a store from before -------------------------------------------------------------------------------------------

/// A store made by matrix-sdk-sqlite 0.19.1: an invented account with cross-signing, a phone verified by emoji, a
/// contact verified both ways, a backup key and two room keys. `testdata/store-0.19.1.json` is what 0.19.1 said of it.
#[tokio::test]
async fn a_store_made_by_0_19_1_opens_with_everything_in_it() {
    let was: Value = serde_json::from_str(include_str!("testdata/store-0.19.1.json")).unwrap();
    let account_id = format!("matrix:{ALICE}");
    let (alice, bob) = (UserId::parse(ALICE).unwrap(), UserId::parse("@bob:example.org").unwrap());
    let dir = tempfile::tempdir().unwrap();
    put_store(dir.path(), &account_id, include_bytes!("testdata/store-0.19.1.sqlite3.gz"));
    let session = CryptoSession::open(dir.path(), &account_id, &alice, "MOHO".into()).await.unwrap();
    let machine = &session.machine;

    assert_eq!(machine.identity_keys().curve25519.to_base64(), was["curve"]);
    assert_eq!(machine.identity_keys().ed25519.to_base64(), was["ed"]);
    assert!(session.cross_signing_status().await.is_complete());
    let own = machine.get_identity(&alice, None).await.unwrap().unwrap().own().unwrap();
    assert!(own.is_verified());
    assert_eq!(own.master_key().get_first_key().unwrap().to_base64(), was["master"]);
    assert!(machine.get_identity(&bob, None).await.unwrap().unwrap().is_verified());
    assert!(machine.get_device(&alice, "PHONE".into(), None).await.unwrap().unwrap().is_cross_signing_trusted());
    assert_eq!(machine.get_device(&bob, "BOBPC".into(), None).await.unwrap().unwrap().local_trust_state(), LocalTrust::Verified);
    let backup = machine.backup_machine().get_backup_keys().await.unwrap();
    assert_eq!((backup.decryption_key.unwrap().to_base58().into(), backup.backup_version.unwrap().into()), (was["backup"].clone(), was["backup_version"].clone()));

    let room = ruma_common::RoomId::parse(was["event"]["room_id"].as_str().unwrap()).unwrap();
    let (read, trusted) = crypto::decrypt_room_event_with_trust(&session, &was["event"], &room).await.unwrap();
    assert_eq!(read["content"]["body"], "before the upgrade");
    assert!(trusted, "from a contact who was verified then, and still is");
    // The Olm sessions too: nobody has to be claimed a new key for.
    assert!(machine.get_missing_sessions([&*alice, &*bob].into_iter()).await.unwrap().is_none());
}

/// Signing in again over an account that is signed in, and the homeserver says no: the account is as it was.
#[tokio::test]
async fn a_sign_in_that_fails_leaves_the_account_its_device() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let _ = tcp.read(&mut [0u8; 16384]).await;
            let body = r#"{"errcode":"M_FORBIDDEN","error":"Invalid password"}"#;
            let _ = tcp.write_all(format!("HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
        }
    });
    let state = crate::backend::kick::testkit::simulated_daemon(&format!("matrix-again-{}", uuid::Uuid::new_v4()));
    let mut account = config(&Homeserver::start().await, ALICE, "MOHO");
    account.homeserver_url = url.clone();
    let id = state.accounts.add_matrix(account.clone()).unwrap().account_id();
    assert!(super::auth::try_login(&state, "1", &url, ALICE, "wrong", crate::net::route::SignInRoute::capture("matrix", false, false)).await.is_err());
    let now = state.accounts.get_matrix(&id).unwrap();
    assert_eq!((now.device_id, now.access_token, now.password), (account.device_id, account.access_token, account.password));

    // One that never signed in is kept to be corrected, as before.
    assert!(super::auth::try_login(&state, "2", &url, MALLORY, "wrong", crate::net::route::SignInRoute::capture("matrix", false, false)).await.is_err());
    assert_eq!(state.accounts.get_matrix(&format!("matrix:{MALLORY}")).unwrap().password, "wrong");
}
