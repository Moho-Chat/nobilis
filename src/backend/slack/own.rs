//! The account's own standing: do not disturb, its profile and picture, its custom status, and how loud each
//! conversation is (Slack's notification preferences).
//!
//! Do not disturb is two things in Slack: a schedule the person set (every night 17:00-09:00, say) and a snooze they
//! started by hand (for an hour, until tomorrow). Somebody is in it when either says so now. moho's own "do not
//! disturb" is the snooze: started for a day unless the account page says otherwise, ended when the status goes back.
//!
//! How loud a conversation is lives in the account's `all_notifications_prefs`, written per conversation with
//! `users.prefs.setNotifications` (as Slack's app writes it): `muted`, and `desktop` (`everything` or `nothing`; Slack
//! refuses `mention` there). moho's levels map onto that as well as they can: All is everything, Mute is muted and
//! nothing, Mentions is muted - which in Slack still says when somebody names you - and Default takes the overrides off.

use super::world::World;
use super::{events, media, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};

fn err(e: super::api::ApiError) -> anyhow::Error {
    anyhow!("{e}")
}

/// Somebody's do-not-disturb, as `dnd.info` and `dnd.teamInfo` say it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Dnd {
    /// A schedule is on, and its next window.
    pub scheduled: bool,
    pub start: i64,
    pub end: i64,
    /// A snooze started by hand, until then (0 none).
    pub snooze_until: i64,
}

impl Dnd {
    pub fn parse(v: &Value) -> Dnd {
        let snoozing = v["snooze_enabled"].as_bool().unwrap_or(false);
        Dnd {
            scheduled: v["dnd_enabled"].as_bool().unwrap_or(false),
            start: v["next_dnd_start_ts"].as_i64().unwrap_or(0),
            end: v["next_dnd_end_ts"].as_i64().unwrap_or(0),
            snooze_until: if snoozing { v["snooze_endtime"].as_i64().unwrap_or(0) } else { 0 },
        }
    }

    /// Whether they are in it at `now` (unix seconds), and until when.
    pub fn active(&self, now: i64) -> Option<i64> {
        if self.snooze_until > now {
            return Some(self.snooze_until);
        }
        // A snooze arrives as a window starting at Slack's own now, which this machine's clock may not have reached yet:
        // a start a couple of minutes ahead counts as begun.
        (self.scheduled && self.start <= now + CLOCK_SLACK && now < self.end).then_some(self.end)
    }
}

/// How far this machine's clock may be behind Slack's.
const CLOCK_SLACK: i64 = 120;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Whether somebody is in do not disturb now.
pub fn in_dnd(world: &World, user: &str) -> bool {
    world.dnd.get(user).is_some_and(|d| d.active(now()).is_some())
}

/// The account's own do not disturb, and that of the people in its direct messages, read at load.
pub async fn load_dnd(state: &AppState, handle: &Handle) {
    if let Ok(own) = handle.api.call("dnd.info", &[]).await {
        let me = handle.own_id();
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).dnd.insert(me, Dnd::parse(&own));
    }
    let partners: Vec<String> = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.conversations.values().filter(|c| c.kind == super::world::Kind::Im).map(|c| c.user.clone()).collect()
    };
    for chunk in partners.chunks(50) {
        if let Ok(v) = handle.api.call("dnd.teamInfo", &[("users", chunk.join(","))]).await {
            let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
            for (id, d) in v["users"].as_object().into_iter().flatten() {
                world.dnd.insert(id.clone(), Dnd::parse(d));
            }
        }
    }
    tell_own(state, handle);
}

/// The account's own standing told to the window: do not disturb wins over presence.
pub fn tell_own(state: &AppState, handle: &Handle) {
    let (me, dnd) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        (world.own_id.clone(), in_dnd(&world, &world.own_id))
    };
    super::people::person_changed(state, handle, &me);
    if dnd {
        state.runtime.set_account_status(&handle.account_id, "dnd");
    }
}

