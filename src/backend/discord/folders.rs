//! The order this account's servers are in on Discord, and the folders they are kept in there.
//!
//! Discord keeps both in the account's settings and sends them unasked: READY carries the settings as a protobuf
//! (`user_settings_proto`, whatever capabilities IDENTIFY declares) and `USER_SETTINGS_PROTO_UPDATE` says when they
//! change. A client that has not declared USER_SETTINGS_PROTO, as this one has not, is sent the older JSON form as well
//! (`user_settings`, `USER_SETTINGS_UPDATE`), which is read when there is no protobuf. No request is made for either.
//!
//! The fields and their numbers are from the published definitions:
//! <https://github.com/discord-userdoccers/discord-protos> (`discord_users/v1/PreloadedUserSettings.proto`) and
//! <https://docs.discord.food/resources/user-settings-proto>.
//!
//! What is kept here is the older form's list, since it says everything the protobuf does: every server is in an entry,
//! and one that is in no folder is an entry of its own with no `id`.

use crate::state::AppState;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use prost::Message;
use serde_json::{json, Value};
use std::collections::HashMap;

/// `PreloadedUserSettings`, of which only the folders are read.
#[derive(Clone, PartialEq, Message)]
struct PreloadedUserSettings {
    #[prost(message, optional, tag = "14")]
    guild_folders: Option<GuildFolders>,
}

#[derive(Clone, PartialEq, Message)]
struct GuildFolders {
    #[prost(message, repeated, tag = "1")]
    folders: Vec<GuildFolder>,
    /// The order alone, from before there were folders.
    #[prost(fixed64, repeated, tag = "2")]
    guild_positions: Vec<u64>,
}

/// `id`, `name` and `color` are the protobuf wrapper types (`Int64Value` and so on), so that each can be left unsaid.
#[derive(Clone, PartialEq, Message)]
struct GuildFolder {
    #[prost(fixed64, repeated, tag = "1")]
    guild_ids: Vec<u64>,
    #[prost(message, optional, tag = "2")]
    id: Option<i64>,
    #[prost(message, optional, tag = "3")]
    name: Option<String>,
    #[prost(message, optional, tag = "4")]
    color: Option<u64>,
}

/// The settings type (`UserSettingsProtoType`) that has the folders.
const PRELOADED: i64 = 1;

/// What READY is given to keep the list as it now stands, for a session picked up again after a restart: see
/// `session_store::SessionFile::folders`.
pub(super) const KEPT: &str = "moho_guild_folders";

/// What an account has said of its servers.
#[derive(Clone, Default)]
pub struct Arrangement {
    list: Vec<Value>,
    /// Read from the protobuf, which the older form does not then replace.
    from_proto: bool,
}

/// The list in a settings protobuf. The outer `None` is one that could not be read; the inner, one without folders.
fn read_proto(encoded: &str) -> Option<Option<Vec<Value>>> {
    let settings = PreloadedUserSettings::decode(STANDARD.decode(encoded).ok()?.as_slice()).ok()?;
    Some(settings.guild_folders.map(|kept| {
        if kept.folders.is_empty() {
            return kept.guild_positions.iter().map(|id| json!({ "guild_ids": [id.to_string()], "id": null })).collect();
        }
        kept.folders
            .iter()
            .map(|f| json!({ "guild_ids": f.guild_ids.iter().map(u64::to_string).collect::<Vec<_>>(), "id": f.id, "name": f.name, "color": f.color }))
            .collect()
    }))
}

/// The list in the older form of the settings.
fn read_json(settings: &Value) -> Option<Vec<Value>> {
    if let Some(folders) = settings["guild_folders"].as_array().filter(|l| !l.is_empty()) {
        return Some(folders.clone());
    }
    if let Some(positions) = settings["guild_positions"].as_array().filter(|l| !l.is_empty()) {
        return Some(positions.iter().map(|id| json!({ "guild_ids": [id], "id": null })).collect());
    }
    settings["guild_folders"].as_array().cloned()
}

fn arrangement_in_ready(ready: &Value) -> Option<Arrangement> {
    if let Some(list) = ready[KEPT].as_array() {
        return Some(Arrangement { list: list.clone(), from_proto: true });
    }
    if let Some(list) = ready["user_settings_proto"].as_str().and_then(read_proto).flatten() {
        return Some(Arrangement { list, from_proto: true });
    }
    read_json(&ready["user_settings"]).map(|list| Arrangement { list, from_proto: false })
}

/// Takes the account's arrangement from READY. After its servers are registered, so that they are put in order once.
pub(super) fn note_ready(state: &AppState, account_id: &str, ready: &Value) {
    if let Some(arrangement) = arrangement_in_ready(ready) {
        state.runtime.set_discord_arrangement(account_id, arrangement);
    }
    place(state, account_id);
}

