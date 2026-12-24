//! The ringing between two clients, step by step, and the whole of it over a made-up server.

use super::*;
use crate::backend::rocketchat::discovery::ServerInfo;
use crate::backend::rocketchat::{api::Api, world::Room};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;

const ME: &str = "me1";
const ADA: &str = "ada1";

fn n(action: &str, uid: &str, call: &str) -> Notice {
    Notice { action: action.into(), uid: uid.into(), rid: "dm".into(), call: call.into() }
}
fn ring(call: &str) -> Step {
    Step::Ring { rid: "dm".into(), call: call.into() }
}
fn quiet(call: &str) -> Step {
    Step::Quiet { rid: "dm".into(), call: call.into() }
}
fn tell(action: &'static str, call: &str) -> Step {
    Step::Tell { to: ADA.into(), action, rid: "dm".into(), call: call.into() }
}
fn placed(call: &str) -> Calls {
    Calls { placed: Some(Placed { call: call.into(), rid: "dm".into(), callee: ADA.into(), joined: false }), ..Default::default() }
}

#[test]
fn a_notice_is_read_and_a_broken_one_is_not() {
    let v = json!([{ "action": "call", "params": { "uid": "u", "rid": "r", "callId": "c" } }]);
    let read = notice_of(v.as_array().unwrap()).unwrap();
    assert_eq!(read, Notice { action: "call".into(), uid: "u".into(), rid: "r".into(), call: "c".into() });
    assert!(notice_of(&[]).is_none());
    assert!(notice_of(&[json!({ "action": "call", "params": { "uid": "u", "rid": "r" } })]).is_none());
    let frame: Value = serde_json::from_str(&tell_frame("me", "you", "accepted", "r", "c")).unwrap();
    assert_eq!(frame["method"], "stream-notify-user");
    assert_eq!(frame["params"], json!(["you/video-conference", { "action": "accepted", "params": { "callId": "c", "uid": "me", "rid": "r" } }]));
}

#[test]
fn a_call_rings_while_the_caller_goes_on_calling_and_stops_ten_seconds_after() {
    let (mut c, t) = (Calls::default(), Instant::now());
    assert_eq!(c.notice(ME, false, t, &n("call", ADA, "1")), vec![ring("1")]);
    c.rings.get_mut("1").unwrap().shown = true;
    assert_eq!(c.notice(ME, false, t + Duration::from_secs(3), &n("call", ADA, "1")), vec![]);
    assert_eq!(c.expire("1", t + Duration::from_secs(12)), vec![], "called again three seconds in");
    assert_eq!(c.expire("1", t + Duration::from_secs(13)), vec![quiet("1")]);
    // Given up, taken on another device, over: each stops it.
    for (action, uid) in [("canceled", ADA), ("join", ME), ("end", ADA)] {
        let mut c = Calls::default();
        c.notice(ME, false, t, &n("call", ADA, "1"));
        assert_eq!(c.notice(ME, false, t, &n(action, uid, "1")), vec![quiet("1")], "{action}");
        assert!(c.rings.is_empty());
    }
    // Taken elsewhere, and the caller's last "call" comes late: stays quiet.
    let mut c = Calls::default();
    c.notice(ME, false, t, &n("call", ADA, "1"));
    c.notice(ME, false, t, &n("join", ME, "1"));
    assert_eq!(c.notice(ME, false, t, &n("call", ADA, "1")), vec![]);
}

#[test]
fn a_call_turned_down_stays_quiet_and_a_second_call_replaces_the_first() {
    let (mut c, t) = (Calls::default(), Instant::now());
    c.notice(ME, false, t, &n("call", ADA, "1"));
    assert_eq!(c.decline("1", t), vec![tell("rejected", "1"), quiet("1")]);
    assert_eq!(c.notice(ME, false, t + Duration::from_secs(3), &n("call", ADA, "1")), vec![]);
    c.notice(ME, false, t, &n("call", ADA, "2"));
    assert_eq!(c.notice(ME, false, t, &n("call", ADA, "3")), vec![tell("rejected", "2"), quiet("2"), ring("3")]);
}