/// `dnd_updated` (the account's own) and `dnd_updated_user` (somebody else's).
pub fn dnd_event(state: &AppState, handle: &Handle, event: &Value) {
    let user = event["user"].as_str().map(str::to_string).unwrap_or_else(|| handle.own_id());
    let d = Dnd::parse(&event["dnd_status"]);
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).dnd.insert(user.clone(), d);
    if user == handle.own_id() {
        tell_own(state, handle);
    } else {
        super::people::person_changed(state, handle, &user);
    }
}

/// Starts (or moves) a snooze for this many minutes.
pub async fn snooze(state: &AppState, handle: &Handle, minutes: i64) -> Result<()> {
    let v = handle.api.call("dnd.setSnooze", &[("num_minutes", minutes.clamp(1, 60 * 24 * 7).to_string())]).await.map_err(err)?;
    let me = handle.own_id();
    {
        let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        let entry = world.dnd.entry(me).or_default();
        entry.snooze_until = v["snooze_endtime"].as_i64().unwrap_or_else(|| now() + minutes * 60);
    }
    tell_own(state, handle);
    Ok(())
}

/// Ends a snooze, and with `schedule` the scheduled do not disturb now in force too.
pub async fn end_dnd(state: &AppState, handle: &Handle, schedule: bool) -> Result<()> {
    let snoozing = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        world.dnd.get(&world.own_id).is_some_and(|d| d.snooze_until > now())
    };
    if snoozing {
        handle.api.call("dnd.endSnooze", &[]).await.map_err(err)?;
    }
    if schedule {
        handle.api.call("dnd.endDnd", &[]).await.map_err(err)?;
    }
    let me = handle.own_id();
    if let Some(d) = handle.world.lock().unwrap_or_else(|e| e.into_inner()).dnd.get_mut(&me) {
        d.snooze_until = 0;
        if schedule {
            d.start = d.end;
        }
    }
    tell_own(state, handle);
    Ok(())
}

/// The account's own profile and standing, as the account page shows it.
pub async fn profile(handle: &Handle) -> Result<Value> {
    let p = handle.api.call("users.profile.get", &[]).await.map_err(err)?;
    let p = &p["profile"];
    let (dnd, presence) = {
        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
        (world.dnd.get(&world.own_id).cloned().unwrap_or_default(), world.me().map(|u| u.presence.clone()).unwrap_or_default())
    };
    let known = workspace_fields(handle).await;
    let details: Vec<Value> = elements(handle).await.unwrap_or_default().into_iter().filter(|e| e["key"].as_str() != Some("title")).collect();
    let field = |name: &str| known.get(name).and_then(|id| p["fields"][id]["value"].as_str()).map(str::to_string);
    let picture = ["image_192", "image_72"].iter().filter_map(|k| p[*k].as_str()).next().and_then(|u| media::public(&handle.account_id, media::AVATARS, u));
    Ok(json!({
        "displayName": p["display_name"],
        "realName": p["real_name"],
        "title": field("title").unwrap_or_else(|| p["title"].as_str().unwrap_or("").to_string()),
        "pronouns": field("pronouns").unwrap_or_else(|| p["pronouns"].as_str().unwrap_or("").to_string()),
        "pronounsKept": known.contains_key("pronouns") || p.get("pronouns").is_some(),
        "details": details,
        "phone": p["phone"],
        "email": p["email"],
        "avatarUrl": picture,
        "statusText": p["status_text"],
        "statusEmoji": p["status_emoji"],
        "statusExpiration": p["status_expiration"],
        "presence": presence,
        "dnd": { "scheduled": dnd.scheduled, "start": dnd.start, "end": dnd.end, "snoozeUntil": dnd.snooze_until, "activeUntil": dnd.active(now()) },
        "workspace": events::workspace_facts(handle),
    }))
}

/// The profile's own fields the account may fill in: the title, and the workspace's others (a date, a link, words).
async fn elements(handle: &Handle) -> Result<Vec<Value>> {
    let v = handle.api.call("users.profile.getSections", &[("user", handle.own_id())]).await.map_err(err)?;
    Ok(fields_of(&v["result"]["data"]["user"]["profileSections"]))
}

