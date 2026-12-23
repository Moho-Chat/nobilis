//! What the library hands back, as the daemon's conversations and messages.
//!
//! Everything arrives as a `Content` the library has already decrypted and kept in the account's store. This reads what
//! is in it: a message from somebody, a message the account sent from its phone (which Signal tells every linked device
//! about so the conversation looks the same everywhere), an edit, a reaction, a delete, a change of the disappearing
//! timer. What it does not draw yet it says so about, in the log, never silently as though it were nothing.

use super::ids;
use super::people::{self, Ctx};
use super::ranges;
use super::requests::Gate;
use super::store::SignalStore;
use super::Handle;
use crate::model::{Buffer, ReplyPreview};
use crate::state::AppState;
use presage::{
    libsignal_service::{
        content::{Content, ContentBody},
        protocol::ServiceId,
    },
    manager::Registered,
    proto::{receipt_message, sync_message::Sent, typing_message, DataMessage, EditMessage, ReceiptMessage, SyncMessage, TypingMessage},
    store::{ContentsStore, Thread},
    Manager,
};
use std::collections::HashMap;
use uuid::Uuid;

/// `DataMessage.flags` bits.
const END_SESSION: u32 = 1;
const EXPIRATION_TIMER_UPDATE: u32 = 2;
const PROFILE_KEY_UPDATE: u32 = 4;

fn ctx<'a>(state: &'a AppState, handle: &'a Handle, manager: &Manager<SignalStore, Registered>) -> Ctx<'a> {
    ctx_for(state, &handle.account_id, manager)
}

/// What this account's own messages are signed with: its profile name if the store has one, else its number masked.
pub async fn announce_self(state: &AppState, config: &crate::accounts::SignalAccountConfig, manager: &Manager<SignalStore, Registered>) {
    let own = Uuid::from(manager.registration_data().service_ids.aci());
    let key = manager.registration_data().profile_key();
    let named = match manager.store().profile(own, key).await {
        Ok(Some(profile)) => profile.name.map(|n| n.to_string()).filter(|n| !n.trim().is_empty()),
        _ => None,
    };
    let label = named.or_else(|| Some(config.masked_number()).filter(|n| !n.is_empty())).unwrap_or_else(|| "Me".to_string());
    state.runtime.set_own_identity(&config.account_id(), &label);
}

/// A person's profile has been fetched: what they are called and what they look like may have changed.
pub async fn profile_arrived(ctx: &Ctx<'_>, who: &Uuid) {
    if ctx.is_own(who) {
        // The account's own name, for what it says from here.
        let key = presage::libsignal_service::protocol::ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(*who));
        if let Ok(Some(k)) = ctx.store.profile_key(&key).await {
            if let Ok(Some(profile)) = ctx.store.profile(*who, k).await {
                if let Some(name) = profile.name.map(|n| n.to_string()).filter(|n| !n.trim().is_empty()) {
                    ctx.state.runtime.set_own_identity(ctx.account_id, &name);
                }
            }
        }
        return;
    }
    rename_known(ctx).await;
    let remote = ids::remote_id(&Thread::Contact(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(*who))));
    if let Some(avatar) = super::media::avatar_of(ctx.account_id, who) {
        if let Some(buffer) = ctx.state.runtime.list_buffers().into_iter().find(|b| b.account_id == ctx.account_id && b.remote_id.as_deref() == Some(remote.as_str())) {
            ctx.state.runtime.set_buffer_avatar(ctx.state, &buffer.id, &avatar);
        }
    }
}

/// Asks for the profile of a person the account cannot name yet, once per connection.
pub async fn want_profile(ctx: &Ctx<'_>, handle: &Handle, who: &Uuid) {
    if ctx.is_own(who) || people::has_name(ctx, who).await {
        return;
    }
    let first = handle.memory.asked_profiles.lock().unwrap_or_else(|e| e.into_inner()).insert(*who);
    if first {
        let _ = handle.commands.send(super::Command::Profile { who: *who });
    }
}

/// Opens (or finds) the conversation with a person, named by their ACI, their username (`name.42`, with or without an
/// `@`), or a number: one the phone already knows, else looked up through Signal's contact discovery (through the
/// account's route; see the vendored service crate's `directory.rs`).
pub async fn open_dm(state: &AppState, handle: &Handle, user_id: &str) -> anyhow::Result<String> {
    let wanted = user_id.trim();
    let wanted = wanted.strip_prefix("p:").unwrap_or(wanted);
    let who = match Uuid::parse_str(wanted) {
        Ok(who) => who,
        Err(_) => find_person(state, handle, wanted).await?,
    };
    let ctx = Ctx::new(state, &handle.account_id, handle.store.clone(), handle.own);
    let thread = Thread::Contact(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(who)));
    Ok(people::buffer_for(&ctx, &thread).await.id)
}

/// Who a username or number names. A number the account does not know is looked up with Signal (with its country code).
pub(super) async fn find_person(state: &AppState, handle: &Handle, wanted: &str) -> anyhow::Result<Uuid> {
    let kept = super::storage::current(&handle.account_id, &handle.store);
    let looks_like_number = wanted.starts_with('+') || wanted.chars().all(|c| c.is_ascii_digit() || " -().".contains(c));
    if looks_like_number {
        if let Some(who) = kept.person_with_number(wanted) {
            return Ok(who);
        }
        // The old contact sync carries numbers too.
        let digits: String = wanted.chars().filter(char::is_ascii_digit).collect();
        if let Ok(contacts) = handle.store.contacts().await {
            for contact in contacts.filter_map(Result::ok) {
                if contact.phone_number.as_ref().is_some_and(|n| n.to_string().chars().filter(char::is_ascii_digit).collect::<String>() == digits) {
                    return Ok(contact.uuid);
                }
            }
        }
        // Not known here: asked of Signal's contact discovery, whose enclave sees the number and nobody else does.
        let e164 = format!("+{digits}");
        if !wanted.trim_start().starts_with('+') {
            anyhow::bail!("Write the number with its country code, like +44 7700 900123, so Signal can look it up");
        }
        let (done, answer) = tokio::sync::oneshot::channel();
        handle.commands.send(super::Command::LookUpNumber { number: e164, done }).map_err(|_| anyhow::anyhow!("that Signal account is not connected"))?;
        return match tokio::time::timeout(std::time::Duration::from_secs(60), answer).await {
            Ok(Ok(Ok(Some(who)))) => Ok(who),
            Ok(Ok(Ok(None))) => anyhow::bail!("Nobody on Signal can be found by that number. They may not be on Signal, or may have turned off being found by number"),
            Ok(Ok(Err(e))) => anyhow::bail!("{e}"),
            Ok(Err(_)) => anyhow::bail!("the connection ended before Signal answered"),
            Err(_) => anyhow::bail!("Signal did not answer in time"),
        };
    }
    let name = wanted.trim_start_matches('@');
    if let Some(who) = kept.person_with_username(name) {
        return Ok(who);
    }
    let (done, answer) = tokio::sync::oneshot::channel();
    handle.commands.send(super::Command::LookUpUsername { name: name.to_string(), done }).map_err(|_| anyhow::anyhow!("that Signal account is not connected"))?;
    let _ = state;
    match tokio::time::timeout(std::time::Duration::from_secs(30), answer).await {
        Ok(Ok(Ok(Some(who)))) => Ok(who),
        Ok(Ok(Ok(None))) => anyhow::bail!("Nobody on Signal has the username {name}. A username has a number after a dot, like name.42"),
        Ok(Ok(Err(e))) => anyhow::bail!("{e}"),
        Ok(Err(_)) => anyhow::bail!("the connection ended before Signal answered"),
        Err(_) => anyhow::bail!("Signal did not answer in time"),
    }
}

/// Opens a conversation for each group the account is in, so a quiet group is on the list too.
pub async fn open_groups(state: &AppState, account_id: &str, manager: &Manager<SignalStore, Registered>) {
    let ctx = ctx_for(state, account_id, manager);
    let Ok(groups) = manager.store().groups().await else { return };
    let keys: Vec<[u8; 32]> = groups.filter_map(|g| g.ok()).map(|(key, _)| key).collect();
    for key in keys {
        // One the account is asked about is not a conversation until it is answered.
        if !super::requests::may_open(&ctx.store, &ids::remote_id(&Thread::Group(key))) || super::requests::invitation(&ctx, &key).await.is_some() {
            continue;
        }
        if ctx.store.is_group_left(key).await.unwrap_or(false) {
            // A group the account left keeps its conversation, as on the phone ("You are no longer in the group"), if
            // there is history in it: it was taken away after connecting, history and all, and could not be found
            // again (seen on the first real account). One with nothing here is not made for it.
            let remote = ids::remote_id(&Thread::Group(key));
            let open = state.runtime.list_buffers().iter().any(|b| b.account_id == account_id && b.remote_id.as_deref() == Some(remote.as_str()));
            let title = people::group_title(&ctx, &key).await;
            let history = state.store.has_messages(&crate::model::buffer_id(account_id, &title)).unwrap_or(false);
            if open || history {
                people::buffer_for(&ctx, &Thread::Group(key)).await;
            }
            continue;
        }
        people::buffer_for(&ctx, &Thread::Group(key)).await;
        super::groups::publish_members(&ctx, &key).await;
        super::groups::show_avatar(&ctx, manager, &key).await;
    }
}

/// Opens the one-to-one conversations (Note to Self among them) the account's store still holds a message of, and keeps
/// Stories if it was open. Signal has no list of conversations on its server, so the store is the list: one emptied
/// since (deleted on the phone, every message expired) is not opened, and if it was put back from the last run it goes.
pub async fn open_people(state: &AppState, account_id: &str, manager: &Manager<SignalStore, Registered>) {
    let ctx = ctx_for(state, account_id, manager);
    match manager.store().people_with_messages() {
        Ok(people) => {
            for who in people {
                let thread = Thread::Contact(ServiceId::Aci(who.into()));
                if super::requests::may_open(&ctx.store, &ids::remote_id(&thread)) {
                    people::buffer_for(&ctx, &thread).await;
                }
            }
        }
        Err(e) => tracing::warn!("signal[{account_id}]: listing the conversations: {e:#}"),
    }
    let stories_open = state.runtime.list_buffers().iter().any(|b| b.account_id == account_id && b.remote_id.as_deref() == Some(super::stories::REMOTE));
    if stories_open {
        super::stories::buffer(&ctx);
    }
}

fn ctx_for<'a>(state: &'a AppState, account_id: &'a str, manager: &Manager<SignalStore, Registered>) -> Ctx<'a> {
    let own = Uuid::from(manager.registration_data().service_ids.aci());
    Ctx::new(state, account_id, manager.store().clone(), own)
}

pub async fn contacts_arrived(state: &AppState, handle: &Handle, manager: &Manager<SignalStore, Registered>) {
    let ctx = ctx(state, handle, manager);
    tracing::info!("signal[{}]: the phone sent its contacts", ctx.account_id);
    // Conversations already open are named again: a contact may have had no name until now.
    rename_known(&ctx).await;
}

/// Gives every open conversation the name it has now (after the storage service was read).
pub(super) async fn rename_all(ctx: &Ctx<'_>) {
    rename_known(ctx).await;
}

/// Gives every open conversation the name it has now.
async fn rename_known(ctx: &Ctx<'_>) {
    for buffer in ctx.state.runtime.list_buffers().into_iter().filter(|b| b.account_id == ctx.account_id) {
        let Some(remote) = buffer.remote_id.clone() else { continue };
        let Some(thread) = ids::parse_remote_id(&remote) else { continue };
        let title = match &thread {
            Thread::Contact(id) if ids::uuid_of(id) == ctx.own => continue,
            Thread::Contact(id) => people::person(ctx, &ids::uuid_of(id)).await,
            Thread::Group(key) => people::group_title(ctx, key).await,
        };
        if title.starts_with("Signal user") {
            continue;
        }
        // A name no other conversation has: two people of the same name were otherwise renamed into one conversation,
        // their histories merged.
        let taken: Vec<(String, Option<String>)> = ctx.state.runtime.list_buffers().into_iter().filter(|b| b.account_id == ctx.account_id && b.id != buffer.id).map(|b| (b.name, b.remote_id)).collect();
        let name = people::unique_name(&taken, &remote, &title);
        if name != buffer.name {
            ctx.state.runtime.rename_buffer(ctx.state, ctx.account_id, &buffer.name, &name, &buffer.kind);
        }
    }
}

pub async fn decryption_failed(state: &AppState, handle: &Handle, _manager: &mut Manager<SignalStore, Registered>, _sender: ServiceId) {
    // The library keeps going; the other side is asked for the message again by a retry receipt it sends itself.
    tracing::warn!("signal[{}]: a message could not be decrypted", handle.account_id);
    let _ = state;
}

/// The group a message changes, if it carries a change: one from a member, or one the account made on another device.
fn changed_group(content: &Content) -> Option<[u8; 32]> {
    use presage::proto::sync_message::Content as Sync;
    let dm = match &content.body {
        ContentBody::DataMessage(dm) => Some(dm),
        ContentBody::SynchronizeMessage(sync) => match &sync.content {
            Some(Sync::Sent(sent)) => sent.message.as_ref(),
            _ => None,
        },
        _ => None,
    }?;
    let context = dm.group_v2.as_ref().filter(|g| g.group_change.is_some())?;
    context.master_key.as_deref().and_then(|k| <[u8; 32]>::try_from(k).ok())
}