#[test]
fn the_servers_own_ring_counts_only_with_the_conference_window() {
    let (mut c, t) = (Calls::default(), Instant::now());
    assert_eq!(c.notice(ME, false, t, &n("ring", ADA, "1")), vec![]);
    assert_eq!(c.notice(ME, true, t, &n("ring", ADA, "1")), vec![ring("1")]);
    // Nobody waits for word of it: turning it down tells nobody, and it may ring again.
    assert_eq!(c.decline("1", t), vec![quiet("1")]);
    assert_eq!(c.notice(ME, true, t, &n("ring", ADA, "1")), vec![ring("1")]);
    // Answering it is joining it.
    let (steps, waiting) = c.answer("1", t).unwrap();
    assert_eq!(steps, vec![quiet("1")]);
    assert!(waiting.is_none() && c.rings.is_empty());
}

#[test]
fn an_answer_waits_for_the_callers_word() {
    let t = Instant::now();
    let answered = |then: &str| {
        let mut c = Calls::default();
        c.notice(ME, false, t, &n("call", ADA, "1"));
        let (steps, waiting) = c.answer("1", t).unwrap();
        assert_eq!(steps, vec![quiet("1"), tell("accepted", "1")]);
        assert!(c.answer("1", t).is_err(), "answered once");
        assert_eq!(c.notice(ME, false, t, &n("call", ADA, "1")), vec![], "a late call does not ring again");
        assert_eq!(c.expire("1", t + Duration::from_secs(60)), vec![]);
        c.notice(ME, false, t, &n(then, ADA, "1"));
        assert!(c.rings.is_empty());
        waiting.unwrap().try_recv().unwrap()
    };
    assert_eq!(answered("confirmed"), Ok(()));
    assert!(answered("canceled").unwrap_err().contains("hung up"));
    assert!(answered("end").unwrap_err().contains("ended the call"));
    assert!(Calls::default().answer("1", t).is_err());
}

#[test]
fn the_caller_confirms_joins_and_stops() {
    let t = Instant::now();
    let done = |joined| Step::Answered { rid: "dm".into(), call: "1".into(), joined };
    let mut c = placed("1");
    assert_eq!(c.notice(ME, false, t, &n("accepted", ADA, "other")), vec![]);
    assert_eq!(c.notice(ME, false, t, &n("accepted", ADA, "1")), vec![tell("confirmed", "1"), done(false)]);
    assert_eq!(c.notice(ME, false, t, &n("join", ADA, "1")), vec![], "said once");
    // Joined without asking (a phone that was pushed): nothing to confirm.
    assert_eq!(placed("1").notice(ME, false, t, &n("join", ADA, "1")), vec![done(false)]);
    let failed = |how, cancel| Step::Failed { rid: "dm".into(), call: "1".into(), how, cancel };
    assert_eq!(placed("1").notice(ME, false, t, &n("rejected", ADA, "1")), vec![failed("declined", true)]);
    assert_eq!(placed("1").notice(ME, false, t, &n("end", ME, "1")), vec![failed("ended", false)]);
    assert_eq!(placed("1").give_up("1", "unanswered"), vec![tell("canceled", "1"), failed("unanswered", true)]);
    assert_eq!(placed("1").give_up("2", "unanswered"), vec![]);
    // In it from another device already: it rings on, and giving up does not end it.
    let mut c = placed("1");
    assert_eq!(c.notice(ME, false, t, &n("join", ME, "1")), vec![]);
    assert_eq!(c.give_up("1", "cancelled"), vec![tell("canceled", "1"), failed("cancelled", false)]);
}