fn fields_of(sections: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for s in sections.as_array().into_iter().flatten() {
        for e in s["profileElements"].as_array().into_iter().flatten() {
            let kind = match e["type"].as_str().unwrap_or("") {
                "TEXT" => "text",
                "DATE" => "date",
                "LINK" => "link",
                _ => continue,
            };
            if e["permissions"]["ui"].as_bool() != Some(true) || e["isHidden"].as_bool() == Some(true) {
                continue;
            }
            let value = match kind {
                "date" => &e["date"],
                "link" => &e["uri"],
                _ => &e["text"],
            };
            out.push(json!({ "id": e["elementId"], "section": s["sectionId"], "key": e["elementKey"], "label": e["label"], "kind": kind, "value": value.as_str().unwrap_or("") }));
        }
    }
    out
}

/// Fills in those fields, by their id (`title` for the title), as Slack's own app does: a section at a time, the fields
/// not named left as they are.
async fn set_elements(handle: &Handle, wanted: &serde_json::Map<String, Value>) -> Result<()> {
    let known = elements(handle).await?;
    let mut by_section: std::collections::BTreeMap<String, Vec<Value>> = Default::default();
    for e in &known {
        let Some(value) = e["id"].as_str().and_then(|id| wanted.get(id)).or(e["key"].as_str().filter(|k| *k == "title").and_then(|k| wanted.get(k))).and_then(Value::as_str) else { continue };
        let said = match e["kind"].as_str().unwrap_or("") {
            "date" => json!({ "element_id": e["id"], "date": { "date": value } }),
            "link" => json!({ "element_id": e["id"], "link": { "displayText": "", "uri": value } }),
            _ => json!({ "element_id": e["id"], "text": { "text": value } }),
        };
        by_section.entry(e["section"].as_str().unwrap_or("").to_string()).or_default().push(said);
    }
    for (section, elements) in by_section {
        handle.api.call("users.profile.setSections", &[("user", handle.own_id()), ("section", section), ("elements", Value::Array(elements).to_string())]).await.map_err(err)?;
    }
    Ok(())
}

/// Changes the account's own profile: what is given is changed, the rest left.
pub async fn set_profile(state: &AppState, handle: &Handle, fields: &Value) -> Result<()> {
    // Filled in first, so what Slack answers below already has them.
    let mut filled: serde_json::Map<String, Value> = fields["details"].as_object().cloned().unwrap_or_default();
    if fields["title"].is_string() {
        filled.insert("title".into(), fields["title"].clone());
    }
    if !filled.is_empty() {
        if let Err(e) = set_elements(handle, &filled).await {
            // An older workspace has none of these, and takes the title with the rest.
            tracing::debug!("slack[{}]: the profile's own fields: {e}", handle.account_id);
            if fields["details"].is_object() {
                return Err(e);
            }
        }
    }
    let mut profile = serde_json::Map::new();
    // Title and pronouns are the workspace's own profile fields where it has them (a newer workspace keeps them there,
    // and takes the old top-level names without keeping them).
    let known = workspace_fields(handle).await;
    let mut custom = serde_json::Map::new();
    for (from, name) in [("title", "title"), ("pronouns", "pronouns")] {
        if let (Some(v), Some(id)) = (fields[from].as_str(), known.get(name)) {
            custom.insert(id.clone(), json!({ "value": v, "alt": "" }));
        }
    }
    if !custom.is_empty() {
        profile.insert("fields".into(), Value::Object(custom));
    }
    for (from, to) in [("displayName", "display_name"), ("realName", "real_name"), ("title", "title"), ("pronouns", "pronouns"), ("phone", "phone"), ("statusText", "status_text"), ("statusEmoji", "status_emoji")] {
        if let Some(v) = fields[from].as_str() {
            profile.insert(to.to_string(), json!(v));
        }
    }
    if let Some(t) = fields["statusExpiration"].as_i64() {
        profile.insert("status_expiration".into(), json!(t));
    }
    if profile.is_empty() {
        return Ok(());
    }
    let v = handle.api.call("users.profile.set", &[("profile", Value::Object(profile).to_string())]).await.map_err(err)?;
    // Kept as Slack now has it, so the window shows it before the event comes.
    let me = handle.own_id();
    let mut user = handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.get(&me).cloned().unwrap_or_default();
    let p = &v["profile"];
    if p.is_object() {
        user.display_name = p["display_name"].as_str().unwrap_or("").to_string();
        user.real_name = p["real_name"].as_str().unwrap_or("").to_string();
        user.title = p["title"].as_str().unwrap_or("").to_string();
        user.pronouns = p["pronouns"].as_str().unwrap_or("").to_string();
        user.status_text = p["status_text"].as_str().unwrap_or("").to_string();
        user.status_emoji = p["status_emoji"].as_str().unwrap_or("").to_string();
        user.status_expiration = p["status_expiration"].as_i64().unwrap_or(0);
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).users.insert(me.clone(), user);
    }
    super::people::person_changed(state, handle, &me);
    Ok(())
}

