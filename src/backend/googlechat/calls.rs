//! A conversation's calls and huddles: which is going on, whether it rings, and starting one.
//!
//! The call itself is a Google Meet meeting, held by the window (moho's `main/google-meet.ts`); this is what Google Chat
//! says of it. It says so in three places:
//!
//! - a message with a link to a meeting (`VideoCallMetadata`), which is what "add a video meeting" posts, from any kind
//!   of account. It says where the meeting is and nothing about whether it still goes on;
//! - a message about a call or a huddle (`GsuiteIntegrationMetadata.call_data`), which says it started, was missed or
//!   ended, and is updated in place;
//! - the conversation itself (`SpaceIntegrationPayload` of type CALL, in the conversation list and in a "group updated"
//!   event), with the same words.
//!
//! The second and third are read from the published schema (see `proto/googlechat.proto`) and have not been seen live:
//! they come with Google Workspace. Two things the schema does not have, so neither does this: who is in a call (it only
//! says when that list last changed), and a request that starts a huddle as such. `CreateVideoCallRequest` names the
//! conversation and nothing else, so what is started from here is a call, and Google decides how to announce it.
//!
//! A direct message's call rings, for as long as one has a use, unless the account goes through Tor or a proxy: such an
//! account can take no call.

use super::world::{self, ActiveHuddle, World};
use super::{people, pb, Group, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use serde_json::{json, Value};

/// How long a meeting's link is offered as a call that may still go on, when nothing says it ended.
const LINK_COUNTS_FOR: i64 = 2 * 60 * 60;
/// The same for a call said to have started and never to have ended: long past any call, it is a word that got lost.
const STATED_COUNTS_FOR: i64 = 24 * 60 * 60;
/// How new such a link has to be for "call" to mean joining it: after that the others have most likely gone, and
/// joining would ring nobody.
const LINK_IS_FRESH_FOR: i64 = 2 * 60;
const RINGS_FOR: i64 = 45;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Started,
    Missed,
    Ended,
}

/// A call as a message or a conversation tells of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Told {
    pub url: String,
    pub code: String,
    pub huddle: bool,
    pub status: Status,
    /// Whether Google says how the call stands, rather than only where a meeting is.
    pub stated: bool,
}

/// The address of a meeting: the one given if it is Meet's own, else its code's.
fn address(url: &str, code: &str) -> Option<String> {
    if url.starts_with("https://meet.google.com/") {
        return Some(url.to_string());
    }
    let plain = !code.is_empty() && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    plain.then(|| format!("https://meet.google.com/{code}"))
}

fn from_metadata(call: Option<&pb::CallMetadata>, status: Status) -> Option<Told> {
    let meet = call?.meet_metadata.as_ref()?;
    let url = address(meet.meeting_url(), meet.meeting_code())?;
    Some(Told { url, code: meet.meeting_code().to_string(), huddle: meet.meeting_type() == pb::MeetingType::Huddle, status, stated: true })
}

pub fn of_annotation(annotation: &pb::Annotation) -> Option<Told> {
    use pb::annotation::Metadata;
    use pb::call_annotation_data::CallStatus;
    match annotation.metadata.as_ref()? {
        Metadata::VideoCallMetadata(call) if !call.should_not_render() => {
            let space = call.meeting_space.as_ref()?;
            let url = address(space.meeting_url(), space.meeting_code())?;
            Some(Told { url, code: space.meeting_code().to_string(), huddle: false, status: Status::Started, stated: false })
        }
        Metadata::GsuiteIntegrationMetadata(m) => {
            let call = m.call_data.as_ref()?;
            let status = match call.call_status() {
                CallStatus::CallStarted => Status::Started,
                CallStatus::CallMissed => Status::Missed,
                CallStatus::CallEnded => Status::Ended,
                CallStatus::Unspecified => return None,
            };
            from_metadata(call.call_metadata.as_ref(), status)
        }
        _ => None,
    }
}