/// One decrypted message, of whatever kind.
pub async fn content(state: &AppState, handle: &Handle, manager: &Manager<SignalStore, Registered>, content: Content) {
    let ctx = ctx(state, handle, manager);
    let sender = ids::uuid_of(&content.metadata.sender);
    let sent_at = content.metadata.client_timestamp.timestamp_millis().max(0) as u64;
    if matches!(content.body, ContentBody::DataMessage(_) | ContentBody::EditMessage(_)) {
        // Somebody not in the address book is called what they call themselves, which takes their profile.
        want_profile(&ctx, handle, &sender).await;
    }
    // A group changed (by somebody else, or on the phone): its picture may be new. The library has brought the group up to
    // date already; a picture already kept is not fetched again.
    if let Some(key) = changed_group(&content) {
        super::groups::show_avatar(&ctx, manager, &key).await;
    }
    announce_changed_identities(&ctx, sent_at).await;
    match &content.body {
        ContentBody::DataMessage(dm) => {
            let Ok(thread) = Thread::try_from(&content) else { return };
            match super::requests::gate(&ctx, &thread, &sender).await {
                Gate::Drop => {
                    // Not kept either: the library has put it in the account's file by now.
                    let _ = ctx.store.clone().delete_message(&thread, dm.timestamp.unwrap_or(sent_at)).await;
                    return;
                }
                Gate::Hold => {
                    if let Thread::Group(key) = &thread {
                        if invitation_ended(&ctx, dm) {
                            super::requests::withdrawn(&ctx, &thread).await;
                            return;
                        }
                        // The message that invites says nothing itself: asked about under the name of who sent it.
                        if let Some(invitation) = super::requests::invitation(&ctx, key).await {
                            super::requests::hold(&ctx, &thread, &invitation.inviter, dm.timestamp.unwrap_or(sent_at), dm.body.as_deref().unwrap_or("")).await;
                            delivered(handle, &content, dm.timestamp.unwrap_or(sent_at));
                            return;
                        }
                    }
                    // Kept by the library already; the window hears only that somebody is asking. Delivered is said,
                    // as Signal's own clients say it: read is not, until the request is accepted and read.
                    if shows_something(dm) {
                        super::requests::hold(&ctx, &thread, &sender, dm.timestamp.unwrap_or(sent_at), dm.body.as_deref().unwrap_or("")).await;
                    }
                    delivered(handle, &content, dm.timestamp.unwrap_or(sent_at));
                    return;
                }
                Gate::Show => {}
            }
            data_message(&ctx, &thread, sender, sent_at, dm).await;
            delivered(handle, &content, dm.timestamp.unwrap_or(sent_at));
            announce_changed_identities(&ctx, sent_at).await;
        }
        ContentBody::EditMessage(edit) => {
            let Ok(thread) = Thread::try_from(&content) else { return };
            if super::requests::gate(&ctx, &thread, &sender).await != Gate::Show {
                // Held edits are played with the rest when the request is accepted.
                return;
            }
            edited(&ctx, &thread, sender, edit).await;
            delivered(handle, &content, edit.data_message.as_ref().and_then(|d| d.timestamp).unwrap_or(sent_at));
        }
        ContentBody::SynchronizeMessage(sync) => synchronized(&ctx, handle, &content, sync).await,
        ContentBody::TypingMessage(typing) => typing_seen(&ctx, handle, &content, typing).await,
        ContentBody::ReceiptMessage(receipt) => receipt_seen(&ctx, handle, &content, receipt).await,
        ContentBody::NullMessage(_) => {}
        ContentBody::CallMessage(call) => {
            if !may_ring(&ctx, &sender, call).await {
                return;
            }
            let server_ms = content.metadata.server_timestamp.timestamp_millis().max(0) as u64;
            super::calls::arrived(&ctx, sender, server_ms, call).await;
            super::calls::hand_to_app(&ctx, sender, u32::from(u8::from(content.metadata.sender_device)), server_ms, call);
        }
        ContentBody::StoryMessage(story) => {
            if may_show_story(&ctx, &sender, story).await {
                super::stories::arrived(&ctx, sender, sent_at, story).await;
            }
        }
        ContentBody::DecryptionErrorMessage(_) => {}
    }
}

/// Whether a call message may ring (or reach the app): nothing from somebody blocked, and no new call from somebody whose
/// request has not been answered, as Signal's clients ignore those. What follows an offer (the answer to a call made from
/// here to somebody new, its candidates, its end) always passes; a group's ring is judged by the group's own rules.
async fn may_ring(ctx: &Ctx<'_>, sender: &Uuid, call: &presage::proto::CallMessage) -> bool {
    if super::storage::current(ctx.account_id, &ctx.store).blocked(&format!("p:{sender}")) {
        return false;
    }
    let with = Thread::Contact(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(*sender)));
    call.offer.is_none() || super::requests::gate(ctx, &with, sender).await == Gate::Show
}

/// Whether a story is shown: not from somebody blocked, not in a blocked group, and one posted to people (not to a group)
/// only from somebody the account has accepted, as Signal's clients show them.
async fn may_show_story(ctx: &Ctx<'_>, sender: &Uuid, story: &presage::proto::StoryMessage) -> bool {
    let kept = super::storage::current(ctx.account_id, &ctx.store);
    if kept.blocked(&format!("p:{sender}")) {
        return false;
    }
    match story.group.as_ref().and_then(|g| g.master_key.as_deref()).and_then(|k| <[u8; 32]>::try_from(k).ok()) {
        Some(key) => super::requests::gate(ctx, &Thread::Group(key), sender).await == Gate::Show,
        None => {
            let with = Thread::Contact(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(*sender)));
            super::requests::gate(ctx, &with, sender).await == Gate::Show
        }
    }
}

/// Whether a group message takes back the invitation this account had.
fn invitation_ended(ctx: &Ctx<'_>, dm: &DataMessage) -> bool {
    use presage::libsignal_service::groups_v2::GroupChange;
    let number_id = ctx.state.accounts.get_signal(ctx.account_id).and_then(|a| ids::own_pni(&a.pni));
    let Some(changes) = dm.group_v2.as_ref().and_then(super::groups::change_of) else { return false };
    changes.changes.iter().any(|c| match c {
        GroupChange::DeletePendingMember(id @ ServiceId::Aci(_)) => ids::uuid_of(id) == ctx.own,
        GroupChange::DeletePendingMember(id @ ServiceId::Pni(_)) => Some(ids::uuid_of(id)) == number_id,
        _ => false,
    })
}

/// Says, in the conversation with them, that somebody's safety number changed. The library trusts the new key (as Signal's
/// own clients do for anyone not marked verified), and what is owed is telling the person.
async fn announce_changed_identities(ctx: &Ctx<'_>, at_ms: u64) {
    for name in ctx.store.take_changed_identities() {
        let Some(who) = ServiceId::parse_from_service_id_string(&name).map(|id| ids::uuid_of(&id)) else { continue };
        if ctx.is_own(&who) {
            continue;
        }
        // Somebody marked verified is not any more, and nothing goes to them until that is looked at, as on the phone.
        let verified = super::profile::was_verified(&ctx.store, &who);
        if verified {
            super::profile::hold_for_confirmation(&ctx.store, &who);
        }
        let thread = Thread::Contact(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(who)));
        // No conversation is opened for it with somebody blocked, or whose request has not been answered.
        if super::requests::gate(ctx, &thread, &who).await != Gate::Show {
            continue;
        }
        let buffer = people::buffer_for(ctx, &thread).await;
        let person = people::person(ctx, &who).await;
        if verified {
            system(ctx, &buffer, &format!("Your safety number with {person} has changed, and you had marked them verified. Nothing is sent to them until you compare it again or say to send anyway, in their profile"), at_ms);
            continue;
        }
        system(ctx, &buffer, &format!("Your safety number with {person} has changed. Check it in their profile if you want to be sure it is them"), at_ms);
    }
}

async fn synchronized(ctx: &Ctx<'_>, handle: &Handle, content: &Content, sync: &SyncMessage) {
    use presage::proto::sync_message::Content as Sync;
    match &sync.content {
        Some(Sync::Sent(sent)) => sent_from_phone(ctx, content, sent).await,
        Some(Sync::Configuration(said)) => {
            // The phone's privacy settings: what decides whether receipts and typing notices are sent at all.
            let synced = handle.memory.synced().with(said);
            handle.memory.set_synced(synced);
            super::network::allow_link_previews(synced.link_previews == Some(true));
            synced.save(&ctx.store);
            tracing::info!("signal[{}]: the phone's settings arrived", ctx.account_id);
        }
        Some(Sync::CallEvent(event)) => call_logged(ctx, content, event).await,
        Some(Sync::MessageRequestResponse(answer)) => {
            // Answered on the phone: the same here, without telling the phone again.
            let thread = match (ids::aci_of(answer.thread_aci.as_deref(), answer.thread_aci_binary.as_deref()), &answer.group_id) {
                (Some(who), _) => Some(Thread::Contact(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(who)))),
                (None, Some(group_id)) => thread_of_group_id(ctx, group_id).await,
                _ => None,
            };
            if let (Some(thread), Some(kind)) = (thread, answer.r#type.and_then(super::requests::Answer::from_response)) {
                super::requests::apply(ctx, &thread, kind).await;
            }
        }
        Some(Sync::Blocked(blocked)) => blocked_on_phone(ctx, blocked).await,
        Some(Sync::DeleteForMe(deletes)) => deleted_on_phone(ctx, deletes).await,
        Some(Sync::ViewOnceOpen(open)) => {
            if let (Some(sender), Some(sent_ms)) = (ids::aci_of(open.sender_aci.as_deref(), open.sender_aci_binary.as_deref()), open.timestamp) {
                super::viewonce::opened_elsewhere(ctx, sender, sent_ms);
            }
        }
        Some(Sync::Verified(verified)) => {
            // Marked verified (or not) on the phone: kept with the person, for their card.
            if let Some(who) = ids::aci_of(verified.destination_aci.as_deref(), verified.destination_aci_binary.as_deref()) {
                let state = verified.state.unwrap_or(0);
                let key = format!("verified:{who}");
                let _ = ctx.store.set_blob(&key, if state == 1 { b"1" } else { b"0" });
            }
        }
        Some(Sync::FetchLatest(latest)) => {
            use presage::proto::sync_message::fetch_latest::Type;
            if latest.r#type == Some(Type::StorageManifest as i32) {
                let _ = handle.commands.send(super::Command::Storage);
            }
        }
        // The rest is taken up by the library or by later rounds.
        _ => {}
    }
    if !sync.read.is_empty() {
        read_on_phone(ctx, &sync.read).await;
    }
}

/// What the phone's call log says about a call, as a line in the conversation: that one happened, and how it ended.
pub fn call_words(kind: i32, direction: i32, event: i32) -> Option<String> {
    use presage::proto::sync_message::call_event::{Direction, Event, Type};
    let what = match Type::try_from(kind).unwrap_or(Type::UnknownType) {
        Type::VideoCall => "video call",
        Type::GroupCall | Type::AdHocCall => "group call",
        Type::AudioCall | Type::UnknownType => "voice call",
    };
    let incoming = Direction::try_from(direction).ok() == Some(Direction::Incoming);
    match Event::try_from(event).ok()? {
        Event::Accepted if incoming => Some(format!("Incoming {what}")),
        Event::Accepted => Some(format!("Outgoing {what}")),
        Event::NotAccepted if incoming => Some(format!("Missed {what}")),
        Event::NotAccepted => Some(format!("Outgoing {what}, not answered")),
        Event::Delete | Event::Observed | Event::UnknownEvent => None,
    }
}