/// The workspace's profile fields by name, read once.
pub async fn workspace_fields(handle: &Handle) -> std::collections::HashMap<String, String> {
    let known = handle.world.lock().unwrap_or_else(|e| e.into_inner()).profile_fields.clone();
    if !known.is_empty() {
        return known;
    }
    let Ok(v) = handle.api.call("team.profile.get", &[]).await else { return known };
    let fields: std::collections::HashMap<String, String> = v["profile"]["fields"].as_array().into_iter().flatten().filter_map(|f| Some((f["field_name"].as_str().filter(|n| !n.is_empty())?.to_lowercase(), f["id"].as_str()?.to_string()))).collect();
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).profile_fields = fields.clone();
    fields
}

/// Sets the account's picture from a file, or (with no file) takes it off.
pub async fn set_photo(handle: &Handle, path: Option<&str>) -> Result<()> {
    match path {
        Some(path) => {
            let bytes = tokio::fs::read(path).await.map_err(|e| anyhow!("reading {path}: {e}"))?;
            let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "photo.png".into());
            handle.api.call_with_file("users.setPhoto", &[], "image", &name, bytes).await.map_err(err)?;
        }
        None => {
            handle.api.call("users.deletePhoto", &[]).await.map_err(err)?;
        }
    }
    Ok(())
}

/// How loud a conversation is, per conversation, read from `all_notifications_prefs`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loudness {
    pub muted: bool,
    /// `everything`, `nothing`, or empty for the account's default.
    pub desktop: String,
}

/// The per-conversation preferences and the account's highlight words, out of `all_notifications_prefs` (a JSON string).
pub fn parse_notifications(raw: &str) -> (std::collections::HashMap<String, Loudness>, Vec<String>) {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let per = v["channels"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, c)| (id.clone(), Loudness { muted: c["muted"].as_bool().unwrap_or(false), desktop: c["desktop"].as_str().unwrap_or("").to_string() }))
        .collect();
    let words = v["global"]["global_keywords"].as_str().unwrap_or("").split(',').map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect();
    (per, words)
}

/// A conversation's preferences as moho's level.
pub fn level_of(l: Option<&Loudness>) -> crate::notify::NotifyLevel {
    use crate::notify::NotifyLevel;
    match l {
        Some(l) if l.muted && l.desktop == "nothing" => NotifyLevel::Mute,
        Some(l) if l.muted => NotifyLevel::Mentions,
        Some(l) if l.desktop == "nothing" => NotifyLevel::Mute,
        Some(l) if l.desktop == "everything" => NotifyLevel::All,
        Some(l) if l.desktop == "mention" => NotifyLevel::Mentions,
        _ => NotifyLevel::Default,
    }
}

/// What a level is written as: whether muted, and the desktop setting (`None` leaves it).
pub fn wire_of(level: crate::notify::NotifyLevel, global_desktop: &str) -> (bool, Option<String>) {
    use crate::notify::NotifyLevel;
    match level {
        NotifyLevel::All => (false, Some("everything".into())),
        NotifyLevel::Mentions | NotifyLevel::Direct => (true, None),
        NotifyLevel::Mute => (true, Some("nothing".into())),
        // The overrides off: the account's own default desktop setting, where it is one Slack takes per conversation.
        NotifyLevel::Default => (false, matches!(global_desktop, "everything" | "nothing").then(|| global_desktop.to_string())),
    }
}