pub fn of_message(message: &pb::Message) -> Option<Told> {
    message.annotations.iter().find_map(of_annotation)
}

/// The call a conversation says it has.
pub fn of_payloads(payloads: &[pb::SpaceIntegrationPayload]) -> Option<Told> {
    use pb::call_space_integration_payload::CallStatus;
    payloads.iter().find_map(|p| {
        let call = p.call_integration_payload.as_ref()?;
        let status = match call.call_status() {
            CallStatus::CallStarted => Status::Started,
            CallStatus::CallMissed => Status::Missed,
            CallStatus::CallEnded => Status::Ended,
            CallStatus::Unspecified => return None,
        };
        from_metadata(call.call_metadata.as_ref(), status)
    })
}

/// What a call's message says, where Google's own text for it may be nothing.
pub fn words(told: &Told, by: &str) -> Option<String> {
    let what = if told.huddle { "huddle" } else { "call" };
    if !told.stated {
        return None;
    }
    Some(match told.status {
        Status::Started if by.is_empty() => format!("A {what} started"),
        Status::Started => format!("{by} started a {what}"),
        Status::Missed => format!("Missed {what}"),
        Status::Ended => format!("The {what} ended"),
    })
}

#[derive(Debug, PartialEq)]
enum Change {
    Nothing,
    /// It is going on, as now held.
    On,
    /// The one that was held is over.
    Over,
}

/// Where and when something was said of a call. `message` is empty where the conversation itself said it.
struct Said<'a> {
    message: &'a str,
    author: &'a str,
    at: i64,
}

fn same(held: &ActiveHuddle, told: &Told, message: &str) -> bool {
    held.meeting_url == told.url || (!told.code.is_empty() && held.meeting_code == told.code) || (!message.is_empty() && held.message_id == message)
}

fn take(world: &mut World, group: &Group, buffer_id: &str, told: &Told, said: &Said<'_>, now: i64) -> Change {
    let held = world.huddles.get(group);
    if told.status != Status::Started {
        // Only this one: an old call read from history does not end the one going on now.
        if held.is_some_and(|h| same(h, told, said.message)) {
            world.huddles.remove(group);
            return Change::Over;
        }
        return Change::Nothing;
    }
    if now - said.at > if told.stated { STATED_COUNTS_FOR } else { LINK_COUNTS_FOR } {
        return Change::Nothing;
    }
    let again = held.filter(|h| same(h, told, said.message));
    if again.is_none() && held.is_some_and(|h| h.started_at > said.at) {
        return Change::Nothing;
    }
    // The conversation saying it has the call its message told of adds nothing to what the message said.
    let (message_id, starter_id, started_at) = match again {
        Some(h) if said.message.is_empty() || said.author.is_empty() => (h.message_id.clone(), h.starter_id.clone(), h.started_at),
        _ => (said.message.to_string(), said.author.to_string(), said.at),
    };
    let huddle = told.huddle || again.is_some_and(|h| h.kind == "huddle");
    let stated = told.stated || again.is_some_and(|h| h.stated);
    let starter_name = if starter_id.is_empty() { String::new() } else { world.name_of(&starter_id) };
    let avatar_url = world.people.get(&starter_id).and_then(|p| p.avatar.clone());
    let next = ActiveHuddle {
        buffer_id: buffer_id.to_string(),
        message_id,
        meeting_url: told.url.clone(),
        meeting_code: told.code.clone(),
        // The one person known to have been in it. Google Chat names no others.
        participants: if starter_id.is_empty() { Vec::new() } else { vec![world::HuddleParticipant { user_id: starter_id.clone(), name: starter_name.clone(), avatar_url }] },
        starter_id,
        starter_name,
        started_at,
        active: true,
        kind: if huddle { "huddle" } else { "call" },
        stated,
    };
    if held == Some(&next) {
        return Change::Nothing;
    }
    world.huddles.insert(group.clone(), next);
    Change::On
}