async fn call_logged(ctx: &Ctx<'_>, content: &Content, event: &presage::proto::sync_message::CallEvent) {
    let Some(words) = call_words(event.r#type.unwrap_or(0), event.direction.unwrap_or(0), event.event.unwrap_or(0)) else { return };
    let thread = match &event.conversation_id {
        // A person is named by a service id; a group by its identifier.
        Some(id) if id.len() == 32 => match thread_of_group_id(ctx, id).await {
            Some(thread) => thread,
            None => return,
        },
        _ => match Thread::try_from(content) {
            Ok(thread) => thread,
            Err(_) => return,
        },
    };
    let buffer = people::buffer_for(ctx, &thread).await;
    let at = event.timestamp.unwrap_or_else(|| content.metadata.client_timestamp.timestamp_millis().max(0) as u64);
    let id = format!("call-{}-{}", event.call_id.unwrap_or(at), event.event.unwrap_or(0));
    ctx.state.runtime.record_message_at(ctx.state, ctx.account_id, &buffer.name, &buffer.kind, "Signal", &words, false, "system", None, Some(id), false, None, Vec::new(), Vec::new(), None, Some(seconds(at)), None, None);
}

/// Tells the sender their message arrived, as every Signal client does. It says nothing about it having been read.
fn delivered(handle: &Handle, content: &Content, sent_ms: u64) {
    if !content.metadata.needs_receipt {
        return;
    }
    let to = content.metadata.sender;
    if ids::uuid_of(&to) == handle.own {
        return;
    }
    let _ = handle.commands.send(super::Command::Receipt { to, kind: receipt_message::Type::Delivery, timestamps: vec![sent_ms] });
}

/// The thread a group's identifier names: the one whose master key makes it.
async fn thread_of_group_id(ctx: &Ctx<'_>, group_id: &[u8]) -> Option<Thread> {
    let groups = ctx.store.groups().await.ok()?;
    groups.filter_map(Result::ok).map(|(key, _)| key).find(|key| super::commands::group_identifier(key) == group_id).map(Thread::Group)
}

/// Somebody is typing, or stopped.
async fn typing_seen(ctx: &Ctx<'_>, handle: &Handle, content: &Content, typing: &TypingMessage) {
    let who = ids::uuid_of(&content.metadata.sender);
    if who == handle.own || super::storage::current(ctx.account_id, &ctx.store).blocked(&format!("p:{who}")) {
        return;
    }
    let thread = match &typing.group_id {
        Some(group_id) => match thread_of_group_id(ctx, group_id).await {
            Some(thread) => thread,
            None => return,
        },
        None => Thread::Contact(content.metadata.sender),
    };
    // A typing notice does not open a conversation that is not there.
    let remote = ids::remote_id(&thread);
    let Some(buffer) = ctx.state.runtime.list_buffers().into_iter().find(|b| b.account_id == ctx.account_id && b.remote_id.as_deref() == Some(remote.as_str())) else { return };
    let started = typing.action.is_none_or(|a| a == typing_message::Action::Started as i32);
    if started {
        let name = people::person(ctx, &who).await;
        ctx.state.events.emit("typing", serde_json::json!({ "accountId": ctx.account_id, "bufferId": buffer.id, "nicks": [name], "expiresInMs": 15_000 }));
    } else if matches!(thread, Thread::Contact(_)) {
        ctx.state.events.emit("typing", serde_json::json!({ "accountId": ctx.account_id, "bufferId": buffer.id, "nicks": [], "expiresInMs": 0 }));
    }
}

/// Somebody read (or viewed) messages of the account's.
async fn receipt_seen(ctx: &Ctx<'_>, handle: &Handle, content: &Content, receipt: &ReceiptMessage) {
    let kind = receipt.r#type.unwrap_or(0);
    let read = kind == receipt_message::Type::Read as i32 || kind == receipt_message::Type::Viewed as i32;
    let delivered = kind == receipt_message::Type::Delivery as i32;
    if !read && !delivered {
        return;
    }
    let reader = ids::uuid_of(&content.metadata.sender);
    let mine = ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(ctx.own));
    for &ts in &receipt.timestamp {
        let Ok(Some(thread)) = ctx.store.thread_for_sender_and_timestamp(&mine, ts).await else { continue };
        let remote = ids::remote_id(&thread);
        let Some(buffer) = ctx.state.runtime.list_buffers().into_iter().find(|b| b.account_id == ctx.account_id && b.remote_id.as_deref() == Some(remote.as_str())) else { continue };
        // The message's tick: delivered once anybody has it, read once anybody has read it (the faces say who).
        let id = super::revisions::original(&ctx.store, &ids::message_id(ts, &ctx.own));
        ctx.state.runtime.set_message_delivery(ctx.state, &buffer.id, &id, if read { "read" } else { "delivered" });
        if read {
            note_read(ctx, handle, &buffer, reader, ts).await;
        }
    }
}

/// Moves a reader's marker in a conversation to message `ts`, if that is further than it was, and tells the window.
async fn note_read(ctx: &Ctx<'_>, handle: &Handle, buffer: &Buffer, reader: Uuid, ts: u64) {
    let readers = {
        let mut marks = handle.memory.read_marks.lock().unwrap_or_else(|e| e.into_inner());
        let here = marks.entry(buffer.id.clone()).or_default();
        let at = here.entry(reader).or_insert(0);
        if *at >= ts {
            return;
        }
        *at = ts;
        here.clone()
    };
    let mut list = Vec::new();
    for (who, at) in readers {
        list.push(serde_json::json!({ "userId": who.to_string(), "nick": people::person(ctx, &who).await, "messageId": ids::message_id(at, &ctx.own) }));
    }
    ctx.state.events.emit("readReceipts", serde_json::json!({ "accountId": ctx.account_id, "bufferId": buffer.id, "readers": list }));
}

/// Messages read on the phone: if that was everything in the conversation, it is not unread here either.
async fn read_on_phone(ctx: &Ctx<'_>, reads: &[presage::proto::sync_message::Read]) {
    for read in reads {
        let (Some(from), Some(ts)) = (ids::aci_of(read.sender_aci.as_deref(), read.sender_aci_binary.as_deref()), read.timestamp) else { continue };
        let sender = ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(from));
        let Ok(Some(thread)) = ctx.store.thread_for_sender_and_timestamp(&sender, ts).await else { continue };
        let remote = ids::remote_id(&thread);
        let Some(buffer) = ctx.state.runtime.list_buffers().into_iter().find(|b| b.account_id == ctx.account_id && b.remote_id.as_deref() == Some(remote.as_str())) else { continue };
        // Read there is read: what was waiting to disappear starts to run down here too.
        super::expiry::started(&ctx.store, &buffer.id);
        // Told there already: not told again from here.
        super::memory::newly_read(&ctx.store, &remote, vec![ids::message_id(ts, &from)]);
        let newer = ctx
            .state
            .store
            .get_backlog(&buffer.id, i64::MAX, 50)
            .map(|rows| rows.iter().any(|m| !m.is_own && m.kind == "chat" && ids::parse_message_id(&m.id).is_some_and(|(sent, _)| sent > ts)))
            .unwrap_or(true);
        if !newer {
            ctx.state.events.emit("bufferRead", serde_json::json!({ "accountId": ctx.account_id, "bufferId": buffer.id }));
        }
    }
}

/// The phone's list of who is blocked, which replaces what was known.
async fn blocked_on_phone(ctx: &Ctx<'_>, blocked: &presage::proto::sync_message::Blocked) {
    let mut listed: Vec<String> = blocked.acis.iter().filter_map(|a| Uuid::parse_str(a).ok()).map(|u| format!("p:{u}")).collect();
    listed.extend(blocked.acis_binary.iter().filter_map(|b| Uuid::from_slice(b).ok()).map(|u| format!("p:{u}")));
    for group_id in &blocked.group_ids {
        if let Some(thread) = thread_of_group_id(ctx, group_id).await {
            listed.push(ids::remote_id(&thread));
        }
    }
    let mut kept = (*super::storage::current(ctx.account_id, &ctx.store)).clone();
    for (remote, standing) in kept.conversations.iter_mut() {
        standing.blocked = listed.contains(remote);
    }
    for remote in &listed {
        kept.conversations.entry(remote.clone()).or_default().blocked = true;
    }
    super::storage::keep(ctx.account_id, &ctx.store, kept);
    tracing::info!("signal[{}]: the phone's block list arrived ({} blocked)", ctx.account_id, listed.len());
}

/// The thread a conversation identifier names.
async fn thread_of_conversation(ctx: &Ctx<'_>, id: &presage::proto::ConversationIdentifier) -> Option<Thread> {
    use presage::proto::conversation_identifier::Identifier;
    match id.identifier.as_ref()? {
        Identifier::ThreadServiceId(text) => ServiceId::parse_from_service_id_string(text).map(Thread::Contact),
        Identifier::ThreadServiceIdBinary(bytes) => ServiceId::parse_from_service_id_binary(bytes).map(Thread::Contact),
        Identifier::ThreadGroupId(group_id) => thread_of_group_id(ctx, group_id).await,
        Identifier::ThreadE164(_) => None,
    }
}

/// The id a message an addressable reference names has here.
fn addressed(message: &presage::proto::AddressableMessage) -> Option<(u64, Uuid)> {
    use presage::proto::addressable_message::Author;
    let author = match message.author.as_ref()? {
        Author::AuthorServiceId(text) => ServiceId::parse_from_service_id_string(text).map(|id| ids::uuid_of(&id)),
        Author::AuthorServiceIdBinary(bytes) => ServiceId::parse_from_service_id_binary(bytes).map(|id| ids::uuid_of(&id)),
        Author::AuthorE164(_) => None,
    }?;
    Some((message.sent_timestamp?, author))
}

/// Messages and conversations deleted on the phone for the account only ("delete for me"): gone here as well.
async fn deleted_on_phone(ctx: &Ctx<'_>, deletes: &presage::proto::sync_message::DeleteForMe) {
    let mut store = ctx.store.clone();
    for delete in &deletes.message_deletes {
        let Some(thread) = delete.conversation.as_ref() else { continue };
        let Some(thread) = thread_of_conversation(ctx, thread).await else { continue };
        let remote = ids::remote_id(&thread);
        let buffer = ctx.state.runtime.list_buffers().into_iter().find(|b| b.account_id == ctx.account_id && b.remote_id.as_deref() == Some(remote.as_str()));
        for (sent, author) in delete.messages.iter().filter_map(addressed) {
            // An edited message is named by its newest revision (seen on the first real account); moho and the library
            // keep it under its first send.
            let id = super::revisions::original(&ctx.store, &ids::message_id(sent, &author));
            super::expiry::erase(ctx.state, &ctx.store, Some(&thread), buffer.as_ref().map(|b| b.id.as_str()).unwrap_or(""), &id).await;
        }
    }
    let whole = deletes.conversation_deletes.iter().filter_map(|d| d.conversation.as_ref()).chain(deletes.local_only_conversation_deletes.iter().filter_map(|d| d.conversation.as_ref()));
    for conversation in whole {
        let Some(thread) = thread_of_conversation(ctx, conversation).await else { continue };
        let remote = ids::remote_id(&thread);
        let _ = presage::store::ContentsStore::clear_thread(&mut store, &thread).await;
        if let Some(buffer) = ctx.state.runtime.list_buffers().into_iter().find(|b| b.account_id == ctx.account_id && b.remote_id.as_deref() == Some(remote.as_str())) {
            let _ = ctx.state.store.forget_buffer(&buffer.id);
            ctx.state.runtime.remove_buffer(ctx.state, &buffer.id);
        }
    }
}

/// Whether a message is a line in the conversation (text, a file, a sticker...) rather than housekeeping.
fn shows_something(dm: &DataMessage) -> bool {
    dm.body.is_some() || !dm.attachments.is_empty() || dm.sticker.is_some() || !dm.contact.is_empty() || dm.poll_create.is_some() || dm.is_view_once.unwrap_or(false)
}

/// What the account said on another device.
async fn sent_from_phone(ctx: &Ctx<'_>, content: &Content, sent: &Sent) {
    let Ok(thread) = Thread::try_from(content) else { return };
    // Writing in a conversation answers its request: the phone did, so here it is accepted without telling anybody.
    if super::requests::is_held(&ctx.store, &ids::remote_id(&thread)) {
        super::requests::apply(ctx, &thread, super::requests::Answer::Accept).await;
    }
    let at = sent.timestamp.unwrap_or_else(|| content.metadata.client_timestamp.timestamp_millis().max(0) as u64);
    if let Some(story) = &sent.story_message {
        // A story the account posted from the phone.
        super::stories::arrived(ctx, ctx.own, at, story).await;
        return;
    }
    if let Some(dm) = &sent.message {
        data_message(ctx, &thread, ctx.own, at, dm).await;
    } else if let Some(edit) = &sent.edit_message {
        edited(ctx, &thread, ctx.own, edit).await;
    }
}

fn seconds(ms: u64) -> i64 {
    (ms / 1000) as i64
}

/// Writes a line that is the conversation speaking, not a person.
pub(super) fn system(ctx: &Ctx<'_>, buffer: &Buffer, text: &str, at_ms: u64) {
    line(ctx, buffer, text, None, at_ms);
}

/// As `system`, for news that can arrive twice (delivered again after a crash, or told by two people): `id` names it, and
/// it is one line.
pub(super) fn system_once(ctx: &Ctx<'_>, buffer: &Buffer, text: &str, id: &str, at_ms: u64) {
    line(ctx, buffer, text, Some(id.to_string()), at_ms);
}

fn line(ctx: &Ctx<'_>, buffer: &Buffer, text: &str, id: Option<String>, at_ms: u64) {
    ctx.state.runtime.record_message_at(
        ctx.state, ctx.account_id, &buffer.name, &buffer.kind, "Signal", text, false, "system", None, id, false, None, Vec::new(), Vec::new(), None, Some(seconds(at_ms)), None, None,
    );
}