fn record(status: i64, over: bool, direct: bool, users: Value) -> Value {
    json!({
        "_id": "c1", "rid": "dm", "type": if direct { "direct" } else { "videoconference" }, "status": status,
        "createdBy": { "_id": ADA, "name": "Ada Example", "username": "ada" }, "users": users, "messages": { "started": "m1" },
        "endedAt": if over { json!("2026-12-24T10:00:00.000Z") } else { Value::Null },
    })
}

#[test]
fn a_calls_message_says_how_it_stands() {
    let shown = |v: Value, own: &str| {
        let e = card(&standing(&v, own).unwrap());
        assert_eq!((e.kind.as_deref(), e.target.as_deref()), (Some("call"), Some("c1")));
        assert!(e.cta.as_ref().is_none_or(|c| c.url.is_none()));
        (e.title.unwrap(), e.description.unwrap_or_default(), e.cta.map(|c| c.label).unwrap_or_default())
    };
    let is = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
    assert_eq!(shown(record(0, false, true, json!([])), ME), is("Calling", "Waiting for an answer", ""));
    assert_eq!(shown(record(1, false, false, json!([])), ME), is("Call going on", "Started by Ada Example", "Join"));
    let two = json!([{ "_id": ADA, "name": "Ada Example", "username": "ada" }, { "_id": "b", "username": "bo", "joined": true }, { "_id": "x", "username": "xi", "joined": false }]);
    assert_eq!(shown(record(1, false, false, two.clone()), ME), is("Call going on", "Ada Example and bo joined", "Join"));
    assert_eq!(shown(record(3, true, false, two.clone()), ME), is("Call ended", "Ada Example and bo joined", ""));
    assert_eq!(shown(record(2, true, false, two.clone()), ME), is("Call ended", "Ada Example and bo joined", ""), "24 hours on, but people were in it");
    assert_eq!(shown(record(2, true, false, json!([])), ME), is("Call ended", "Nobody answered", ""));
    assert_eq!(shown(record(4, true, true, json!([])), ME), is("Call ended", "Nobody answered", "Call back"));
    assert_eq!(shown(record(3, true, true, two), ADA), is("Call ended", "Ada Example and bo joined", "Call again"));
    let names: Vec<String> = ["a", "b", "c", "d", "e"].map(String::from).to_vec();
    assert_eq!((people(&names[..3]), people(&names)), ("a, b and c".into(), "a, b and 3 more".into()));
    assert!(standing(&record(1, false, false, json!([{ "_id": ME, "username": "me", "joined": false, "declined": true }])), ME).unwrap().declined);
    assert_eq!(call_of(&json!({ "blocks": [{ "type": "section" }, { "type": "video_conf", "callId": "c9" }] })), Some("c9"));
    assert_eq!(call_of(&json!({ "blocks": [{ "type": "actions" }] })), None);
}

#[test]
fn a_call_is_offered_only_where_the_server_allows_one() {
    let mut w = World { own_id: ME.into(), own_username: "me".into(), own_roles: vec!["user".into()], ..Default::default() };
    let room = |kind, id: &str| Room { id: id.into(), kind, uids: vec![], ..Default::default() };
    w.rooms.insert("dm".into(), Room { uids: vec![ME.into(), ADA.into()], ..room(RoomKind::Direct, "dm") });
    w.rooms.insert("self".into(), Room { uids: vec![ME.into()], ..room(RoomKind::Direct, "self") });
    w.rooms.insert("ro".into(), Room { read_only: true, ..room(RoomKind::Channel, "ro") });
    w.rooms.insert("fed".into(), Room { federated: true, ..room(RoomKind::Channel, "fed") });
    w.rooms.insert("muted".into(), Room { muted_usernames: vec!["me".into()], ..room(RoomKind::Group, "muted") });
    w.rooms.insert("team".into(), Room { team_main: true, ..room(RoomKind::Group, "team") });
    let table = |who: &str| HashMap::from([("call-management".to_string(), vec![who.to_string()]), ("post-readonly".to_string(), vec!["owner".to_string()])]);
    let server = ServerInfo::default();
    let (users, owners) = (table("user"), table("owner"));
    assert!(can_start(&w, &server, Some(&users), "dm"));
    assert!(can_start(&w, &server, Some(&users), "team"));
    for rid in ["self", "ro", "fed", "muted", "elsewhere"] {
        assert!(!can_start(&w, &server, Some(&users), rid), "{rid}");
    }
    assert!(!can_start(&w, &server, Some(&owners), "dm"));
    // A role in the room counts as much as one on the server; with no table the server is left to say.
    w.rooms.get_mut("ro").unwrap().roles = vec!["owner".into()];
    assert!(can_start(&w, &server, Some(&owners), "ro"));
    assert!(can_start(&w, &server, None, "dm"));
    let off = ServerInfo { calls_in_dms: false, calls_in_teams: false, ..Default::default() };
    assert!(!can_start(&w, &off, None, "dm") && !can_start(&w, &off, None, "team"));
    let fed = ServerInfo { federated_calls: true, conference_window: true, ..Default::default() };
    assert!(can_start(&w, &fed, None, "fed"));
}