/// Reads the account's notification preferences (at load, and when they change elsewhere).
pub async fn load_notifications(handle: &Handle) {
    let Ok(p) = handle.api.call("users.prefs.get", &[]).await else { return };
    apply_notifications(handle, p["prefs"]["all_notifications_prefs"].as_str().unwrap_or(""));
    let global = serde_json::from_str::<Value>(p["prefs"]["all_notifications_prefs"].as_str().unwrap_or("")).ok().and_then(|v| v["global"]["global_desktop"].as_str().map(str::to_string)).unwrap_or_default();
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).global_desktop = global;
}

/// Keeps the preferences Slack sent (the whole JSON string).
pub fn apply_notifications(handle: &Handle, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let (per, words) = parse_notifications(raw);
    let mut world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
    world.muted = per.iter().filter(|(_, l)| l.muted).map(|(id, _)| id.clone()).collect();
    world.loudness = per;
    world.keywords = words;
}

/// Sets a conversation's level on the account, so its phone and Slack's other apps keep it too.
pub async fn set_level(state: &AppState, handle: &Handle, buffer: &Buffer, level: crate::notify::NotifyLevel) -> Result<()> {
    let channel = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let global = handle.world.lock().unwrap_or_else(|e| e.into_inner()).global_desktop.clone();
    let (muted, desktop) = wire_of(level, &global);
    let set = |name: &'static str, value: String| {
        let channel = channel.clone();
        async move { handle.api.call("users.prefs.setNotifications", &[("name", name.to_string()), ("channel_id", channel), ("value", value), ("global", "false".into())]).await }
    };
    // The desktop setting first: writing it unmutes the conversation, so muted is said after it.
    if let Some(d) = desktop {
        set("desktop", d).await.map_err(err)?;
    }
    let last = set("muted", muted.to_string()).await.map_err(err)?;
    // The answer is the whole set of preferences as they now stand.
    if let Some(all) = last.get("all_notifications_prefs") {
        apply_notifications(handle, &all.to_string());
    }
    let c = handle.world.lock().unwrap_or_else(|e| e.into_inner()).conversations.get(&channel).cloned();
    if let Some(c) = c {
        events::register_conversation(state, handle, &c);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::NotifyLevel;

    #[test]
    fn do_not_disturb_is_a_snooze_or_the_schedule_now() {
        let d = Dnd::parse(&json!({ "dnd_enabled": true, "next_dnd_start_ts": 1000, "next_dnd_end_ts": 2000, "snooze_enabled": false }));
        assert_eq!(d.active(500), None);
        assert_eq!(d.active(950), Some(2000), "a clock a little behind Slack's still sees it begun");
        assert_eq!(d.active(1500), Some(2000));
        assert_eq!(d.active(2500), None);
        let s = Dnd::parse(&json!({ "dnd_enabled": false, "snooze_enabled": true, "snooze_endtime": 500 }));
        assert_eq!(s.active(400), Some(500));
        assert_eq!(s.active(600), None);
    }

    #[test]
    fn slacks_notification_preferences_are_read_and_written_as_moho_levels() {
        let (per, words) = parse_notifications(r#"{"channels":{"C1":{"muted":true},"C2":{"desktop":"everything","muted":false},"C3":{"desktop":"nothing"}},"global":{"global_keywords":"deploy, Moho ,","global_desktop":"everything"}}"#);
        assert_eq!(level_of(per.get("C1")), NotifyLevel::Mentions);
        assert_eq!(level_of(per.get("C2")), NotifyLevel::All);
        assert_eq!(level_of(per.get("C3")), NotifyLevel::Mute);
        assert_eq!(level_of(per.get("C9")), NotifyLevel::Default);
        assert_eq!(words, vec!["deploy", "moho"]);
        assert_eq!(wire_of(NotifyLevel::All, ""), (false, Some("everything".into())));
        assert_eq!(wire_of(NotifyLevel::Mentions, ""), (true, None));
        assert_eq!(wire_of(NotifyLevel::Mute, ""), (true, Some("nothing".into())));
        assert_eq!(wire_of(NotifyLevel::Default, "everything"), (false, Some("everything".into())));
        assert_eq!(wire_of(NotifyLevel::Default, "mention"), (false, None));
    }
}