/// A message, a reaction, a delete or a change of timer, from `author`, in `thread`.
pub(super) async fn data_message(ctx: &Ctx<'_>, thread: &Thread, author: Uuid, at: u64, dm: &DataMessage) {
    let at = dm.timestamp.unwrap_or(at);
    let flags = dm.flags.unwrap_or(0);
    if flags & PROFILE_KEY_UPDATE != 0 || flags & END_SESSION != 0 {
        // Housekeeping between devices: the library has taken what it needs from it.
        return;
    }
    let buffer = people::buffer_for(ctx, thread).await;
    // A change to the group, said line by line; the library has already brought the group's state up to date.
    if let Some(changes) = dm.group_v2.as_ref().and_then(super::groups::change_of) {
        for (n, line) in super::groups::lines_for(ctx, &changes).await.iter().enumerate() {
            system_once(ctx, &buffer, line, &ids::line_id(at, &author, n), at);
        }
        if let Thread::Group(key) = thread {
            taken_out(ctx, key, &changes).await;
        }
        if changes.changes.iter().any(|c| matches!(c, presage::libsignal_service::groups_v2::GroupChange::Title(_))) {
            rename_known(ctx).await;
        }
        if let Thread::Group(key) = thread {
            super::groups::publish_members(ctx, key).await;
        }
    }
    if flags & EXPIRATION_TIMER_UPDATE != 0 {
        let timer = dm.expire_timer.unwrap_or(0);
        let who = people::person(ctx, &author).await;
        let words = super::send::timer_line(&who, timer);
        system_once(ctx, &buffer, &words, &ids::line_id(at, &author, 0), at);
        let mut store = ctx.store.clone();
        let _ = presage::store::ContentsStore::update_expire_timer(&mut store, thread, timer, dm.expire_timer_version.unwrap_or(1)).await;
        return;
    }
    if let (Some(reaction), Some(_)) = (&dm.reaction, &dm.story_context) {
        // A reaction to a story: on the story, and said in the conversation, as Signal's clients say it.
        let stories = super::stories::buffer(ctx);
        reacted(ctx, &stories, author, reaction);
        if !reaction.remove.unwrap_or(false) {
            let who = people::person(ctx, &author).await;
            let whose = if reaction.target_author_aci.as_deref() == Some(ctx.own.to_string().as_str()) { "your" } else { "a" };
            system_once(ctx, &buffer, &format!("{who} reacted {} to {whose} story", reaction.emoji.as_deref().unwrap_or("")), &ids::line_id(at, &author, 0), at);
        }
        return;
    }
    if let Some(reaction) = &dm.reaction {
        reacted(ctx, &buffer, author, reaction);
        return;
    }
    if let Some(vote) = &dm.poll_vote {
        super::polls::voted(ctx, &buffer, &author, vote);
        return;
    }
    if let Some(end) = &dm.poll_terminate {
        super::polls::ended(ctx, &buffer, &author, end);
        return;
    }
    if let Some(create) = &dm.poll_create {
        super::polls::created(ctx, &buffer, &author, at, create);
    }
    if let Some(delete) = &dm.delete {
        if let Some(target) = delete.target_sent_timestamp {
            // Only the author can take a message back.
            deleted(ctx, thread, &buffer, &author, target).await;
        }
        return;
    }
    // A view-once picture can come without the picture (as the phone's copy to the account's other devices does), and
    // is still something to say: it was dropped as housekeeping (seen on the first real account).
    if dm.body.is_none() && dm.attachments.is_empty() && dm.sticker.is_none() && dm.contact.is_empty() && dm.poll_create.is_none() && dm.group_call_update.is_none() && dm.payment.is_none() && dm.gift_badge.is_none() && !dm.is_view_once.unwrap_or(false) {
        // A poll vote, a pin, a profile key: not a line in the conversation.
        tracing::debug!("signal[{}]: a message with nothing to show", ctx.account_id);
        return;
    }
    if let Some(update) = &dm.group_call_update {
        // Everybody who joins (and leaves) sends one of these for the same call, named by its era.
        let who = people::person(ctx, &author).await;
        let id = update.era_id.as_deref().filter(|e| !e.is_empty()).map(|era| format!("groupcall-{era}")).unwrap_or_else(|| ids::line_id(at, &author, 0));
        system_once(ctx, &buffer, &format!("{who} started a call"), &id, at);
        return;
    }

    let shown = describe(ctx, dm).await;
    let id = ids::message_id(at, &author);
    let from = people::person(ctx, &author).await;
    let reply = match &dm.quote {
        Some(quote) => Some(quoted(ctx, quote).await),
        None => None,
    };
    let own = ctx.is_own(&author);
    let highlight = !own && shown.mentioned_me;
    // The pictures, files and stickers: named in the cache now, fetched when looked at (see `media`).
    let view_once = dm.is_view_once.unwrap_or(false);
    // A view-once picture is kept aside until it is opened, and the message says only what it is (see `viewonce`).
    let held = if view_once && !own { dm.attachments.first().cloned() } else { None };
    let pointers = if view_once { Vec::new() } else { super::media::pointers_of(dm) };
    let mut attachments = super::media::attachments_of(ctx.account_id, thread, &author, at, &pointers[..super::media::shown_count(dm).min(pointers.len())]);
    // A message longer than Signal's 2000 bytes carries the whole of its text as a file; that is not a file to show.
    let long_text = pointers.iter().find(|p| p.content_type.as_deref() == Some(super::media::LONG_TEXT)).cloned();
    attachments.retain(|a| a.mimetype.as_deref() != Some(super::media::LONG_TEXT));
    let cards = if view_once { Vec::new() } else { super::media::previews_of(ctx.account_id, thread, &author, at, dm) };
    let body = match &held {
        Some(pointer) => shown.body.replace(VIEW_ONCE_ELSEWHERE, super::viewonce::waiting_words(pointer)),
        None => shown.body.clone(),
    };
    let recorded = ctx.state.runtime.record_message_at(
        ctx.state,
        ctx.account_id,
        &buffer.name,
        &buffer.kind,
        &from,
        &body,
        false,
        "chat",
        reply,
        Some(id.clone()),
        highlight,
        super::media::avatar_of(ctx.account_id, &author),
        cards,
        attachments,
        Some(author.to_string()),
        Some(seconds(at)),
        shown.html,
        None,
    );
    if let (true, Some(pointer)) = (recorded, &held) {
        super::viewonce::hold(ctx, &buffer.id, &id, pointer);
    }
    // Somebody else's sticker from a pack the account does not have: offered.
    if let (true, false, Some(sticker)) = (recorded, own, &dm.sticker) {
        super::sticker_packs::offer(ctx, &buffer.id, &id, sticker).await;
    }
    if let (true, Some(pointer)) = (recorded, long_text) {
        fetch_whole_text(ctx, &buffer.id, &id, pointer, dm, None);
    }
    // An edit that overtook the message it changes: it is laid over it now.
    let newest = super::revisions::latest_ms(&ctx.store, &id, 0);
    if recorded && newest > 0 {
        if let Some(later) = super::media::stored_content(&ctx.store, thread, newest).await.filter(|c| ids::uuid_of(&c.metadata.sender) == author) {
            if let Some(newer) = super::media::data_message_of(&later) {
                revise(ctx, thread, &buffer, &author, &id, newest, newer).await;
            }
        }
    }
    if !recorded {
        tracing::debug!("signal[{}]: a message was not new", ctx.account_id);
    } else if let Some(seconds) = dm.expire_timer.filter(|s| *s > 0) {
        // It will disappear: from when it was sent if it is the account's own, from when it is looked at otherwise.
        let id = ids::message_id(at, &author);
        if own {
            super::expiry::from_sent(ctx, &buffer.id, thread, &id, at, seconds);
        } else {
            super::expiry::from_received(ctx, &buffer.id, thread, &id, at, seconds);
        }
    }
}

/// A shared contact card as a line: the name, then each number, email address and organisation it carries.
pub(super) fn contact_words(card: &presage::proto::data_message::Contact) -> String {
    let name = card.name.as_ref().map(|n| {
        let parts = [n.prefix.as_deref(), n.given_name.as_deref(), n.middle_name.as_deref(), n.family_name.as_deref(), n.suffix.as_deref()];
        let joined = parts.iter().flatten().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
        if joined.is_empty() { n.nickname.clone().unwrap_or_default() } else { joined }
    });
    let mut details: Vec<String> = Vec::new();
    details.extend(card.number.iter().filter_map(|p| p.value.clone()));
    details.extend(card.email.iter().filter_map(|e| e.value.clone()));
    details.extend(card.organization.clone());
    let name = name.filter(|n| !n.is_empty());
    match (name, details.is_empty()) {
        (None, true) => "[Contact]".to_string(),
        (Some(name), true) => format!("[Contact: {name}]"),
        (None, false) => format!("[Contact: {}]", details.join(" · ")),
        (Some(name), false) => format!("[Contact: {name} · {}]", details.join(" · ")),
    }
}

/// A view-once message moho has no picture for.
const VIEW_ONCE_ELSEWHERE: &str = "[View-once media: open it in Signal on your phone]";

/// The words of a message and what to say about the rest of it.
struct Shown {
    body: String,
    html: Option<String>,
    mentioned_me: bool,
}

async fn describe(ctx: &Ctx<'_>, dm: &DataMessage) -> Shown {
    // Mentions are resolved before drawing: the drawing is not async.
    let mut names: HashMap<String, String> = HashMap::new();
    for range in &dm.body_ranges {
        use presage::proto::body_range::AssociatedValue as V;
        let aci = match &range.associated_value {
            Some(V::MentionAci(text)) => ids::aci_of(Some(text), None),
            Some(V::MentionAciBinary(bytes)) => ids::aci_of(None, Some(bytes)),
            _ => None,
        };
        if let Some(aci) = aci {
            names.insert(aci.to_string(), people::person(ctx, &aci).await);
        }
    }
    let text = dm.body.clone().unwrap_or_default();
    let drawn = ranges::render(&text, &dm.body_ranges, |aci| names.get(aci).cloned().unwrap_or_else(|| "someone".to_string()));
    let mentioned_me = drawn.mentions.iter().any(|m| m == &ctx.own.to_string());
    let mut lines = Vec::new();
    if dm.story_context.is_some() {
        lines.push("[Reply to a story]".to_string());
    }
    if dm.is_view_once.unwrap_or(false) {
        // Without the picture (the copy of the phone's own send): there is nothing here to open.
        lines.push(VIEW_ONCE_ELSEWHERE.to_string());
    }
    for card in &dm.contact {
        lines.push(contact_words(card));
    }
    if let Some(poll) = &dm.poll_create {
        lines.push(format!("[Poll: {}]", poll.question.clone().unwrap_or_default()));
    }
    if dm.payment.is_some() {
        lines.push("[Payment: not supported in moho]".to_string());
    }
    if dm.gift_badge.is_some() {
        lines.push("[Gift badge: not supported in moho]".to_string());
    }
    let body = if lines.is_empty() {
        drawn.body
    } else if drawn.body.is_empty() {
        lines.join("\n")
    } else {
        format!("{}\n{}", drawn.body, lines.join("\n"))
    };
    // The html is only the styled text; the labels would be lost from it, so it is dropped when there are labels.
    let html = if lines.is_empty() { drawn.html } else { None };
    Shown { body, html, mentioned_me }
}

/// The quote a reply carries, as the window draws it.
async fn quoted(ctx: &Ctx<'_>, quote: &presage::proto::data_message::Quote) -> ReplyPreview {
    let author = ids::aci_of(quote.author_aci.as_deref(), quote.author_aci_binary.as_deref());
    let from = match &author {
        Some(author) => people::person(ctx, author).await,
        None => String::new(),
    };
    let text = quote.text.clone().unwrap_or_default();
    let body = if !text.trim().is_empty() {
        // The quoted text can carry mentions too; they are drawn as plain words.
        let names: HashMap<String, String> = HashMap::new();
        ranges::render(&text, &quote.body_ranges, |aci| names.get(aci).cloned().unwrap_or_else(|| "someone".to_string())).body
    } else if !quote.attachments.is_empty() {
        let kind = quote.attachments[0].content_type.as_deref().unwrap_or("");
        match kind.split('/').next().unwrap_or("") {
            "image" => "Photo",
            "video" => "Video",
            "audio" => "Audio",
            _ => "Attachment",
        }
        .to_string()
    } else {
        String::new()
    };
    ReplyPreview {
        id: match (quote.id, author) {
            (Some(ts), Some(author)) => super::revisions::original(&ctx.store, &ids::message_id(ts, &author)),
            _ => String::new(),
        },
        from,
        body,
        thread: false,
        forwarded: false,
        thread_root: None,
        chat: None,
    }
}

/// Somebody reacted to a message, or took it back.
fn reacted(ctx: &Ctx<'_>, buffer: &Buffer, by: Uuid, reaction: &presage::proto::data_message::Reaction) {
    let (Some(emoji), Some(ts)) = (reaction.emoji.as_deref(), reaction.target_sent_timestamp) else { return };
    let Some(target) = ids::aci_of(reaction.target_author_aci.as_deref(), reaction.target_author_aci_binary.as_deref()) else { return };
    let id = super::revisions::original(&ctx.store, &ids::message_id(ts, &target));
    let removing = reaction.remove.unwrap_or(false);
    apply_reaction(ctx.state, &ctx.store, &buffer.id, &id, &by, ctx.is_own(&by), emoji, removing);
}

/// What one person's reaction does to the counts drawn. Signal lets a person have one reaction on a message: a new one
/// replaces theirs, and the same one again changes nothing. Who reacted with what is kept in the account's file, so a
/// change after a restart still takes the old one away. Used for reactions heard and for the account's own sent here.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_reaction(state: &AppState, store: &SignalStore, buffer_id: &str, id: &str, by: &Uuid, mine: bool, emoji: &str, removing: bool) {
    let key = format!("reactions:{id}");
    let mut by_person: std::collections::BTreeMap<String, String> = store.blob(&key).ok().flatten().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let (counted, before) = reaction_change(&mut by_person, &by.to_string(), emoji, removing);
    if let Some(old) = before {
        state.runtime.update_reaction(state, buffer_id, id, &old, mine, false);
    }
    if let Some(add) = counted {
        state.runtime.update_reaction(state, buffer_id, id, emoji, mine, add);
    }
    if let Ok(bytes) = serde_json::to_vec(&by_person) {
        let _ = store.set_blob(&key, &bytes);
    }
}