/// Whether a call just told of rings here: a direct message with one other person, begun by them, a moment ago. A link
/// with words around it is something said about a meeting and not a call.
fn rings(world: &World, group: &Group, told: &Told, said: &Said<'_>, text: &str, now: i64) -> bool {
    let alone_with_them = group.is_dm() && world.conversations.get(group).is_some_and(|c| c.members.iter().filter(|m| **m != world.own_id).count() == 1);
    let bare = told.stated || text.trim().is_empty() || text.trim() == told.url;
    alone_with_them && bare && told.status == Status::Started && !said.author.is_empty() && said.author != world.own_id && now - said.at < RINGS_FOR
}

fn tell(state: &AppState, handle: &Handle, group: &Group, buffer_id: &str, change: Change) {
    let huddle = match change {
        Change::Nothing => return,
        Change::On => json!(handle.world().huddles.get(group)),
        Change::Over => {
            silence(state, handle, group);
            Value::Null
        }
    };
    state.events.emit("googlechatHuddle", json!({ "bufferId": buffer_id, "huddle": huddle }));
}

/// Takes what a message says of a call, whether it is new, changed, or read from history.
pub fn note(state: &AppState, handle: &Handle, group: &Group, buffer_id: &str, message: &pb::Message) {
    let Some(told) = of_message(message) else { return };
    let id = message.id.as_ref().map(|m| m.message_id()).unwrap_or("");
    let author = message.creator.as_ref().and_then(|c| c.user_id.as_ref()).map(|u| u.id()).unwrap_or("");
    let now = chrono::Utc::now().timestamp();
    let sent = super::micros_to_secs(message.create_time());
    let said = Said { message: id, author, at: if sent > 0 { sent } else { now } };
    let (change, ring) = {
        let mut world = handle.world();
        let change = take(&mut world, group, buffer_id, &told, &said, now);
        let ring = change == Change::On && rings(&world, group, &told, &said, message.text_body(), now);
        (change, ring)
    };
    tell(state, handle, group, buffer_id, change);
    if ring {
        self::ring(state, handle, group, &told.url);
    }
}

/// Takes what a conversation says of the call it has. `before` is what it had, where that is known: a call that was there
/// and no longer is, is over.
pub fn note_payloads(state: &AppState, handle: &Handle, group: &Group, payloads: &[pb::SpaceIntegrationPayload], before: Option<&[pb::SpaceIntegrationPayload]>) {
    let told = match (of_payloads(payloads), before.and_then(of_payloads)) {
        (Some(told), _) => told,
        (None, Some(was)) => Told { status: Status::Ended, ..was },
        (None, None) => return,
    };
    let Some(buffer) = world::buffer_of(state, &handle.account_id, group) else { return };
    let now = chrono::Utc::now().timestamp();
    let change = take(&mut handle.world(), group, &buffer.id, &told, &Said { message: "", author: "", at: now }, now);
    tell(state, handle, group, &buffer.id, change);
}

/// A message was deleted, and the call it told of with it.
pub fn forget(state: &AppState, handle: &Handle, group: &Group, buffer_id: &str, message_id: &str) {
    let gone = {
        let mut world = handle.world();
        let told_of = !message_id.is_empty() && world.huddles.get(group).is_some_and(|h| h.message_id == message_id);
        told_of && world.huddles.remove(group).is_some()
    };
    if gone {
        tell(state, handle, group, buffer_id, Change::Over);
    }
}

fn ring(state: &AppState, handle: &Handle, group: &Group, url: &str) {
    if crate::net::route::router().call_refusal(&handle.account_id).is_some() {
        return;
    }
    handle.world().ringing.insert(group.clone(), url.to_string());
    say_ringing(state, handle, group, true);
    let (state, handle, group, url) = (state.clone(), handle.clone(), group.clone(), url.to_string());
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(RINGS_FOR as u64)).await;
        // Another call may have begun to ring since; that one has its own time.
        if handle.world().ringing.get(&group) == Some(&url) {
            silence(&state, &handle, &group);
        }
    });
}