#[test]
fn refusals_are_in_words() {
    let said = |code: &str| in_words(ApiError::Refused { status: 400, error_type: code.into(), message: code.into() }).to_string();
    for code in ["no-videoconf-provider-app", "video-conf-provider-not-configured", "invalid-params", "invalid-call-target", "failed-to-get-url", ""] {
        let words = said(code);
        assert!(words.contains(' ') && (code.is_empty() || !words.contains(code)), "{words}");
    }
    assert!(said("something-new").contains("something-new"));
    assert_eq!(said("A sentence of the server's."), "A sentence of the server's.");
}

/// A server that answers by path, and what it was asked.
async fn server(answers: Vec<(&'static str, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let asked: Arc<Mutex<Vec<String>>> = Default::default();
    let log = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, answers) = (log.clone(), answers.clone());
            tokio::spawn(async move {
                let mut got = Vec::new();
                loop {
                    let mut buf = [0u8; 4096];
                    let read = sock.read(&mut buf).await.unwrap_or(0);
                    got.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    let whole = text.find("\r\n\r\n").is_some_and(|end| {
                        let length = text[..end].lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                        got.len() >= end + 4 + length
                    });
                    if whole || read == 0 {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&got).to_string();
                let line = text.lines().next().unwrap_or("").to_string();
                log.lock().unwrap().push(format!("{line} {}", text.split("\r\n\r\n").nth(1).unwrap_or("")));
                let (status, body) = answers.iter().find(|(path, _)| line.contains(path)).map(|(_, v)| ("200 OK", v.to_string())).unwrap_or(("400 Bad Request", json!({ "success": false, "error": "invalid-call" }).to_string()));
                let _ = sock.write_all(format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    (root, asked)
}

/// An account in one conversation with Ada, on that server.
fn account(name: &str, root: &str) -> (AppState, Handle, UnboundedReceiver<String>, String) {
    let state = crate::backend::kick::testkit::simulated_daemon(&format!("rc-calls-{name}"));
    let (ddp, frames) = tokio::sync::mpsc::unbounded_channel();
    let mut world = World { own_id: ME.into(), own_username: "me".into(), ..Default::default() };
    let room = Room { id: "dm".into(), kind: RoomKind::Direct, uids: vec![ME.into(), ADA.into()], usernames: vec!["me".into(), "ada".into()], ..Default::default() };
    world.rooms.insert("dm".into(), room.clone());
    let handle = Handle {
        account_id: "rocketchat:chat.example.org:me1".into(),
        api: Arc::new(Api::new("", root, Some(ME.into()), Some("t".into()))),
        server: Arc::new(ServerInfo::default()),
        world: Arc::new(Mutex::new(world)),
        ddp,
        e2ee: Default::default(),
        calls: Default::default(),
    };
    crate::backend::rocketchat::events::register_room(&state, &handle, &room);
    let buffer = messages::buffer_of(&state, &handle.account_id, "dm").expect("a conversation").id;
    (state, handle, frames, buffer)
}

/// The action of the next notice sent to Ada.
fn sent(frames: &mut UnboundedReceiver<String>) -> Option<String> {
    let frame: Value = serde_json::from_str(&frames.try_recv().ok()?).unwrap();
    assert_eq!(frame["params"][0], "ada1/video-conference");
    frame["params"][1]["action"].as_str().map(str::to_string)
}

fn arrives(state: &AppState, handle: &Handle, action: &str, uid: &str) {
    heard(state, handle, &[json!({ "action": action, "params": { "uid": uid, "rid": "dm", "callId": "c1" } })]);
}

const WITH: With = With { mic: true, cam: false, leave_route: false };

#[tokio::test]
async fn a_call_is_answered_with_the_callers_go_ahead() {
    let (root, asked) = server(vec![("capabilities", json!({ "providerName": "jitsi", "capabilities": { "cam": true }, "success": true })), ("video-conference.join", json!({ "url": "https://meet.example.org/c1", "success": true }))]).await;
    let (state, handle, mut frames, buffer) = account("answer", &root);
    learn_provider(&handle).await;
    let mut events = state.events.subscribe();
    arrives(&state, &handle, "call", ADA);
    let rang = events.try_recv().unwrap();
    assert_eq!((rang.name, rang.data["bufferId"].as_str(), rang.data["ringing"].as_bool(), rang.data["video"].as_bool()), ("incomingCall", Some(buffer.as_str()), Some(true), Some(true)));
    assert_eq!(ringing(&state, &handle).len(), 1);
    let answering = tokio::spawn({
        let (state, handle) = (state.clone(), handle.clone());
        async move { answer(&state, &handle, "c1", WITH).await }
    });
    while ringing(&state, &handle).len() == 1 {
        tokio::task::yield_now().await;
    }
    assert_eq!(sent(&mut frames).as_deref(), Some("accepted"));
    assert!(!asked.lock().unwrap().iter().any(|a| a.contains("join")), "not joined before the caller confirms");
    arrives(&state, &handle, "confirmed", ADA);
    assert_eq!(answering.await.unwrap().unwrap()["url"], "https://meet.example.org/c1");
    let log = asked.lock().unwrap().clone();
    assert!(log.iter().any(|a| a.starts_with("POST /api/v1/video-conference.join") && a.contains(r#""callId":"c1""#) && a.contains(r#""cam":false"#)), "{log:?}");
}

#[tokio::test]
async fn an_answer_nobody_confirms_fails_in_words() {
    let (state, handle, _frames, _) = account("unconfirmed", "http://127.0.0.1:1");
    arrives(&state, &handle, "call", ADA);
    let why = accept(&state, &handle, "c1", Duration::from_millis(20)).await.unwrap_err().to_string();
    assert!(why.contains("did not respond"), "{why}");
    assert!(calls(&handle).rings.is_empty());
}

#[tokio::test]
async fn a_direct_call_rings_the_other_until_they_accept() {
    let (root, asked) = server(vec![("video-conference.start", json!({ "data": { "type": "direct", "callId": "c1", "calleeId": ADA, "providerName": "jitsi" }, "success": true }))]).await;
    let (state, handle, mut frames, buffer) = account("place", &root);
    let mut events = state.events.subscribe();
    let begun = start(&state, &handle, "dm", None, WITH).await.unwrap();
    assert_eq!(begun, json!({ "callId": "c1", "rings": true, "url": null }));
    assert!(start(&state, &handle, "dm", None, WITH).await.unwrap_err().to_string().contains("already"));
    let said = events.try_recv().unwrap();
    assert_eq!((said.name, said.data["state"].as_str(), said.data["bufferId"].as_str()), ("rocketchatCall", Some("calling"), Some(buffer.as_str())));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sent(&mut frames).as_deref(), Some("call"));
    arrives(&state, &handle, "accepted", ADA);
    assert_eq!(sent(&mut frames).as_deref(), Some("confirmed"));
    assert_eq!(events.try_recv().unwrap().data["state"], "answered");
    assert!(asked.lock().unwrap()[0].contains(r#""allowRinging":true"#));
}

#[tokio::test]
async fn a_call_nobody_answers_is_given_up_after_ten_tries() {
    let (root, asked) = server(vec![("video-conference.cancel", json!({ "success": true }))]).await;
    let (state, handle, mut frames, _) = account("unanswered", &root);
    let mut events = state.events.subscribe();
    let p = Placed { call: "c1".into(), rid: "dm".into(), callee: ADA.into(), joined: false };
    calls(&handle).placed = Some(p.clone());
    keep_calling(&state, &handle, p, Duration::from_millis(2));
    while calls(&handle).placed.is_some() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut said: Vec<String> = Vec::new();
    while let Some(action) = sent(&mut frames) {
        said.push(action);
    }
    assert_eq!((said.len(), said[..10].iter().all(|a| a == "call"), said.last().map(String::as_str)), (11, true, Some("canceled")));
    assert_eq!(events.recv().await.unwrap().data["state"], "unanswered");
    for _ in 0..200 {
        if asked.lock().unwrap().iter().any(|a| a.contains("video-conference.cancel") && a.contains("c1")) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the server was not told: {:?}", asked.lock().unwrap());
}

#[tokio::test]
async fn a_calls_message_is_a_card_kept_up_to_date() {
    let (root, _) = server(vec![("video-conference.info", record(4, true, true, json!([])))]).await;
    let (state, handle, _frames, buffer) = account("card", &root);
    let msg = json!({ "_id": "m1", "rid": "dm", "t": "videoconf", "msg": "", "ts": "2026-12-24T09:59:00.000Z", "u": { "_id": ADA, "username": "ada" }, "blocks": [{ "type": "video_conf", "callId": "c1" }] });
    assert!(messages::record(&state, &handle, &msg));
    let shown = || state.store.get_message(&buffer, "m1").unwrap().unwrap().embeds[0].title.clone().unwrap();
    assert_eq!(shown(), "Video call");
    // The caller gave up and said nothing: the call's record stops the ring as well.
    arrives(&state, &handle, "call", ADA);
    info(&state, &handle, "c1").await.unwrap();
    assert_eq!(shown(), "Call ended");
    assert!(calls(&handle).rings.is_empty());
}

#[tokio::test]
async fn a_lost_connection_ends_what_was_ringing() {
    let (state, handle, _frames, _) = account("lost", "http://127.0.0.1:1");
    arrives(&state, &handle, "call", ADA);
    calls(&handle).placed = Some(Placed { call: "c2".into(), rid: "dm".into(), callee: ADA.into(), joined: false });
    let mut events = state.events.subscribe();
    disconnected(&state, &handle);
    assert_eq!(events.try_recv().unwrap().data["ringing"], false);
    assert_eq!(events.try_recv().unwrap().data["state"], "lost");
}

#[tokio::test]
async fn a_routed_account_opens_no_page_unless_told_to() {
    let (state, mut handle, _frames, _) = account("routed", "http://127.0.0.1:1");
    handle.account_id = "rocketchat:chat.example.org:routed".into();
    crate::net::route::router().mark(&handle.account_id, true);
    for said in [join(&handle, "c1", WITH).await, start(&state, &handle, "dm", None, WITH).await, answer(&state, &handle, "c1", WITH).await] {
        assert!(said.unwrap_err().to_string().contains("real IP address"));
    }
    let agreed = join(&handle, "c1", With { leave_route: true, ..WITH }).await.unwrap_err().to_string();
    assert!(!agreed.contains("real IP address"), "{agreed}");
    crate::net::route::router().mark(&handle.account_id, false);
}