/// The bookkeeping of [`apply_reaction`]: whether `emoji` is counted up (`Some(true)`), down (`Some(false)`) or left
/// alone, and the person's earlier reaction that is to be taken away first.
fn reaction_change(by_person: &mut std::collections::BTreeMap<String, String>, by: &str, emoji: &str, removing: bool) -> (Option<bool>, Option<String>) {
    let before = by_person.get(by).cloned();
    if removing {
        // One not on record (made before this was kept) is still taken down; one that is not theirs now is stale.
        if before.as_deref().is_some_and(|b| b != emoji) {
            return (None, None);
        }
        by_person.remove(by);
        return (Some(false), None);
    }
    if before.as_deref() == Some(emoji) {
        return (None, None);
    }
    by_person.insert(by.to_string(), emoji.to_string());
    (Some(true), before)
}

/// A message taken back by its author.
async fn deleted(ctx: &Ctx<'_>, thread: &Thread, buffer: &Buffer, author: &Uuid, target_ms: u64) {
    // Named by its newest revision if it was edited; moho and the library keep it under its first send.
    let id = super::revisions::original(&ctx.store, &ids::message_id(target_ms, author));
    super::expiry::erase(ctx.state, &ctx.store, Some(thread), &buffer.id, &id).await;
}

/// Marks a group the account was taken out of (or left on another device) as left, unless what the account knows of the
/// group is newer than the change: a message from before it was let back in, arriving late.
async fn taken_out(ctx: &Ctx<'_>, key: &[u8; 32], changes: &presage::libsignal_service::groups_v2::GroupChanges) {
    use presage::libsignal_service::groups_v2::GroupChange;
    let me = presage::libsignal_service::protocol::Aci::from(ctx.own);
    if !changes.changes.iter().any(|c| matches!(c, GroupChange::DeleteMember(aci) if *aci == me)) {
        return;
    }
    let known = ctx.store.group(*key).await.ok().flatten().map(|g| g.revision).unwrap_or(0);
    if changes.version >= known {
        let _ = ctx.store.clone().mark_group_left(*key).await;
    }
}

/// Fetches the whole of a text too long for its message, and draws it, styles and mentions and all. Fetched now rather
/// than on look: it is the message, not an attachment to it. `revision` is the edit it belongs to, if it is one's.
fn fetch_whole_text(ctx: &Ctx<'_>, buffer_id: &str, id: &str, pointer: presage::proto::AttachmentPointer, dm: &DataMessage, revision: Option<u64>) {
    let Some(handle) = ctx.state.runtime.signal_handle(ctx.account_id) else { return };
    let (state, buffer_id, id, mut whole) = (ctx.state.clone(), buffer_id.to_string(), id.to_string(), dm.clone());
    tokio::task::spawn_local(async move {
        let (done, answer) = tokio::sync::oneshot::channel();
        if handle.commands.send(super::Command::Fetch { pointer: Box::new(pointer), plaintext_hash: None, done }).is_err() {
            return;
        }
        let Ok(Ok(bytes)) = answer.await else {
            tracing::warn!("signal[{}]: the rest of a long message could not be fetched", handle.account_id);
            return;
        };
        // Changed (again) while it was on its way: the newer text stands.
        if super::revisions::latest_ms(&handle.store, &id, 0) != revision.unwrap_or(0) {
            return;
        }
        whole.body = Some(String::from_utf8_lossy(&bytes).to_string());
        let ctx = Ctx::new(&state, &handle.account_id, handle.store.clone(), handle.own);
        let shown = describe(&ctx, &whole).await;
        redraw_quietly(&state, &buffer_id, &id, &shown.body, shown.html.as_deref());
    });
}

/// Changes a message's words and styles without calling it edited.
fn redraw_quietly(state: &AppState, buffer_id: &str, id: &str, body: &str, html: Option<&str>) {
    let _ = state.store.set_message_html(buffer_id, id, html);
    if state.store.update_message_body_silent(buffer_id, id, body).unwrap_or(false) {
        state.events.emit("messageUpdated", serde_json::json!({ "bufferId": buffer_id, "id": id, "body": body, "html": html, "edited": false }));
    }
}

/// Draws a message as it is after an edit. Whether it was there to be changed.
pub(super) fn redraw(state: &AppState, buffer_id: &str, id: &str, body: &str, html: Option<&str>, embeds: &[crate::model::Embed], attachments: &[crate::model::Attachment]) -> bool {
    let _ = state.store.set_message_html(buffer_id, id, html);
    if !state.runtime.update_message(state, buffer_id, id, body, embeds, attachments) {
        return false;
    }
    state.events.emit("messageUpdated", serde_json::json!({ "bufferId": buffer_id, "id": id, "body": body, "html": html, "edited": true }));
    true
}

/// A message its author changed.
pub(super) async fn edited(ctx: &Ctx<'_>, thread: &Thread, author: Uuid, edit: &EditMessage) {
    let (Some(target), Some(dm)) = (edit.target_sent_timestamp, edit.data_message.as_ref()) else { return };
    let buffer = people::buffer_for(ctx, thread).await;
    let id = super::revisions::original(&ctx.store, &ids::message_id(target, &author));
    let known = super::revisions::latest_ms(&ctx.store, &id, 0);
    let revision_ms = dm.timestamp.unwrap_or(known.max(target));
    super::revisions::note(&ctx.store, &author, revision_ms, &id);
    if revision_ms < known {
        tracing::debug!("signal[{}]: an older edit arrived after a newer one", ctx.account_id);
        return;
    }
    revise(ctx, thread, &buffer, &author, &id, revision_ms, dm).await;
}