fn say_ringing(state: &AppState, handle: &Handle, group: &Group, ringing: bool) {
    if let Some(buffer) = world::buffer_of(state, &handle.account_id, group) {
        state.events.emit("incomingCall", ringing_json(handle, group, &buffer.id, ringing));
    }
}

fn ringing_json(handle: &Handle, group: &Group, buffer_id: &str, ringing: bool) -> Value {
    json!({ "accountId": handle.account_id, "bufferId": buffer_id, "channelId": group.remote_id(), "ringing": ringing })
}

/// Stops a conversation's ringing: answered, turned down, over, or long enough.
pub fn silence(state: &AppState, handle: &Handle, group: &Group) {
    if handle.world().ringing.remove(group).is_some() {
        say_ringing(state, handle, group, false);
    }
}

/// What rings now, for a window that opens in the middle of it.
pub fn ringing(state: &AppState, handle: &Handle) -> Vec<Value> {
    let groups: Vec<Group> = handle.world().ringing.keys().cloned().collect();
    groups.iter().filter_map(|g| world::buffer_of(state, &handle.account_id, g).map(|b| ringing_json(handle, g, &b.id, true))).collect()
}

pub fn list(handle: &Handle) -> Vec<ActiveHuddle> {
    handle.world().huddles.values().cloned().collect()
}

pub fn group_of(buffer: &Buffer) -> Result<Group, String> {
    buffer.remote_id.as_deref().and_then(Group::from_remote_id).ok_or_else(|| "not a Google Chat conversation".to_string())
}