/// A `USER_SETTINGS_PROTO_UPDATE`: the list as it now stands, when it is the folders that changed.
///
/// A partial update carries only what changed, and the folders whole when they are in it. One that is not partial and
/// names none is an account with nothing arranged.
pub(super) fn proto_updated(state: &AppState, account_id: &str, update: &Value) -> Option<Vec<Value>> {
    if update["settings"]["type"].as_i64() != Some(PRELOADED) {
        return None;
    }
    let Some(read) = update["settings"]["proto"].as_str().and_then(read_proto) else {
        tracing::debug!("discord[{account_id}]: a settings update could not be read");
        return None;
    };
    let list = match read {
        Some(list) => list,
        None if update["partial"].as_bool() == Some(false) => Vec::new(),
        None => return None,
    };
    state.runtime.set_discord_arrangement(account_id, Arrangement { list: list.clone(), from_proto: true });
    place(state, account_id);
    Some(list)
}

/// A `USER_SETTINGS_UPDATE`, the older form: read only for an account whose protobuf was never seen.
pub(super) fn json_updated(state: &AppState, account_id: &str, update: &Value) -> Option<Vec<Value>> {
    if state.runtime.discord_arrangement(account_id).is_some_and(|a| a.from_proto) {
        return None;
    }
    let list = read_json(update)?;
    state.runtime.set_discord_arrangement(account_id, Arrangement { list: list.clone(), from_proto: false });
    place(state, account_id);
    Some(list)
}

fn guild_ids(entry: &Value) -> impl Iterator<Item = String> + '_ {
    entry["guild_ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())))
}

/// The account's servers in the order Discord's own client lists them, given each one's id, name and when it was
/// joined: those the settings do not place are on top, the last joined first, and the rest as arranged.
fn ordered(list: &[Value], guilds: &[(String, String, String)]) -> Vec<String> {
    let mut place: HashMap<String, usize> = HashMap::new();
    for id in list.iter().flat_map(guild_ids) {
        let next = place.len();
        place.entry(id).or_insert(next);
    }
    let mut all: Vec<&(String, String, String)> = guilds.iter().collect();
    // Joined times are ISO 8601 in UTC, which sort as text.
    all.sort_by(|a, b| match (place.get(&a.0), place.get(&b.0)) {
        (Some(x), Some(y)) => x.cmp(y),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, None) => b.2.cmp(&a.2).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())),
    });
    all.into_iter().map(|g| g.0.clone()).collect()
}

/// The folders, in the window's `RailFolder` shape: what each is called, its colour and the rail entries in it, in
/// order. One without a name is called after what is in it, as Discord does.
fn drawn(account_id: &str, list: &[Value], names: &HashMap<String, String>) -> Vec<Value> {
    let mut taken = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in list {
        let Some(id) = entry["id"].as_i64().map(|n| n.to_string()).or_else(|| entry["id"].as_str().map(str::to_string)) else { continue };
        let guilds: Vec<String> = guild_ids(entry).filter(|g| taken.insert(g.clone())).collect();
        if guilds.is_empty() {
            continue;
        }
        let name = match entry["name"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => name.to_string(),
            None => {
                let known: Vec<&str> = guilds.iter().filter_map(|g| names.get(g).map(String::as_str)).collect();
                if known.is_empty() { "Folder".to_string() } else { known.join(", ") }
            }
        };
        let mut folder = json!({
            "id": format!("{account_id}|folder:{id}"),
            "name": name,
            "members": guilds.iter().map(|g| super::guild_group_id(account_id, g)).collect::<Vec<_>>(),
        });
        if let Some(colour) = entry["color"].as_u64().filter(|c| (1..=0xff_ffff).contains(c)) {
            folder["colour"] = json!(format!("#{colour:06x}"));
        }
        out.push(folder);
    }
    out
}