/// Lays the edit sent at `revision_ms` over the message `id`: its words, their styles and its cards. Its files stay.
async fn revise(ctx: &Ctx<'_>, thread: &Thread, buffer: &Buffer, author: &Uuid, id: &str, revision_ms: u64, dm: &DataMessage) {
    let Some(held) = ctx.state.store.get_message(&buffer.id, id).ok().flatten() else {
        // It waits in the library's store, under its own time, for the message it changes.
        tracing::debug!("signal[{}]: an edit of a message that is not here", ctx.account_id);
        return;
    };
    let shown = describe(ctx, dm).await;
    // The library keeps an edit under the edit's time, which is where the pictures of its cards are found again.
    let cards = super::media::previews_of(ctx.account_id, thread, author, revision_ms, dm);
    redraw(ctx.state, &buffer.id, id, &shown.body, shown.html.as_deref(), &cards, &held.attachments);
    if let Some(pointer) = dm.attachments.iter().find(|p| p.content_type.as_deref() == Some(super::media::LONG_TEXT)) {
        fetch_whole_text(ctx, &buffer.id, id, pointer.clone(), dm, Some(revision_ms));
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::backend::kick::testkit::simulated_daemon;
    use presage::{
        libsignal_service::protocol::Aci,
        model::contacts::Contact,
        model::groups::Group,
        store::ContentsStore,
        proto::{body_range, data_message, AttachmentPointer, BodyRange},
    };

    const ME: &str = "00000000-0000-4000-8000-000000000001";
    const ALICE: &str = "11111111-1111-4111-8111-111111111111";
    const BOB: &str = "22222222-2222-4222-8222-222222222222";
    const ACCOUNT: &str = "signal:00000000-0000-4000-8000-000000000001";

    fn uuid(text: &str) -> Uuid {
        Uuid::parse_str(text).unwrap()
    }

    #[test]
    fn one_reaction_a_person_the_same_twice_is_once_and_a_stale_removal_is_ignored() {
        let mut by = std::collections::BTreeMap::new();
        assert_eq!(reaction_change(&mut by, ALICE, "👍", false), (Some(true), None));
        assert_eq!(reaction_change(&mut by, ALICE, "👍", false), (None, None), "the same again counts once");
        assert_eq!(reaction_change(&mut by, ALICE, "❤️", false), (Some(true), Some("👍".to_string())), "a new one replaces it");
        assert_eq!(reaction_change(&mut by, ALICE, "👍", true), (None, None), "taking back one that is no longer theirs");
        assert_eq!(reaction_change(&mut by, ALICE, "❤️", true), (Some(false), None));
        assert!(by.is_empty());
        // Made before the account kept who reacted with what: still taken down.
        assert_eq!(reaction_change(&mut by, BOB, "👍", true), (Some(false), None));
    }

    /// A made-up account with a contact called Alice, and a daemon to put what it hears into.
    async fn world(name: &str) -> (AppState, SignalStore) {
        let state = simulated_daemon(&format!("signal-{name}"));
        state.runtime.set_own_identity(ACCOUNT, "Me");
        let mut store = SignalStore::open_in_memory(presage::model::identity::OnNewIdentity::Trust).unwrap();
        for (id, name) in [(ALICE, "Alice"), (BOB, "Bob")] {
            store
                .save_contact(&Contact { uuid: uuid(id), phone_number: None, name: name.into(), verified: Default::default(), profile_key: Vec::new(), expire_timer: 0, expire_timer_version: 2, inbox_position: 0, avatar: None })
                .await
                .unwrap();
        }
        (state, store)
    }

    /// The same made-up account, for the calls tests.
    pub(in crate::backend::signal) async fn world_for_calls(name: &str) -> (AppState, SignalStore) {
        world(name).await
    }
    pub(in crate::backend::signal) const ACCOUNT_FOR_CALLS: &str = ACCOUNT;
    pub(in crate::backend::signal) const ME_FOR_CALLS: &str = ME;

    fn ctx<'a>(state: &'a AppState, store: &SignalStore) -> Ctx<'a> {
        Ctx::new(state, ACCOUNT, store.clone(), uuid(ME))
    }

    fn person(id: &str) -> Thread {
        Thread::Contact(ServiceId::Aci(Aci::from(uuid(id))))
    }

    fn text(body: &str, at: u64) -> DataMessage {
        DataMessage { body: Some(body.into()), timestamp: Some(at), ..Default::default() }
    }

    fn only_buffer(state: &AppState) -> Buffer {
        let mut all = state.runtime.list_buffers();
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    fn backlog(state: &AppState, buffer: &Buffer) -> Vec<crate::model::Message> {
        let mut rows = state.store.get_backlog(&buffer.id, i64::MAX, 100).unwrap();
        rows.sort_by_key(|m| m.ts);
        rows
    }

    #[tokio::test]
    async fn a_conversation_put_back_from_the_last_run_is_confirmed_when_signal_finds_it_again() {
        let (state, store) = world("restored").await;
        state.accounts.add_signal(crate::accounts::SignalAccountConfig { aci: ME.to_string(), ..Default::default() }).unwrap();
        let ctx = ctx(&state, &store);
        // Last run: Note to Self and a conversation with Alice were open.
        for thread in [person(ME), person(ALICE)] {
            people::buffer_for(&ctx, &thread).await;
        }
        state.runtime.save_layout(&state);
        let ids: Vec<String> = state.runtime.list_buffers().into_iter().filter(|b| b.account_id == ACCOUNT).map(|b| b.id).collect();
        for id in &ids {
            state.runtime.remove_buffer(&state, id);
        }
        // This run: both are put back, waiting for Signal to say they still exist.
        state.runtime.restore_layout(&state);
        assert!(ids.iter().all(|id| state.runtime.awaiting_confirmation(id)), "{ids:?}");
        // Signal finds Note to Self again (as at connect); Alice's is not found, so it stays unconfirmed and goes.
        let found = people::buffer_for(&ctx, &person(ME)).await;
        assert_eq!(found.name, "Note to Self");
        assert!(!state.runtime.awaiting_confirmation(&found.id));
        assert!(ids.iter().any(|id| *id != found.id && state.runtime.awaiting_confirmation(id)));
    }

    #[test]
    fn a_message_that_changes_a_group_is_told_from_one_that_only_speaks_in_it() {
        use presage::proto::{sync_message, GroupContextV2, SyncMessage};
        let group = |change: bool| GroupContextV2 { master_key: Some(vec![6; 32]), revision: Some(2), group_change: change.then(|| vec![1, 2, 3]) };
        let changed = DataMessage { group_v2: Some(group(true)), ..Default::default() };
        let spoken = DataMessage { group_v2: Some(group(false)), body: Some("hi".into()), ..Default::default() };
        assert_eq!(changed_group(&content_at(ALICE, ContentBody::DataMessage(changed.clone()), false, 1)), Some([6; 32]));
        assert_eq!(changed_group(&content_at(ALICE, ContentBody::DataMessage(spoken), false, 1)), None);
        // Made on the phone: it comes as what the account sent.
        let sent = SyncMessage { content: Some(sync_message::Content::Sent(sync_message::Sent { message: Some(changed), ..Default::default() })), ..Default::default() };
        assert_eq!(changed_group(&content_at(ME, ContentBody::SynchronizeMessage(sent), false, 1)), Some([6; 32]));
    }

    #[tokio::test]
    async fn a_view_once_picture_without_the_picture_still_says_where_to_see_it() {
        let (state, store) = world("view-once").await;
        let ctx = ctx(&state, &store);
        // As the phone sends it to the account's other devices (seen on the first real account): flagged, no picture.
        let view_once = DataMessage { is_view_once: Some(true), timestamp: Some(1_700_000_040_000), ..Default::default() };
        data_message(&ctx, &person(ME), uuid(ME), 1_700_000_040_000, &view_once).await;
        let rows = backlog(&state, &only_buffer(&state));
        assert_eq!(rows.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), vec!["[View-once media: open it in Signal on your phone]"]);
        assert!(rows[0].attachments.is_empty(), "nothing of it is kept or shown");
    }

    #[test]
    fn a_contact_card_says_who_and_how_to_reach_them() {
        use presage::proto::data_message::{contact, Contact};
        let card = Contact {
            name: Some(contact::Name { given_name: Some("Ada".into()), family_name: Some("Lovelace".into()), ..Default::default() }),
            number: vec![contact::Phone { value: Some("+1 555 0100".into()), ..Default::default() }],
            organization: Some("Engines".into()),
            ..Default::default()
        };
        assert_eq!(contact_words(&card), "[Contact: Ada Lovelace · +1 555 0100 · Engines]");
        assert_eq!(contact_words(&Contact::default()), "[Contact]");
    }

    #[tokio::test]
    async fn a_view_once_picture_from_somebody_waits_behind_a_button_and_is_forgotten_once_opened_elsewhere() {
        let (state, store) = world("view-once-held").await;
        let ctx = ctx(&state, &store);
        let at = 1_700_000_041_000;
        let pointer = presage::proto::AttachmentPointer { content_type: Some("image/jpeg".into()), size: Some(10), ..Default::default() };
        let view_once = DataMessage { is_view_once: Some(true), attachments: vec![pointer], timestamp: Some(at), ..Default::default() };
        data_message(&ctx, &person(ALICE), uuid(ALICE), at, &view_once).await;
        let buffer = only_buffer(&state);
        let rows = backlog(&state, &buffer);
        assert_eq!(rows[0].body, "[View-once photo]");
        assert!(rows[0].attachments.is_empty(), "not drawn until opened");
        let id = ids::message_id(at, &uuid(ALICE));
        let kept = state.store.get_message(&buffer.id, &id).unwrap().unwrap();
        assert_eq!(kept.components.iter().filter_map(|c| c.custom_id.as_deref()).collect::<Vec<_>>(), vec![super::super::viewonce::BUTTON]);
        // Opened on the phone: gone here too.
        super::super::viewonce::opened_elsewhere(&ctx, uuid(ALICE), at);
        let kept = state.store.get_message(&buffer.id, &id).unwrap().unwrap();
        assert!(kept.components.is_empty());
        assert_eq!(kept.body, super::super::viewonce::OPENED);
    }

    #[tokio::test]
    async fn a_message_from_a_contact_opens_a_conversation_named_for_them() {
        let (state, store) = world("dm").await;
        let ctx = ctx(&state, &store);
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_000_000, &text("hello", 1_700_000_000_000)).await;
        let buffer = only_buffer(&state);
        assert_eq!((buffer.name.as_str(), buffer.kind.as_str()), ("Alice", "dm"));
        assert_eq!(buffer.remote_id.as_deref(), Some(format!("p:{ALICE}").as_str()));
        assert_eq!(buffer.category.as_deref(), Some("Direct Messages"));
        let rows = backlog(&state, &buffer);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].from.as_str(), rows[0].body.as_str(), rows[0].is_own), ("Alice", "hello", false));
        assert_eq!(rows[0].id, format!("1700000000000-{ALICE}"));
        assert_eq!(rows[0].ts, 1_700_000_000);
    }

    #[tokio::test]
    async fn a_group_that_lost_its_id_is_found_again_and_a_duplicate_folds_back_into_it() {
        let (state, store) = world("lost-id").await;
        let writer = store.clone();
        let key = [7u8; 32];
        writer
            .save_group(key, Group { title: "Climbing".into(), avatar: String::new(), disappearing_messages_timer: None, access_control: None, revision: 1, members: Vec::new(), pending_members: Vec::new(), requesting_members: Vec::new(), invite_link_password: Vec::new(), description: None, announcements_only: false, banned: Vec::new() })
            .await
            .unwrap();
        let ctx = ctx(&state, &store);
        // As an older moho's rename left it: the group's conversation, with its history, but no id.
        let unlinked = state.runtime.ensure_buffer(&state, ACCOUNT, "Climbing", "channel");
        state.runtime.record_message_at(&state, ACCOUNT, "Climbing", "channel", "Bob", "earlier", false, "chat", None, Some("1-x".into()), false, None, Vec::new(), Vec::new(), None, Some(1), None, None);
        // ...and the second conversation that same moho then made beside it.
        let duplicate = state.runtime.ensure_buffer(&state, ACCOUNT, "Climbing ·0707", "channel");
        state.runtime.set_buffer_remote_id(&state, &duplicate.id, &ids::remote_id(&Thread::Group(key)));
        state.runtime.record_message_at(&state, ACCOUNT, "Climbing ·0707", "channel", "Bob", "later", false, "chat", None, Some("2-x".into()), false, None, Vec::new(), Vec::new(), None, Some(2), None, None);
        rename_known(&ctx).await;
        let buffer = only_buffer(&state);
        assert_eq!((buffer.id.as_str(), buffer.remote_id.as_deref()), (unlinked.id.as_str(), Some(ids::remote_id(&Thread::Group(key)).as_str())));
        assert_eq!(backlog(&state, &buffer).iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), vec!["earlier", "later"]);
        // And the group's next message lands there.
        data_message(&ctx, &Thread::Group(key), uuid(BOB), 1_700_000_001_000, &text("who is in", 1_700_000_001_000)).await;
        assert_eq!(only_buffer(&state).id, unlinked.id);
    }

    #[tokio::test]
    async fn a_change_the_account_made_from_here_is_said_in_the_group_as_its_own() {
        use presage::libsignal_service::groups_v2::GroupOperations;
        use presage::libsignal_service::zkgroup::groups::{GroupMasterKey, GroupSecretParams};
        let (state, store) = world("own-change").await;
        let writer = store.clone();
        let key = [5u8; 32];
        writer
            .save_group(key, Group { title: "Climbing".into(), avatar: String::new(), disappearing_messages_timer: None, access_control: None, revision: 1, members: Vec::new(), pending_members: Vec::new(), requesting_members: Vec::new(), invite_link_password: Vec::new(), description: None, announcements_only: false, banned: Vec::new() })
            .await
            .unwrap();
        let ctx = ctx(&state, &store);
        // The change as the server answers it: the actions moho built for a rename, with the server's own fields.
        let operations = GroupOperations::new(GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key)));
        let mut actions = presage::proto::group_change::Actions::default();
        actions.source_user_id = operations.encrypt_aci(Aci::from(uuid(ME))).unwrap();
        actions.version = 2;
        actions.group_id = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(key)).get_group_identifier().to_vec();
        actions.modify_title = Some(presage::proto::group_change::actions::ModifyTitleAction { title: operations.encrypt_title("Bouldering", &mut rand09::rng()) });
        let signed = presage::proto::GroupChange { actions: prost::Message::encode_to_vec(&actions), server_signature: Vec::new(), change_epoch: 0 };
        super::super::groups::say_own_change(&ctx, key, &signed).await;
        let buffer = only_buffer(&state);
        assert_eq!(backlog(&state, &buffer).iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), vec!["You changed the group name to “Bouldering”"]);
    }

    #[tokio::test]
    async fn a_group_message_goes_to_the_group_by_its_title() {
        let (state, store) = world("group").await;
        let writer = store.clone();
        let key = [9u8; 32];
        writer
            .save_group(key, Group { title: "Climbing".into(), avatar: String::new(), disappearing_messages_timer: None, access_control: None, revision: 1, members: Vec::new(), pending_members: Vec::new(), requesting_members: Vec::new(), invite_link_password: Vec::new(), description: None, announcements_only: false, banned: Vec::new() })
            .await
            .unwrap();
        let ctx = ctx(&state, &store);
        data_message(&ctx, &Thread::Group(key), uuid(BOB), 1_700_000_001_000, &text("who is in", 1_700_000_001_000)).await;
        let buffer = only_buffer(&state);
        assert_eq!((buffer.name.as_str(), buffer.kind.as_str(), buffer.category.as_deref()), ("Climbing", "channel", Some("Groups")));
        assert_eq!(backlog(&state, &buffer)[0].from, "Bob");
    }

    #[tokio::test]
    async fn what_the_account_said_on_its_phone_is_its_own() {
        let (state, store) = world("own").await;
        let ctx = ctx(&state, &store);
        data_message(&ctx, &person(BOB), uuid(ME), 1_700_000_002_000, &text("on my way", 1_700_000_002_000)).await;
        let buffer = only_buffer(&state);
        assert_eq!(buffer.name, "Bob");
        let rows = backlog(&state, &buffer);
        assert_eq!((rows[0].from.as_str(), rows[0].is_own), ("Me", true));
    }

    #[tokio::test]
    async fn the_account_talking_to_itself_is_note_to_self() {
        let (state, store) = world("note").await;
        let ctx = ctx(&state, &store);
        data_message(&ctx, &person(ME), uuid(ME), 1_700_000_003_000, &text("remember milk", 1_700_000_003_000)).await;
        assert_eq!(only_buffer(&state).name, "Note to Self");
    }

    #[tokio::test]
    async fn styles_and_mentions_are_drawn_and_a_mention_of_the_account_is_a_highlight() {
        let (state, store) = world("styles").await;
        let ctx = ctx(&state, &store);
        let mut dm = text("hey \u{FFFC} look", 1_700_000_004_000);
        dm.body_ranges = vec![
            BodyRange { start: Some(4), length: Some(1), associated_value: Some(body_range::AssociatedValue::MentionAci(ME.into())) },
            BodyRange { start: Some(6), length: Some(4), associated_value: Some(body_range::AssociatedValue::Style(body_range::Style::Bold as i32)) },
        ];
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_004_000, &dm).await;
        let rows = backlog(&state, &only_buffer(&state));
        assert_eq!(rows[0].body, "hey @Me look");
        assert!(rows[0].is_highlight);
        assert!(rows[0].html.as_deref().is_some_and(|h| h.contains("<b>look</b>") && h.contains("class=\"mention\"")), "{:?}", rows[0].html);
    }

    #[tokio::test]
    async fn a_reply_carries_what_it_answers() {
        let (state, store) = world("quote").await;
        let ctx = ctx(&state, &store);
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_005_000, &text("lunch?", 1_700_000_005_000)).await;
        let mut reply = text("yes", 1_700_000_006_000);
        reply.quote = Some(data_message::Quote { id: Some(1_700_000_005_000), author_aci: Some(ALICE.into()), text: Some("lunch?".into()), ..Default::default() });
        data_message(&ctx, &person(ALICE), uuid(ME), 1_700_000_006_000, &reply).await;
        let rows = backlog(&state, &only_buffer(&state));
        let quote = rows[1].reply_to.as_ref().expect("a reply");
        assert_eq!((quote.id.as_str(), quote.from.as_str(), quote.body.as_str()), (rows[0].id.as_str(), "Alice", "lunch?"));
    }

    #[tokio::test]
    async fn reactions_are_counted_and_taken_back() {
        let (state, store) = world("react").await;
        let ctx = ctx(&state, &store);
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_007_000, &text("big news", 1_700_000_007_000)).await;
        let react = |remove: bool| DataMessage {
            reaction: Some(data_message::Reaction { emoji: Some("👍".into()), remove: Some(remove), target_author_aci: Some(ALICE.into()), target_sent_timestamp: Some(1_700_000_007_000), ..Default::default() }),
            ..Default::default()
        };
        data_message(&ctx, &person(ALICE), uuid(ME), 1_700_000_007_500, &react(false)).await;
        let buffer = only_buffer(&state);
        let reactions = backlog(&state, &buffer)[0].reactions.clone();
        assert_eq!((reactions.len(), reactions[0].emoji.as_str(), reactions[0].count, reactions[0].me), (1, "👍", 1, true));
        data_message(&ctx, &person(ALICE), uuid(ME), 1_700_000_008_000, &react(true)).await;
        assert!(backlog(&state, &buffer)[0].reactions.is_empty());
    }

    #[tokio::test]
    async fn a_new_reaction_from_the_same_person_replaces_theirs() {
        let (state, store) = world("react-again").await;
        let ctx = ctx(&state, &store);
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_017_000, &text("news", 1_700_000_017_000)).await;
        let react = |emoji: &str| DataMessage {
            reaction: Some(data_message::Reaction { emoji: Some(emoji.into()), remove: Some(false), target_author_aci: Some(ALICE.into()), target_sent_timestamp: Some(1_700_000_017_000), ..Default::default() }),
            ..Default::default()
        };
        data_message(&ctx, &person(ALICE), uuid(BOB), 1_700_000_017_100, &react("😂")).await;
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_017_200, &react("😂")).await;
        // Bob changes his mind: his laugh goes, Alice's stays.
        data_message(&ctx, &person(ALICE), uuid(BOB), 1_700_000_017_300, &react("👍")).await;
        let mut got: Vec<(String, i64)> = backlog(&state, &only_buffer(&state))[0].reactions.iter().map(|r| (r.emoji.clone(), r.count)).collect();
        got.sort();
        assert_eq!(got, vec![("👍".to_string(), 1), ("😂".to_string(), 1)]);
    }

    #[tokio::test]
    async fn after_an_edit_a_reaction_a_quote_and_a_delete_name_the_newest_revision_and_still_find_it() {
        let (state, store) = world("edited-names").await;
        let ctx = ctx(&state, &store);
        let thread = person(ALICE);
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_020_000, &text("first", 1_700_000_020_000)).await;
        edited(&ctx, &thread, uuid(ALICE), &EditMessage { target_sent_timestamp: Some(1_700_000_020_000), data_message: Some(text("second", 1_700_000_021_000)) }).await;
        // A second edit names the message by its first send, as edits do.
        edited(&ctx, &thread, uuid(ALICE), &EditMessage { target_sent_timestamp: Some(1_700_000_020_000), data_message: Some(text("third", 1_700_000_022_000)) }).await;
        let buffer = only_buffer(&state);
        let original = format!("1700000020000-{ALICE}");
        // As seen on the first real account: a heart on the edited message names its newest revision.
        let heart = DataMessage {
            reaction: Some(data_message::Reaction { emoji: Some("❤️".into()), remove: Some(false), target_author_aci: Some(ALICE.into()), target_sent_timestamp: Some(1_700_000_022_000), ..Default::default() }),
            ..Default::default()
        };
        data_message(&ctx, &thread, uuid(ME), 1_700_000_023_000, &heart).await;
        let rows = backlog(&state, &buffer);
        assert_eq!((rows[0].id.as_str(), rows[0].body.as_str(), rows[0].reactions.len()), (original.as_str(), "third", 1));
        // A reply quoting it by the same name points at it.
        let mut reply = text("agreed", 1_700_000_024_000);
        reply.quote = Some(data_message::Quote { id: Some(1_700_000_022_000), author_aci: Some(ALICE.into()), text: Some("third".into()), ..Default::default() });
        data_message(&ctx, &thread, uuid(ME), 1_700_000_024_000, &reply).await;
        let rows = backlog(&state, &buffer);
        assert_eq!(rows[1].reply_to.as_ref().map(|r| r.id.as_str()), Some(original.as_str()));
        // moho names it the same way back.
        assert_eq!(super::super::revisions::latest_ms(&store, &original, 1_700_000_020_000), 1_700_000_022_000);
        // And taken back by that name, it goes.
        let take_back = DataMessage { delete: Some(data_message::Delete { target_sent_timestamp: Some(1_700_000_022_000) }), ..Default::default() };
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_025_000, &take_back).await;
        assert!(backlog(&state, &buffer).iter().all(|m| m.id != original));
    }

    #[tokio::test]
    async fn an_edited_message_deleted_on_the_phone_by_its_newest_revision_goes_here_too() {
        use presage::proto::{addressable_message::Author, conversation_identifier::Identifier, sync_message::delete_for_me::MessageDeletes, sync_message::DeleteForMe, AddressableMessage, ConversationIdentifier};
        let (state, store) = world("delete-for-me").await;
        let ctx = ctx(&state, &store);
        let thread = person(ME);
        data_message(&ctx, &thread, uuid(ME), 1_700_000_030_000, &text("first", 1_700_000_030_000)).await;
        edited(&ctx, &thread, uuid(ME), &EditMessage { target_sent_timestamp: Some(1_700_000_030_000), data_message: Some(text("second", 1_700_000_031_000)) }).await;
        data_message(&ctx, &thread, uuid(ME), 1_700_000_032_000, &text("stays", 1_700_000_032_000)).await;
        let buffer = only_buffer(&state);
        // As the phone sent it on the first real account: Note to Self, the message named by its edit's time.
        let deletes = DeleteForMe {
            message_deletes: vec![MessageDeletes {
                conversation: Some(ConversationIdentifier { identifier: Some(Identifier::ThreadServiceId(ME.into())) }),
                messages: vec![AddressableMessage { author: Some(Author::AuthorServiceId(ME.into())), sent_timestamp: Some(1_700_000_031_000) }],
            }],
            ..Default::default()
        };
        deleted_on_phone(&ctx, &deletes).await;
        let rows = backlog(&state, &buffer);
        assert_eq!(rows.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), vec!["stays"]);
    }

    #[tokio::test]
    async fn a_message_is_taken_back_by_its_author_and_changed_by_an_edit() {
        let (state, store) = world("edit").await;
        let ctx = ctx(&state, &store);
        let thread = person(ALICE);
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_009_000, &text("teh plan", 1_700_000_009_000)).await;
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_010_000, &text("oops", 1_700_000_010_000)).await;
        let buffer = only_buffer(&state);
        edited(&ctx, &thread, uuid(ALICE), &EditMessage { target_sent_timestamp: Some(1_700_000_009_000), data_message: Some(text("the plan", 1_700_000_011_000)) }).await;
        let rows = backlog(&state, &buffer);
        assert_eq!((rows[0].body.as_str(), rows[0].edited), ("the plan", true));
        let take_back = DataMessage { delete: Some(data_message::Delete { target_sent_timestamp: Some(1_700_000_010_000) }), ..Default::default() };
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_012_000, &take_back).await;
        let rows = backlog(&state, &buffer);
        assert_eq!(rows.len(), 1);
        // Somebody else cannot take back Alice's message.
        let forged = DataMessage { delete: Some(data_message::Delete { target_sent_timestamp: Some(1_700_000_009_000) }), ..Default::default() };
        data_message(&ctx, &thread, uuid(BOB), 1_700_000_013_000, &forged).await;
        assert_eq!(backlog(&state, &buffer).len(), 1);
    }

    #[tokio::test]
    async fn a_new_timer_is_a_line_in_the_conversation() {
        let (state, store) = world("timer").await;
        let ctx = ctx(&state, &store);
        let change = DataMessage { flags: Some(EXPIRATION_TIMER_UPDATE), expire_timer: Some(86_400), timestamp: Some(1_700_000_014_000), ..Default::default() };
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_014_000, &change).await;
        let rows = backlog(&state, &only_buffer(&state));
        assert_eq!((rows[0].kind.as_str(), rows[0].body.as_str()), ("system", "Alice set disappearing messages to 1 day"));
    }

    #[tokio::test]
    async fn media_and_things_moho_cannot_draw_are_named_not_dropped() {
        let (state, store) = world("media").await;
        let ctx = ctx(&state, &store);
        let mut dm = text("look", 1_700_000_015_000);
        dm.attachments = vec![AttachmentPointer { content_type: Some("image/jpeg".into()), ..Default::default() }];
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_015_000, &dm).await;
        let mut gift = DataMessage { timestamp: Some(1_700_000_016_000), ..Default::default() };
        gift.gift_badge = Some(Default::default());
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_016_000, &gift).await;
        let rows = backlog(&state, &only_buffer(&state));
        assert_eq!(rows[0].body, "look");
        assert_eq!((rows[0].attachments.len(), rows[0].attachments[0].kind.as_str()), (1, "image"));
        assert!(rows[0].attachments[0].path.as_deref().is_some_and(|p| p.replace('\\', "/").contains("/signal-media/")));
        assert!(rows[1].body.contains("not supported in moho"), "{}", rows[1].body);
    }

    fn handle(own: &str) -> (Handle, tokio::sync::mpsc::UnboundedReceiver<super::super::Command>) {
        let (commands, rx) = tokio::sync::mpsc::unbounded_channel();
        let store = SignalStore::open_in_memory(presage::model::identity::OnNewIdentity::Trust).unwrap();
        (Handle { account_id: ACCOUNT.to_string(), own: uuid(own), store, memory: Default::default(), commands }, rx)
    }

    fn content_from(sender: &str, body: ContentBody, needs_receipt: bool) -> Content {
        content_at(sender, body, needs_receipt, 1_700_000_100_000)
    }

    fn content_at(sender: &str, body: ContentBody, needs_receipt: bool, at_ms: i64) -> Content {
        use presage::libsignal_service::{content::Metadata, protocol::Aci};
        let at = chrono::DateTime::from_timestamp_millis(at_ms).unwrap();
        Content {
            metadata: Metadata {
                sender: ServiceId::Aci(Aci::from(uuid(sender))),
                destination: ServiceId::Aci(Aci::from(uuid(ME))),
                sender_device: presage::libsignal_service::protocol::DeviceId::new(1).unwrap(),
                pni_verified: None,
                client_timestamp: at,
                server_timestamp: at,
                needs_receipt,
                unidentified_sender: false,
                was_plaintext: false,
                server_guid: None,
            },
            body,
        }
    }

    #[tokio::test]
    async fn a_read_receipt_moves_the_readers_marker_forward_only() {
        let (state, store) = world("receipt").await;
        let ctx = ctx(&state, &store);
        let (handle, _rx) = handle(ME);
        state.runtime.set_signal_handle(ACCOUNT, handle.clone());
        // Two messages the account sent to Alice, kept in the library's store as it keeps what it sends.
        for at in [1_700_000_020_000u64, 1_700_000_030_000] {
            data_message(&ctx, &person(ALICE), uuid(ME), at, &text("x", at)).await;
            let saved = content_at(ME, ContentBody::DataMessage(text("x", at)), false, at as i64);
            store.save_message(&person(ALICE), saved).await.unwrap();
        }
        let mut events = state.events.subscribe();
        let read = |ts: u64| content_from(ALICE, ContentBody::ReceiptMessage(ReceiptMessage { r#type: Some(receipt_message::Type::Read as i32), timestamp: vec![ts] }), false);
        let receipt = |ts: u64| ReceiptMessage { r#type: Some(receipt_message::Type::Read as i32), timestamp: vec![ts] };
        // What was said, by event name: the read marker, and each message's tick.
        let mut drain = || {
            let mut got = Vec::new();
            while let Ok(e) = events.try_recv() {
                got.push(e);
            }
            got
        };
        let ticks = |got: &[crate::events::Event]| got.iter().filter(|e| e.name == "messageDelivery").map(|e| (e.data["messageId"].as_str().unwrap_or("").to_string(), e.data["delivery"].as_str().unwrap_or("").to_string())).collect::<Vec<_>>();
        let markers = |got: &[crate::events::Event]| got.iter().filter(|e| e.name == "readReceipts").cloned().collect::<Vec<_>>();
        // Delivered first: the tick moves, and no reader is marked.
        let delivered = ReceiptMessage { r#type: Some(receipt_message::Type::Delivery as i32), timestamp: vec![1_700_000_030_000] };
        receipt_seen(&ctx, &handle, &read(1_700_000_030_000), &delivered).await;
        let got = drain();
        assert_eq!(ticks(&got), vec![(format!("1700000030000-{ME}"), "delivered".to_string())]);
        assert!(markers(&got).is_empty(), "a delivery receipt is not a reading");
        receipt_seen(&ctx, &handle, &read(1_700_000_030_000), &receipt(1_700_000_030_000)).await;
        let got = drain();
        assert_eq!(ticks(&got), vec![(format!("1700000030000-{ME}"), "read".to_string())]);
        let event = markers(&got).pop().expect("a marker");
        assert_eq!(event.data["readers"][0]["nick"], "Alice");
        assert_eq!(event.data["readers"][0]["messageId"], format!("1700000030000-{ME}"));
        // An older receipt arriving late does not move the marker back (its own message is read, though).
        receipt_seen(&ctx, &handle, &read(1_700_000_020_000), &receipt(1_700_000_020_000)).await;
        let got = drain();
        assert!(markers(&got).is_empty());
        assert_eq!(ticks(&got), vec![(format!("1700000020000-{ME}"), "read".to_string())]);
        // A late delivery receipt does not undo a read.
        receipt_seen(&ctx, &handle, &read(1_700_000_030_000), &delivered).await;
        assert!(drain().is_empty());
    }

    #[tokio::test]
    async fn typing_is_shown_for_an_open_conversation_and_ends() {
        let (state, store) = world("typing").await;
        let ctx = ctx(&state, &store);
        let (handle, _rx) = handle(ME);
        let started = TypingMessage { timestamp: Some(1), action: Some(typing_message::Action::Started as i32), group_id: None };
        // Nobody is typing in a conversation that is not open.
        let mut events = state.events.subscribe();
        typing_seen(&ctx, &handle, &content_from(ALICE, ContentBody::TypingMessage(started.clone()), false), &started).await;
        assert!(events.try_recv().is_err());
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_040_000, &text("hi", 1_700_000_040_000)).await;
        while events.try_recv().is_ok() {}
        typing_seen(&ctx, &handle, &content_from(ALICE, ContentBody::TypingMessage(started.clone()), false), &started).await;
        let event = events.try_recv().expect("typing");
        assert_eq!((event.name, event.data["nicks"][0].as_str()), ("typing", Some("Alice")));
        let stopped = TypingMessage { timestamp: Some(2), action: Some(typing_message::Action::Stopped as i32), group_id: None };
        typing_seen(&ctx, &handle, &content_from(ALICE, ContentBody::TypingMessage(stopped.clone()), false), &stopped).await;
        assert_eq!(events.try_recv().expect("cleared").data["nicks"].as_array().map(Vec::len), Some(0));
    }

    #[tokio::test]
    async fn a_message_that_asks_for_a_receipt_gets_a_delivery_receipt_and_nothing_more() {
        let (handle, mut rx) = handle(ME);
        let asking = content_from(ALICE, ContentBody::DataMessage(text("hi", 5)), true);
        delivered(&handle, &asking, 5);
        match rx.try_recv().expect("a receipt") {
            super::super::Command::Receipt { kind, timestamps, .. } => assert_eq!((kind, timestamps), (receipt_message::Type::Delivery, vec![5])),
            other => panic!("{other:?}"),
        }
        delivered(&handle, &content_from(ALICE, ContentBody::DataMessage(text("hi", 6)), false), 6);
        // The account's own messages from another device are not receipted to itself.
        delivered(&handle, &content_from(ME, ContentBody::DataMessage(text("hi", 7)), true), 7);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn reading_a_conversation_tells_its_senders_only_if_the_phone_says_read_receipts_are_on() {
        use super::super::{send, Command};
        let (state, store) = world("reading").await;
        let ctx = ctx(&state, &store);
        let (handle, mut rx) = handle(ME);
        state.runtime.set_signal_handle(ACCOUNT, handle.clone());
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_050_000, &text("one", 1_700_000_050_000)).await;
        data_message(&ctx, &person(ALICE), uuid(ME), 1_700_000_051_000, &text("two", 1_700_000_051_000)).await;
        let buffer = only_buffer(&state);
        // Unknown settings: the phone is told, Alice is not.
        send::mark_read(&state, &buffer).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::ReadSync { reads, .. }) if reads == vec![(uuid(ALICE), 1_700_000_050_000)]));
        assert!(rx.try_recv().is_err());
        // Reading again sends nothing.
        send::mark_read(&state, &buffer).unwrap();
        assert!(rx.try_recv().is_err());
        // With receipts on, a new message from Alice is receipted as read.
        handle.memory.set_synced(crate::backend::signal::memory::Synced { read_receipts: Some(true), ..Default::default() });
        data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_052_000, &text("three", 1_700_000_052_000)).await;
        send::mark_read(&state, &buffer).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::Receipt { kind: receipt_message::Type::Read, timestamps, .. }) if timestamps == vec![1_700_000_052_000]));
        assert!(matches!(rx.try_recv(), Ok(Command::ReadSync { .. })));
    }

    #[tokio::test]
    async fn a_disappearing_message_goes_when_its_time_comes_and_not_before_it_was_seen() {
        use super::super::{expiry, send};
        let (state, store) = world("vanish").await;
        let ctx = ctx(&state, &store);
        let (handle, _rx) = handle(ME);
        let handle = Handle { store: store.clone(), ..handle };
        state.runtime.set_signal_handle(ACCOUNT, handle.clone());
        let now_ms = (expiry::now() * 1000) as u64;
        // A message received with a one-minute timer, and one the account sent with a timer that has already run out.
        let mut incoming = text("secret", now_ms);
        incoming.expire_timer = Some(60);
        data_message(&ctx, &person(ALICE), uuid(ALICE), now_ms, &incoming).await;
        let mut mine = text("mine", now_ms - 120_000);
        mine.expire_timer = Some(60);
        data_message(&ctx, &person(ALICE), uuid(ME), now_ms - 120_000, &mine).await;
        let buffer = only_buffer(&state);
        assert_eq!(backlog(&state, &buffer).len(), 2);
        assert_eq!(store.expiry_count().unwrap(), 2);
        // Only the account's own is due: the other has not been looked at.
        assert_eq!(expiry::sweep(&state, &store).await, 1);
        let rows = backlog(&state, &buffer);
        assert_eq!(rows.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), vec!["secret"]);
        // Looking at the conversation starts its clock; a minute later it is gone.
        send::mark_read(&state, &buffer).unwrap();
        assert_eq!(store.expiry_due(expiry::now()).unwrap().len(), 0);
        assert_eq!(store.expiry_due(expiry::now() + 61).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_changed_safety_number_is_told_in_the_conversation_with_that_person() {
        use presage::libsignal_service::protocol::{DeviceId, IdentityKeyPair, IdentityKeyStore, ProtocolAddress};
        use presage::store::Store;
        let (state, store) = world("safety").await;
        let ctx = ctx(&state, &store);
        let mut rng = rand09::rng();
        let address = ProtocolAddress::new(ServiceId::Aci(presage::libsignal_service::protocol::Aci::from(uuid(ALICE))).service_id_string(), DeviceId::new(1).unwrap());
        let mut protocol = store.aci_protocol_store();
        protocol.save_identity(&address, IdentityKeyPair::generate(&mut rng).identity_key()).await.unwrap();
        // Meeting somebody is not a change.
        announce_changed_identities(&ctx, 1_700_000_200_000).await;
        assert!(state.runtime.list_buffers().is_empty());
        protocol.save_identity(&address, IdentityKeyPair::generate(&mut rng).identity_key()).await.unwrap();
        announce_changed_identities(&ctx, 1_700_000_201_000).await;
        let rows = backlog(&state, &only_buffer(&state));
        assert_eq!(rows[0].kind, "system");
        assert!(rows[0].body.contains("safety number with Alice has changed"), "{}", rows[0].body);
        // And once told, not told again.
        announce_changed_identities(&ctx, 1_700_000_202_000).await;
        assert_eq!(backlog(&state, &only_buffer(&state)).len(), 1);
        // Marked verified, then changed: no longer verified, and held until looked at.
        store.set_blob(&format!("verified:{}", uuid(ALICE)), b"1").unwrap();
        protocol.save_identity(&address, IdentityKeyPair::generate(&mut rng).identity_key()).await.unwrap();
        announce_changed_identities(&ctx, 1_700_000_203_000).await;
        assert!(backlog(&state, &only_buffer(&state))[1].body.contains("you had marked them verified"));
        assert!(!super::super::profile::was_verified(&store, &uuid(ALICE)));
        assert!(super::super::profile::unconfirmed(&store, &uuid(ALICE)));
        super::super::profile::confirm(&store, &uuid(ALICE));
        assert!(!super::super::profile::unconfirmed(&store, &uuid(ALICE)));
    }

    #[tokio::test]
    async fn an_edit_brings_its_styles_an_older_one_arriving_late_changes_nothing_and_one_that_overtook_its_message_is_laid_over_it() {
        let (state, store) = world("edit-order").await;
        let ctx = ctx(&state, &store);
        let thread = person(ALICE);
        let bold = |length: u32| BodyRange { start: Some(0), length: Some(length), associated_value: Some(body_range::AssociatedValue::Style(body_range::Style::Bold as i32)) };
        let edit = |target: u64, dm: DataMessage| EditMessage { target_sent_timestamp: Some(target), data_message: Some(dm) };
        let mut events = state.events.subscribe();
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_100_000, &DataMessage { body_ranges: vec![bold(5)], ..text("first", 1_700_000_100_000) }).await;
        let newest = DataMessage { body_ranges: vec![bold(5)], ..text("third thing", 1_700_000_103_000) };
        edited(&ctx, &thread, uuid(ALICE), &edit(1_700_000_100_000, newest)).await;
        edited(&ctx, &thread, uuid(ALICE), &edit(1_700_000_100_000, text("second", 1_700_000_102_000))).await;
        let buffer = only_buffer(&state);
        let row = backlog(&state, &buffer).remove(0);
        assert_eq!(row.body, "third thing");
        assert!(row.html.as_deref().is_some_and(|h| h.contains("third") && !h.contains("first")), "{:?}", row.html);
        // Changed to plain words: the styles go, and the window is told so.
        edited(&ctx, &thread, uuid(ALICE), &edit(1_700_000_100_000, text("plain", 1_700_000_104_000))).await;
        assert_eq!(backlog(&state, &buffer)[0].html, None);
        let mut last = None;
        while let Ok(event) = events.try_recv() {
            if event.name == "messageUpdated" {
                last = Some(event.data.clone());
            }
        }
        let last = last.expect("told");
        assert!(last.get("html").is_some_and(|h| h.is_null()) && last["body"] == "plain", "{last}");

        // The edit first, as a device that was away can get them; the library has kept it by then.
        let early = edit(1_700_000_110_000, text("the plan", 1_700_000_111_000));
        let content = content_at(ALICE, ContentBody::EditMessage(early.clone()), false, 1_700_000_111_000);
        store.save_message(&thread, content).await.unwrap();
        edited(&ctx, &thread, uuid(ALICE), &early).await;
        assert_eq!(backlog(&state, &buffer).len(), 1);
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_110_000, &text("teh plan", 1_700_000_110_000)).await;
        let rows = backlog(&state, &buffer);
        assert_eq!((rows[1].body.as_str(), rows[1].edited), ("the plan", true));
    }

    #[tokio::test]
    async fn a_ring_or_a_story_from_a_stranger_or_somebody_blocked_does_not_get_in() {
        use presage::libsignal_service::proto::{storage_record, ContactRecord, StorageRecord};
        use presage::proto::{call_message, CallMessage, StoryMessage};
        const STRANGER: &str = "33333333-3333-4333-8333-333333333333";
        let (state, store) = world("gates").await;
        // An account name of its own: what the storage service said is kept for the whole process.
        let account = "signal:gates-test";
        let ctx = Ctx::new(&state, account, store.clone(), uuid(ME));
        let contact = |aci: &str, blocked: bool| StorageRecord { record: Some(storage_record::Record::Contact(ContactRecord { aci: aci.into(), whitelisted: !blocked, blocked, ..Default::default() })) };
        super::super::storage::keep(account, &store, super::super::storage::Kept::from_records(4, &[contact(ALICE, false), contact(BOB, true)]));
        let offer = CallMessage { offer: Some(call_message::Offer { id: Some(1), ..Default::default() }), ..Default::default() };
        let answer = CallMessage { answer: Some(call_message::Answer { id: Some(1), ..Default::default() }), ..Default::default() };
        assert!(may_ring(&ctx, &uuid(ALICE), &offer).await);
        assert!(!may_ring(&ctx, &uuid(BOB), &offer).await && !may_ring(&ctx, &uuid(BOB), &answer).await);
        assert!(!may_ring(&ctx, &uuid(STRANGER), &offer).await);
        assert!(may_ring(&ctx, &uuid(STRANGER), &answer).await, "a call made from here to somebody new is answered");
        let to_people = StoryMessage::default();
        let to_group = StoryMessage { group: Some(presage::proto::GroupContextV2 { master_key: Some(vec![5; 32]), ..Default::default() }), ..Default::default() };
        assert!(may_show_story(&ctx, &uuid(ALICE), &to_people).await);
        assert!(!may_show_story(&ctx, &uuid(BOB), &to_people).await && !may_show_story(&ctx, &uuid(BOB), &to_group).await);
        assert!(!may_show_story(&ctx, &uuid(STRANGER), &to_people).await);
        assert!(may_show_story(&ctx, &uuid(STRANGER), &to_group).await, "a member of a group the account is in");
        super::super::storage::forget(account);
    }

    #[tokio::test]
    async fn news_told_twice_is_one_line_and_a_call_is_said_to_have_started_once() {
        let (state, store) = world("told-twice").await;
        let ctx = ctx(&state, &store);
        let thread = Thread::Group([8; 32]);
        let call = |at: u64| DataMessage { group_call_update: Some(data_message::GroupCallUpdate { era_id: Some("abc".into()) }), timestamp: Some(at), ..Default::default() };
        data_message(&ctx, &thread, uuid(ALICE), 1_700_000_120_000, &call(1_700_000_120_000)).await;
        data_message(&ctx, &thread, uuid(BOB), 1_700_000_121_000, &call(1_700_000_121_000)).await;
        let timer = DataMessage { flags: Some(EXPIRATION_TIMER_UPDATE), expire_timer: Some(60), expire_timer_version: Some(3), ..text("", 1_700_000_122_000) };
        for _ in 0..2 {
            data_message(&ctx, &person(ALICE), uuid(ALICE), 1_700_000_122_000, &timer).await;
        }
        let said: Vec<usize> = state.runtime.list_buffers().iter().map(|b| backlog(&state, b).len()).collect();
        assert_eq!(said, [1, 1]);
    }

    #[tokio::test]
    async fn a_group_the_account_is_taken_out_of_is_left_unless_it_is_back_in_by_then() {
        use presage::libsignal_service::groups_v2::{GroupChange, GroupChanges};
        let (state, store) = world("taken-out").await;
        let ctx = ctx(&state, &store);
        let group = |revision: u32| Group { title: "Climbing".into(), avatar: String::new(), disappearing_messages_timer: None, access_control: None, revision, members: Vec::new(), pending_members: Vec::new(), requesting_members: Vec::new(), invite_link_password: Vec::new(), description: None, announcements_only: false, banned: Vec::new() };
        let removed = |who: &str, version: u32| GroupChanges { group_id: [0; 32], editor: Aci::from(uuid(BOB)), version, changes: vec![GroupChange::DeleteMember(Aci::from(uuid(who)))], change_epoch: 0 };
        let key = [9u8; 32];
        store.save_group(key, group(5)).await.unwrap();
        taken_out(&ctx, &key, &removed(ALICE, 6)).await;
        assert!(!store.has_left(&key), "somebody else was");
        taken_out(&ctx, &key, &removed(ME, 4)).await;
        assert!(!store.has_left(&key), "from before the account was let back in");
        taken_out(&ctx, &key, &removed(ME, 6)).await;
        assert!(store.has_left(&key));
    }

    #[test]
    fn the_phones_call_log_becomes_words() {
        use presage::proto::sync_message::call_event::{Direction, Event, Type};
        let say = |t: Type, d: Direction, e: Event| call_words(t as i32, d as i32, e as i32);
        assert_eq!(say(Type::AudioCall, Direction::Incoming, Event::NotAccepted).as_deref(), Some("Missed voice call"));
        assert_eq!(say(Type::VideoCall, Direction::Incoming, Event::Accepted).as_deref(), Some("Incoming video call"));
        assert_eq!(say(Type::AudioCall, Direction::Outgoing, Event::Accepted).as_deref(), Some("Outgoing voice call"));
        assert_eq!(say(Type::VideoCall, Direction::Outgoing, Event::NotAccepted).as_deref(), Some("Outgoing video call, not answered"));
        assert_eq!(say(Type::GroupCall, Direction::Incoming, Event::NotAccepted).as_deref(), Some("Missed group call"));
        assert_eq!(say(Type::AudioCall, Direction::Incoming, Event::Delete), None);
        assert_eq!(say(Type::AudioCall, Direction::Incoming, Event::Observed), None);
    }
}