fn allowed(handle: &Handle) -> Result<(), String> {
    match crate::net::route::router().call_refusal(&handle.account_id) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Whether "call" in a conversation means joining the one that is held, rather than beginning another.
fn still_on(huddle: &ActiveHuddle, now: i64) -> bool {
    huddle.stated || now - huddle.started_at < LINK_IS_FRESH_FOR
}

/// Calls in a conversation: the call going on there, or a new one, announced in it.
pub async fn start(state: &AppState, handle: &Handle, buffer: &Buffer) -> Result<ActiveHuddle, String> {
    allowed(handle)?;
    let group = group_of(buffer)?;
    silence(state, handle, &group);
    let held = handle.world().huddles.get(&group).cloned();
    if let Some(huddle) = held.filter(|h| still_on(h, chrono::Utc::now().timestamp())) {
        return Ok(huddle);
    }
    let url = people::create_meet_link(state, handle, buffer).await?;
    // The message that announces it has been read by now, and the call with it.
    let held = handle.world().huddles.get(&group).cloned();
    if let Some(huddle) = held.filter(|h| url.as_deref().is_none_or(|u| h.meeting_url == u)) {
        return Ok(huddle);
    }
    let url = url.and_then(|u| address(&u, "")).ok_or("Google Chat made a call and did not say where it is")?;
    let code = url.trim_start_matches("https://meet.google.com/").split(['?', '/']).next().unwrap_or("").to_string();
    let told = Told { url, code, huddle: false, status: Status::Started, stated: false };
    let now = chrono::Utc::now().timestamp();
    let (change, huddle) = {
        let mut world = handle.world();
        let own = world.own_id.clone();
        let change = take(&mut world, &group, &buffer.id, &told, &Said { message: "", author: &own, at: now }, now);
        (change, world.huddles.get(&group).cloned())
    };
    tell(state, handle, &group, &buffer.id, change);
    huddle.ok_or_else(|| "Google Chat made a call and did not say where it is".to_string())
}

/// The call going on in a conversation, to be joined.
pub fn join(state: &AppState, handle: &Handle, buffer: &Buffer) -> Result<ActiveHuddle, String> {
    allowed(handle)?;
    let group = group_of(buffer)?;
    silence(state, handle, &group);
    let held = handle.world().huddles.get(&group).cloned();
    held.ok_or_else(|| "there is no call going on in this conversation any more".to_string())
}

/// Puts a call's banner away.
pub fn dismiss(state: &AppState, handle: &Handle, buffer: &Buffer) -> Result<(), String> {
    let group = group_of(buffer)?;
    handle.world().huddles.remove(&group);
    tell(state, handle, &group, &buffer.id, Change::Over);
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::backend::googlechat::world::Conversation;

    const URL: &str = "https://meet.google.com/abc-defg-hij";

    fn meet(kind: pb::MeetingType) -> Option<pb::CallMetadata> {
        Some(pb::CallMetadata { meet_metadata: Some(pb::MeetMetadata { meeting_code: Some("abc-defg-hij".into()), meeting_url: Some(URL.into()), meeting_type: Some(kind as i32), conference_name: None }) })
    }

    pub(in crate::backend::googlechat) fn huddle(status: pb::call_annotation_data::CallStatus) -> pb::Annotation {
        pb::Annotation {
            r#type: Some(pb::AnnotationType::GsuiteIntegration as i32),
            metadata: Some(pb::annotation::Metadata::GsuiteIntegrationMetadata(pb::GsuiteIntegrationMetadata {
                client_type: Some(pb::GsuiteIntegrationClientType::Meet as i32),
                call_data: Some(pb::CallAnnotationData { call_metadata: meet(pb::MeetingType::Huddle), call_status: Some(status as i32), ..Default::default() }),
            })),
            ..Default::default()
        }
    }

    fn link(url: &str) -> pb::Annotation {
        pb::Annotation {
            metadata: Some(pb::annotation::Metadata::VideoCallMetadata(pb::VideoCallMetadata { meeting_space: Some(pb::MeetingSpace { meeting_url: Some(url.into()), ..Default::default() }), ..Default::default() })),
            ..Default::default()
        }
    }

    fn payload(status: pb::call_space_integration_payload::CallStatus) -> pb::SpaceIntegrationPayload {
        pb::SpaceIntegrationPayload {
            r#type: Some(pb::space_integration_payload::PayloadType::Call as i32),
            project_number: None,
            call_integration_payload: Some(pb::CallSpaceIntegrationPayload { call_metadata: meet(pb::MeetingType::Huddle), call_status: Some(status as i32), participant_list_revision_timestamp: None }),
        }
    }

    fn world(others: &[&str]) -> (World, Group) {
        let mut world = World { own_id: "1".into(), ..Default::default() };
        let dm = Group::Dm("d".into());
        let members = std::iter::once("1").chain(others.iter().copied()).map(str::to_string).collect();
        world.conversations.insert(dm.clone(), Conversation { members, ..Default::default() });
        (world, dm)
    }

    #[test]
    fn a_huddle_is_read_from_its_message_and_from_its_conversation() {
        use pb::call_annotation_data::CallStatus;
        let told = of_annotation(&huddle(CallStatus::CallStarted)).unwrap();
        assert_eq!((told.url.as_str(), told.huddle, told.status, told.stated), (URL, true, Status::Started, true));
        assert_eq!(words(&told, "Riley").as_deref(), Some("Riley started a huddle"));
        assert_eq!(of_annotation(&huddle(CallStatus::CallMissed)).unwrap().status, Status::Missed);
        assert_eq!(of_annotation(&huddle(CallStatus::Unspecified)), None);
        assert_eq!(of_payloads(&[pb::SpaceIntegrationPayload::default(), payload(pb::call_space_integration_payload::CallStatus::CallStarted)]).unwrap(), told);
    }

    #[test]
    fn a_link_is_a_call_only_at_meets_own_address() {
        let told = of_annotation(&link(URL)).unwrap();
        assert!(!told.huddle && !told.stated);
        assert_eq!(words(&told, "Riley"), None);
        assert_eq!(of_annotation(&link("https://meet.google.com.example.org/abc")), None);
        assert_eq!(address("", "abc-defg-hij").as_deref(), Some(URL));
        assert_eq!(address("", "../x"), None);
    }

    #[test]
    fn a_call_starts_and_ends_and_an_old_one_does_not_end_it() {
        use pb::call_annotation_data::CallStatus;
        let (mut world, dm) = world(&["2"]);
        let started = of_annotation(&huddle(CallStatus::CallStarted)).unwrap();
        let said = Said { message: "m1", author: "2", at: 1000 };
        assert_eq!(take(&mut world, &dm, "b", &started, &said, 1000), Change::On);
        assert_eq!(take(&mut world, &dm, "b", &started, &said, 1001), Change::Nothing);
        // The conversation says so too, and knows less: who began it stays.
        assert_eq!(take(&mut world, &dm, "b", &started, &Said { message: "", author: "", at: 1002 }, 1002), Change::Nothing);
        assert_eq!((world.huddles[&dm].starter_id.as_str(), world.huddles[&dm].kind), ("2", "huddle"));
        let other = Told { url: "https://meet.google.com/old-call-old".into(), code: "old-call-old".into(), status: Status::Ended, ..started.clone() };
        assert_eq!(take(&mut world, &dm, "b", &other, &Said { message: "m0", author: "2", at: 10 }, 1003), Change::Nothing);
        assert_eq!(take(&mut world, &dm, "b", &Told { status: Status::Ended, ..started }, &said, 1004), Change::Over);
        assert!(world.huddles.is_empty());
    }

    #[test]
    fn a_link_nobody_ended_is_offered_for_a_while_and_joined_only_when_fresh() {
        let (mut world, dm) = world(&["2"]);
        let told = of_annotation(&link(URL)).unwrap();
        let said = Said { message: "m", author: "2", at: 1000 };
        assert_eq!(take(&mut world, &dm, "b", &told, &said, 1000 + LINK_COUNTS_FOR + 1), Change::Nothing);
        assert_eq!(take(&mut world, &dm, "b", &told, &said, 1010), Change::On);
        assert!(still_on(&world.huddles[&dm], 1060));
        assert!(!still_on(&world.huddles[&dm], 1000 + 20 * 60));
        world.huddles.get_mut(&dm).unwrap().stated = true;
        assert!(still_on(&world.huddles[&dm], 1000 + 20 * 60));
        world.huddles.clear();
        let stated = Told { stated: true, ..told };
        assert_eq!(take(&mut world, &dm, "b", &stated, &said, 1000 + LINK_COUNTS_FOR + 1), Change::On);
        world.huddles.clear();
        assert_eq!(take(&mut world, &dm, "b", &stated, &said, 1000 + STATED_COUNTS_FOR + 1), Change::Nothing);
    }

    #[test]
    fn only_one_other_persons_call_just_begun_rings() {
        let (one, dm) = world(&["2"]);
        let told = of_annotation(&link(URL)).unwrap();
        let from = |author| Said { message: "m", author, at: 1000 };
        assert!(rings(&one, &dm, &told, &from("2"), "", 1010));
        assert!(rings(&one, &dm, &told, &from("2"), URL, 1010));
        assert!(!rings(&one, &dm, &told, &from("2"), &format!("tomorrow at ten: {URL}"), 1010), "a link in a sentence");
        assert!(!rings(&one, &dm, &told, &from("1"), "", 1010), "this account's own");
        assert!(!rings(&one, &dm, &told, &from("2"), "", 1000 + RINGS_FOR), "read later");
        assert!(!rings(&one, &dm, &Told { status: Status::Missed, ..told.clone() }, &from("2"), "", 1010));
        let (several, dm) = world(&["2", "3"]);
        assert!(!rings(&several, &dm, &told, &from("2"), "", 1010), "a group");
        assert!(!rings(&one, &Group::Space("s".into()), &told, &from("2"), "", 1010), "a space");
    }
}