/// Puts the account's rail entries in Discord's order and says what folders they are in. Safe to run whenever a server
/// appears or is renamed: only what changed is announced.
pub(super) fn place(state: &AppState, account_id: &str) {
    let Some(arrangement) = state.runtime.discord_arrangement(account_id) else { return };
    let prefix = super::guild_group_id(account_id, "");
    let guilds: Vec<(String, String, String)> = state
        .runtime
        .list_buffer_groups()
        .into_iter()
        .filter(|g| g.account_id == account_id)
        .filter_map(|g| Some((g.id.strip_prefix(&prefix)?.to_string(), g.name)))
        .map(|(id, name)| {
            let joined = state.runtime.discord_joined_at(account_id, &id).unwrap_or_default();
            (id, name, joined)
        })
        .collect();
    for (position, id) in ordered(&arrangement.list, &guilds).iter().enumerate() {
        state.runtime.update_buffer_group(state, &super::guild_group_id(account_id, id), |g| g.position = position as i64);
    }
    let names = guilds.into_iter().map(|(id, name, _)| (id, name)).collect();
    let folders = drawn(account_id, &arrangement.list, &names);
    if state.runtime.set_rail_folders(account_id, folders.clone()) {
        state.events.emit("discordGuildFolders", json!({ "accountId": account_id, "folders": folders }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::kick::testkit::simulated_daemon;
    use crate::model::BufferGroup;

    const ACCOUNT: &str = "discord:7";
    const A: u64 = 100_000_000_000_000_001;
    const B: u64 = 100_000_000_000_000_002;
    const C: u64 = 100_000_000_000_000_003;
    const D: u64 = 100_000_000_000_000_004;

    /// The bytes Discord would send, written out by the wire format's own rules rather than by the types above, so that
    /// a wrong field number or type here is a failure and not a mirror image: a folder "Games" (id 5, 0x3498db) with B
    /// and A, then C on its own, with a field of another setting (`versions`, 1) and `status` (11) around it.
    fn sent_by_discord() -> String {
        fn field(number: u8, body: &[u8]) -> Vec<u8> {
            let mut out = vec![number << 3 | 2, body.len() as u8];
            out.extend_from_slice(body);
            out
        }
        let ids = |ids: &[u64]| field(1, &ids.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>());
        // Int64Value { value: 5 }, StringValue { "Games" }, UInt64Value { 0x3498db } (a varint of 4 bytes).
        let games = [ids(&[B, A]), field(2, &[0x08, 5]), field(3, &field(1, b"Games")), field(4, &[0x08, 0xdb, 0xb1, 0xd2, 0x01])].concat();
        let folders = [field(1, &games), field(1, &ids(&[C]))].concat();
        let settings = [field(1, &[0x18, 9]), field(14, &folders), field(11, &field(1, &field(1, b"dnd")))].concat();
        STANDARD.encode(settings)
    }

    fn encoded(folders: Vec<GuildFolder>) -> String {
        STANDARD.encode(PreloadedUserSettings { guild_folders: Some(GuildFolders { folders, guild_positions: vec![] }) }.encode_to_vec())
    }

    fn server(state: &AppState, id: u64, name: &str) {
        state.runtime.upsert_buffer_group(
            state,
            BufferGroup {
                id: super::super::guild_group_id(ACCOUNT, &id.to_string()),
                account_id: ACCOUNT.to_string(),
                service: "discord".to_string(),
                kind: "guild".to_string(),
                name: name.to_string(),
                icon_url: None,
                position: 0,
                pending: false,
            },
        );
    }

    fn rail(state: &AppState) -> Vec<String> {
        state.runtime.list_buffer_groups().into_iter().map(|g| g.name).collect()
    }

    fn daemon(name: &str) -> AppState {
        let state = simulated_daemon(name);
        for (id, name) in [(A, "Alpha"), (B, "Beta"), (C, "Gamma"), (D, "Delta")] {
            server(&state, id, name);
        }
        state
    }

    #[test]
    fn the_folders_are_read_from_the_bytes_discord_sends() {
        let list = read_proto(&sent_by_discord()).expect("readable").expect("has folders");
        assert_eq!(
            Value::Array(list),
            json!([
                { "guild_ids": [B.to_string(), A.to_string()], "id": 5, "name": "Games", "color": 0x3498db },
                { "guild_ids": [C.to_string()], "id": null, "name": null, "color": null },
            ])
        );
        assert_eq!(read_proto("not base64!"), None);
        assert_eq!(read_proto(&STANDARD.encode([0x72, 0x7f, 0x01])), None, "cut short");
        assert_eq!(read_proto(""), Some(None), "settings with nothing in them are the defaults");
    }

    #[test]
    fn ready_puts_the_servers_in_discords_order_and_folders() {
        let state = daemon("discord-folders-ready");
        state.runtime.note_discord_joined(ACCOUNT, &D.to_string(), "2026-12-01T10:00:00.000000+00:00");
        note_ready(&state, ACCOUNT, &json!({ "user_settings_proto": sent_by_discord() }));
        // Delta is in no entry (joined since they were last arranged), which Discord draws on top.
        assert_eq!(rail(&state), ["Delta", "Beta", "Alpha", "Gamma"]);
        assert_eq!(
            Value::Array(state.runtime.rail_folders(ACCOUNT)),
            json!([{
                "id": "discord:7|folder:5", "name": "Games", "colour": "#3498db",
                "members": [format!("discord:7|guild:{B}"), format!("discord:7|guild:{A}")]
            }])
        );
    }

    #[test]
    fn the_older_form_is_read_when_there_is_no_protobuf() {
        let state = daemon("discord-folders-json");
        let old = json!({ "guild_folders": [
            { "guild_ids": [C.to_string()], "id": null, "name": null, "color": null },
            { "guild_ids": [D.to_string(), A.to_string()], "id": 9, "name": "", "color": null },
            { "guild_ids": [B.to_string()], "id": null, "name": null, "color": null },
        ] });
        note_ready(&state, ACCOUNT, &json!({ "user_settings": old }));
        assert_eq!(rail(&state), ["Gamma", "Delta", "Alpha", "Beta"]);
        // A folder without a name is called after what is in it, and has no colour of its own.
        let folders = state.runtime.rail_folders(ACCOUNT);
        assert_eq!(folders[0]["name"], "Delta, Alpha");
        assert!(folders[0].get("colour").is_none());
        // Its updates are followed, until a protobuf has been seen: then only that is.
        let moved = json!({ "guild_folders": [{ "guild_ids": [B.to_string()], "id": null }, { "guild_ids": [A.to_string(), C.to_string(), D.to_string()], "id": null }] });
        assert!(json_updated(&state, ACCOUNT, &json!({ "locale": "en-GB" })).is_none(), "an update about something else");
        assert!(json_updated(&state, ACCOUNT, &moved).is_some());
        assert_eq!(rail(&state), ["Beta", "Alpha", "Gamma", "Delta"]);
        assert!(proto_updated(&state, ACCOUNT, &json!({ "settings": { "type": 1, "proto": sent_by_discord() }, "partial": true })).is_some());
        assert!(json_updated(&state, ACCOUNT, &old).is_none());
        assert_eq!(rail(&state)[1], "Beta");
        // The order alone, from before there were folders.
        let positions = json!({ "guild_folders": [], "guild_positions": [D.to_string(), B.to_string()] });
        assert_eq!(read_json(&positions).unwrap().iter().flat_map(guild_ids).collect::<Vec<_>>(), [D.to_string(), B.to_string()]);
    }

    #[test]
    fn a_change_made_in_another_client_is_followed_and_only_the_folders_are() {
        let state = daemon("discord-folders-update");
        note_ready(&state, ACCOUNT, &json!({ "user_settings_proto": sent_by_discord() }));
        let mut said = state.events.subscribe();
        let update = |proto: String, kind: i64, partial: bool| json!({ "settings": { "type": kind, "proto": proto }, "partial": partial });
        // Settings of another kind (2, FRECENCY), and a change to something else.
        assert!(proto_updated(&state, ACCOUNT, &update(sent_by_discord(), 2, true)).is_none());
        assert!(proto_updated(&state, ACCOUNT, &update(String::new(), 1, true)).is_none());
        assert_eq!(state.runtime.rail_folders(ACCOUNT).len(), 1);
        assert!(said.try_recv().is_err(), "nothing changed, so nothing was said");

        let next = encoded(vec![
            GuildFolder { guild_ids: vec![C, D], id: Some(6), name: Some("Work".into()), color: None },
            GuildFolder { guild_ids: vec![A], ..Default::default() },
            GuildFolder { guild_ids: vec![B], ..Default::default() },
        ]);
        assert!(proto_updated(&state, ACCOUNT, &update(next, 1, true)).is_some());
        assert_eq!(rail(&state), ["Gamma", "Delta", "Alpha", "Beta"]);
        assert_eq!(state.runtime.rail_folders(ACCOUNT)[0]["id"], "discord:7|folder:6");

        // The whole of the settings, with no folders in them: nothing is arranged any more.
        assert_eq!(proto_updated(&state, ACCOUNT, &update(String::new(), 1, false)), Some(vec![]));
        assert!(state.runtime.rail_folders(ACCOUNT).is_empty());
    }

    #[test]
    fn an_account_that_says_nothing_of_it_is_left_as_it_was() {
        let state = daemon("discord-folders-none");
        note_ready(&state, ACCOUNT, &json!({ "guilds": [] }));
        assert_eq!(rail(&state), ["Alpha", "Beta", "Delta", "Gamma"]);
        assert!(state.runtime.rail_folders(ACCOUNT).is_empty());
    }

    #[test]
    fn servers_never_arranged_are_listed_the_last_joined_first() {
        let guilds = [("1", "Old", "2020-01-01T00:00:00+00:00"), ("2", "New", "2026-01-01T00:00:00+00:00"), ("3", "Mid", "2023-01-01T00:00:00+00:00")]
            .map(|(i, n, j)| (i.to_string(), n.to_string(), j.to_string()));
        assert_eq!(ordered(&[], &guilds), ["2", "3", "1"]);
        assert_eq!(ordered(&[json!({ "guild_ids": ["3", "9", "1"], "id": null })], &guilds), ["2", "3", "1"]);
    }
}
