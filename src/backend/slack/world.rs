//! What the account can see: the workspace, its people, the conversations the account is in, its sidebar sections and
//! where it last read each one to.
//!
//! Kept as plain data read out of the JSON Slack answers, so that the questions that matter - what is this conversation
//! called, may this account write in it, is it unread - are functions of data, written down once and tested.
//!
//! Slack's four kinds of conversation: a public channel, a private channel (`is_private`), a direct message with one
//! person (`is_im`, named by them) and a group direct message (`is_mpim`, named by its people).

use serde_json::Value;
use std::collections::HashMap;

/// The workspace.
#[derive(Debug, Clone, Default)]
pub struct Team {
    pub id: String,
    pub name: String,
    pub domain: String,
    /// The workspace's icon (public, on Slack's image host), where it has one.
    pub icon: Option<String>,
    /// The organisation of an Enterprise Grid workspace.
    pub enterprise_id: String,
    pub enterprise_name: String,
    /// Slack's plan: `free`, `std`, `plus`, `enterprise`... A free workspace shows only the last 90 days.
    pub plan: String,
}

pub fn parse_team(v: &Value) -> Option<Team> {
    let icon = &v["icon"];
    let picture = ["image_132", "image_88", "image_68", "image_44"].iter().filter_map(|k| icon[*k].as_str()).find(|u| !u.is_empty());
    Some(Team {
        id: v["id"].as_str()?.to_string(),
        name: v["name"].as_str().unwrap_or("Slack").to_string(),
        domain: v["domain"].as_str().unwrap_or("").to_string(),
        icon: picture.filter(|_| !icon["image_default"].as_bool().unwrap_or(false)).map(str::to_string),
        enterprise_id: v["enterprise_id"].as_str().unwrap_or("").to_string(),
        enterprise_name: v["enterprise_name"].as_str().unwrap_or("").to_string(),
        plan: v["plan"].as_str().unwrap_or("").to_string(),
    })
}

#[derive(Debug, Clone, Default)]
pub struct User {
    pub id: String,
    /// The handle (`name`), which Slack keeps beside the names people choose.
    pub name: String,
    pub real_name: String,
    pub display_name: String,
    pub title: String,
    pub pronouns: String,
    pub tz: String,
    pub tz_label: String,
    pub email: String,
    pub phone: String,
    /// A picture's address (public, on Slack's image host).
    pub image: Option<String>,
    pub image_big: Option<String>,
    pub bot: bool,
    pub app_user: bool,
    pub deleted: bool,
    pub admin: bool,
    pub owner: bool,
    pub primary_owner: bool,
    /// A multi-channel guest.
    pub restricted: bool,
    /// A single-channel guest.
    pub ultra_restricted: bool,
    /// From another workspace (Slack Connect).
    pub team_id: String,
    pub status_text: String,
    pub status_emoji: String,
    pub status_expiration: i64,
    /// `active` or `away`, as last heard.
    pub presence: String,
}

impl User {
    /// What Slack calls somebody: the display name they chose, else their full name, else their handle.
    pub fn shown(&self) -> String {
        [&self.display_name, &self.real_name, &self.name].iter().map(|s| s.trim()).find(|s| !s.is_empty()).unwrap_or("someone").to_string()
    }
}

pub fn parse_user(v: &Value) -> Option<User> {
    let p = &v["profile"];
    let text = |x: &Value| x.as_str().unwrap_or("").to_string();
    let image = ["image_72", "image_48", "image_192", "image_32"].iter().filter_map(|k| p[*k].as_str()).find(|u| !u.is_empty()).map(str::to_string);
    let big = ["image_512", "image_192", "image_original"].iter().filter_map(|k| p[*k].as_str()).find(|u| !u.is_empty()).map(str::to_string);
    let real = if p["real_name"].as_str().is_some_and(|s| !s.is_empty()) { text(&p["real_name"]) } else { text(&v["real_name"]) };
    Some(User {
        id: v["id"].as_str()?.to_string(),
        name: text(&v["name"]),
        real_name: real,
        display_name: text(&p["display_name"]),
        title: text(&p["title"]),
        pronouns: text(&p["pronouns"]),
        tz: text(&v["tz"]),
        tz_label: text(&v["tz_label"]),
        email: text(&p["email"]),
        phone: text(&p["phone"]),
        image,
        image_big: big,
        bot: v["is_bot"].as_bool().unwrap_or(false) || v["id"].as_str() == Some("USLACKBOT"),
        app_user: v["is_app_user"].as_bool().unwrap_or(false),
        deleted: v["deleted"].as_bool().unwrap_or(false),
        admin: v["is_admin"].as_bool().unwrap_or(false),
        owner: v["is_owner"].as_bool().unwrap_or(false),
        primary_owner: v["is_primary_owner"].as_bool().unwrap_or(false),
        restricted: v["is_restricted"].as_bool().unwrap_or(false),
        ultra_restricted: v["is_ultra_restricted"].as_bool().unwrap_or(false),
        team_id: text(&v["team_id"]),
        status_text: text(&p["status_text"]),
        status_emoji: text(&p["status_emoji"]),
        status_expiration: p["status_expiration"].as_i64().unwrap_or(0),
        presence: text(&v["presence"]),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Public,
    Private,
    Im,
    Mpim,
}

#[derive(Debug, Clone, Default)]
pub struct Conversation {
    pub id: String,
    pub kind: Kind,
    /// The channel's name (`general`), or the group's (`mpdm-ann--bob--cy-1`).
    pub name: String,
    /// The other person in a direct message.
    pub user: String,
    pub topic: String,
    pub purpose: String,
    pub archived: bool,
    pub general: bool,
    /// Slack Connect: shared with another organisation's workspace.
    pub ext_shared: bool,
    pub pending_shared: bool,
    /// Whether huddles are turned off in it.
    pub no_huddles: bool,
    /// One of an Enterprise Grid organisation's, in more than one of its workspaces.
    pub org_shared: bool,
    pub read_only: bool,
    /// Who may post, where Slack has restricted it (`posting_restricted_to`): `ra` (everyone), `regular` (not guests),
    /// `admin`, `owner`, or user ids.
    pub posting_restricted: Option<Value>,
    /// Who may reply in its threads, said the same way.
    pub threads_restricted: Option<Value>,
    pub created: i64,
    /// The newest message's `ts`, as last heard.
    pub latest: String,
    /// The account's read position, as a `ts`.
    pub last_read: String,
    pub members: i64,
    /// When it last changed at Slack (milliseconds): an older description than the one kept is passed over.
    pub updated: i64,
}

impl Conversation {
    pub fn is_personal(&self) -> bool {
        matches!(self.kind, Kind::Im | Kind::Mpim)
    }
}

pub fn parse_conversation(v: &Value) -> Option<Conversation> {
    let kind = if v["is_im"].as_bool().unwrap_or(false) {
        Kind::Im
    } else if v["is_mpim"].as_bool().unwrap_or(false) {
        Kind::Mpim
    } else if v["is_private"].as_bool().unwrap_or(false) || v["is_group"].as_bool().unwrap_or(false) {
        Kind::Private
    } else {
        Kind::Public
    };
    let rule = |k: &str| [&v["properties"][k], &v[k]].into_iter().find(|r| r.is_object()).cloned();
    Some(Conversation {
        id: v["id"].as_str()?.to_string(),
        kind,
        name: v["name"].as_str().or(v["name_normalized"].as_str()).unwrap_or("").to_string(),
        user: v["user"].as_str().unwrap_or("").to_string(),
        topic: v["topic"]["value"].as_str().unwrap_or("").to_string(),
        purpose: v["purpose"]["value"].as_str().unwrap_or("").to_string(),
        archived: v["is_archived"].as_bool().unwrap_or(false) || v["is_user_deleted"].as_bool().unwrap_or(false),
        general: v["is_general"].as_bool().unwrap_or(false),
        ext_shared: v["is_ext_shared"].as_bool().unwrap_or(false),
        pending_shared: v["is_pending_ext_shared"].as_bool().unwrap_or(false),
        no_huddles: v["properties"]["huddles_restricted"].as_bool().unwrap_or(false),
        org_shared: v["is_org_shared"].as_bool().unwrap_or(false),
        read_only: v["is_read_only"].as_bool().unwrap_or(false),
        posting_restricted: rule("posting_restricted_to"),
        threads_restricted: rule("threads_restricted_to"),
        created: v["created"].as_i64().unwrap_or(0),
        latest: real_ts(v["latest"]["ts"].as_str().or(v["latest"].as_str())),
        last_read: real_ts(v["last_read"].as_str()),
        members: v["num_members"].as_i64().unwrap_or(0),
        updated: v["updated"].as_i64().unwrap_or(0),
    })
}

/// One of the person's sidebar sections: a heading and the conversations under it, in their order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Section {
    pub id: String,
    /// `standard` (the person's own), `channels`, `direct_messages`, `stars`, `slack_connect`, `recent_apps`...
    pub kind: String,
    pub name: String,
    pub channels: Vec<String>,
}

pub fn parse_sections(v: &Value) -> Vec<Section> {
    let mut list: Vec<(String, Section)> = v["channel_sections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| !s["is_redacted"].as_bool().unwrap_or(false))
        .map(|s| {
            let kind = s["type"].as_str().unwrap_or("standard").to_string();
            let name = s["name"].as_str().filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| match kind.as_str() {
                "stars" => "Starred".to_string(),
                "channels" => "Channels".to_string(),
                "direct_messages" => "Direct messages".to_string(),
                "slack_connect" => "External connections".to_string(),
                "recent_apps" => "Apps".to_string(),
                _ => "Section".to_string(),
            });
            let channels = s["channel_ids_page"]["channel_ids"].as_array().map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
            (s["next_channel_section_id"].as_str().unwrap_or("").to_string(), Section { id: s["channel_section_id"].as_str().unwrap_or("").to_string(), kind, name, channels })
        })
        .collect();
    // Slack keeps the order as a chain: each section names the one after it. The head is the one nobody names.
    let named: std::collections::HashSet<String> = list.iter().map(|(next, _)| next.clone()).filter(|n| !n.is_empty()).collect();
    let mut ordered = Vec::new();
    let mut at = list.iter().position(|(_, s)| !named.contains(&s.id));
    while let Some(i) = at {
        let (next, section) = list.remove(i);
        ordered.push(section);
        at = list.iter().position(|(_, s)| s.id == next);
    }
    ordered.extend(list.into_iter().map(|(_, s)| s));
    ordered
}

/// What the account's other apps say is unread of a conversation (`client.counts`).
#[derive(Debug, Clone, Default)]
pub struct Count {
    pub has_unreads: bool,
    pub mentions: i64,
    pub last_read: String,
    /// The newest message that counts as unread.
    pub latest: String,
    /// When anything was last said there: what does not make it unread (a huddle's message, a join) moves this alone.
    pub updated: String,
}

pub fn parse_counts(v: &Value) -> HashMap<String, Count> {
    let mut out = HashMap::new();
    for key in ["channels", "mpims", "ims"] {
        for c in v[key].as_array().into_iter().flatten() {
            let Some(id) = c["id"].as_str() else { continue };
            out.insert(
                id.to_string(),
                Count {
                    has_unreads: c["has_unreads"].as_bool().unwrap_or(false),
                    mentions: c["mention_count"].as_i64().unwrap_or(0),
                    last_read: real_ts(c["last_read"].as_str()),
                    latest: real_ts(c["latest"].as_str()),
                    updated: real_ts(c["updated"].as_str()),
                },
            );
        }
    }
    out
}

/// A `ts` that says something: Slack writes "none yet" as `0000000000.000000`.
fn real_ts(ts: Option<&str>) -> String {
    ts.filter(|t| !t.trim_start_matches(['0', '.']).is_empty()).unwrap_or("").to_string()
}

/// A user group (`@designers`), which a message can name as `<!subteam^S...>`.
#[derive(Debug, Clone, Default)]
pub struct UserGroup {
    pub id: String,
    pub handle: String,
    pub users: Vec<String>,
}

#[derive(Default)]
pub struct World {
    pub own_id: String,
    /// The person set themselves away, rather than Slack finding them quiet: the only "away" that is their choice.
    pub manual_away: bool,
    /// The conversations opened on this connection, whose newest page has been read.
    pub opened: std::collections::HashSet<String>,
    pub team: Team,
    pub users: HashMap<String, User>,
    pub conversations: HashMap<String, Conversation>,
    pub sections: Vec<Section>,
    pub counts: HashMap<String, Count>,
    /// The workspace's own emoji: a name to its picture's address, or `alias:<other name>`.
    pub emoji: HashMap<String, String>,
    pub groups: HashMap<String, UserGroup>,
    /// Conversations the account muted (its `muted_channels` preference).
    pub muted: std::collections::HashSet<String>,
    /// Do not disturb, by person (the account's own among them).
    pub dnd: HashMap<String, super::own::Dnd>,
    /// How loud each conversation is, as the account's notification preferences say.
    pub loudness: HashMap<String, super::own::Loudness>,
    /// The account's own default desktop notification (`everything`, `mention`, `nothing`).
    pub global_desktop: String,
    /// The workspace's own profile fields by their name (`title`, `pronouns`...): the field's id.
    pub profile_fields: HashMap<String, String>,
    /// Words the account asked to hear about (lowercase).
    pub keywords: Vec<String>,
    /// The messages the account saved for later, by `ts`.
    pub saved: std::collections::HashSet<String>,
    /// What the workspace's plan lets it do.
    pub features: super::features::Features,
    /// Conversations asked again, since connecting, whether the free plan still hides their older messages.
    pub limit_asked: std::collections::HashSet<String>,
    /// Invitations from other organisations, waiting for an answer.
    pub invites: Vec<super::shared::Invite>,
    /// Unsent words the account left in a conversation's box, or a thread's: by channel and thread.
    pub drafts: HashMap<(String, String), super::drafts::Draft>,
    /// Replies under each thread's first message, and the newest one counted.
    pub replies: HashMap<String, (i64, String)>,
}

impl World {
    /// What somebody is called here.
    pub fn name_of(&self, user: &str) -> String {
        match self.users.get(user) {
            Some(u) => u.shown(),
            None if user.is_empty() => "someone".to_string(),
            None => user.to_string(),
        }
    }

    /// The account itself.
    pub fn me(&self) -> Option<&User> {
        self.users.get(&self.own_id)
    }

    /// A conversation's title: a channel's name, the other person's, a group's people.
    pub fn title_of(&self, c: &Conversation) -> String {
        match c.kind {
            Kind::Public | Kind::Private => c.name.clone(),
            Kind::Im => {
                if c.user == self.own_id {
                    format!("{} (you)", self.name_of(&c.user))
                } else {
                    self.name_of(&c.user)
                }
            }
            Kind::Mpim => mpim_title(&c.name, |handle| self.users.values().find(|u| u.name == handle).map(|u| u.shown())),
        }
    }

    /// Whether the account may not write in a conversation, and why.
    pub fn read_only(&self, c: &Conversation) -> Option<&'static str> {
        if c.archived {
            return Some(if c.kind == Kind::Im { "This person's account is deactivated" } else { "This channel is archived" });
        }
        if c.kind == Kind::Im && self.users.get(&c.user).is_some_and(|u| u.deleted) {
            return Some("This person's account is deactivated");
        }
        if !self.allowed(c.posting_restricted.as_ref()) {
            // The window reads these words: a thread's box stays open under the second.
            return Some(if self.allowed(c.threads_restricted.as_ref()) && c.threads_restricted.is_some() { "Only some people can post here, but you can reply in threads" } else { "Only some people can post in this channel" });
        }
        if c.read_only && !self.me().is_some_and(|u| u.admin || u.owner || u.primary_owner) {
            return Some("This channel is read-only");
        }
        None
    }

    /// The same of a reply in one of its threads.
    pub fn read_only_thread(&self, c: &Conversation) -> Option<&'static str> {
        match self.read_only(c) {
            Some(_) if !c.archived && !c.is_personal() && c.threads_restricted.is_some() && self.allowed(c.threads_restricted.as_ref()) => None,
            None if !self.allowed(c.threads_restricted.as_ref()) => Some("Only some people can reply in this channel's threads"),
            other => other,
        }
    }

    /// Whether one of Slack's rules takes in the account; none takes in everybody.
    fn allowed(&self, rule: Option<&Value>) -> bool {
        let Some(r) = rule else { return true };
        let me = self.me();
        let admin = me.is_some_and(|u| u.admin || u.owner || u.primary_owner);
        let guest = me.is_some_and(|u| u.restricted || u.ultra_restricted);
        let list = |k: &str| r[k].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>();
        let (kinds, users) = (list("type"), list("user"));
        kinds.is_empty() && users.is_empty()
            || users.contains(&self.own_id.as_str())
            || kinds.iter().any(|k| match *k {
                "ra" => true,
                "regular" => !guest,
                "owner" => me.is_some_and(|u| u.owner || u.primary_owner),
                _ => admin,
            })
    }

    /// Where a conversation is filed in the sidebar: its section's heading and its place in the sidebar.
    pub fn filed(&self, id: &str) -> Option<(String, i64)> {
        for (i, s) in self.sections.iter().enumerate() {
            if let Some(j) = s.channels.iter().position(|c| c == id) {
                return Some((s.name.clone(), (i as i64) * 10_000 + j as i64));
            }
        }
        None
    }
}

/// A group direct message's title from its name, `mpdm-ann--bob--cy-1`: each handle as the person is called.
pub fn mpim_title(name: &str, call: impl Fn(&str) -> Option<String>) -> String {
    let inner = name.strip_prefix("mpdm-").unwrap_or(name);
    let inner = match inner.rsplit_once('-') {
        Some((head, tail)) if tail.chars().all(|c| c.is_ascii_digit()) => head,
        _ => inner,
    };
    inner.split("--").filter(|h| !h.is_empty()).map(|h| call(h).unwrap_or_else(|| h.to_string())).collect::<Vec<_>>().join(", ")
}

/// Slack's `ts` (`1700000000.123456`) as whole seconds.
pub fn ts_seconds(ts: &str) -> Option<i64> {
    ts.split('.').next()?.parse().ok()
}

/// A `ts` as the two numbers it is (seconds, microseconds), to order by.
pub fn ts_key(t: &str) -> (i64, i64) {
    let (s, f) = t.split_once('.').unwrap_or((t, "0"));
    (s.parse().unwrap_or(0), format!("{f:0<6}").get(..6).unwrap_or("0").parse().unwrap_or(0))
}

/// Whether one `ts` is after another: compared as the numbers they are.
pub fn ts_after(a: &str, b: &str) -> bool {
    ts_key(a) > ts_key(b)
}

/// Whether text is one of Slack's ids (`U`, `W`, `C`, `G`, `D`, `T`, `E`, `S`, `B`, `F` and capitals and digits).
pub fn is_slack_id(text: &str) -> bool {
    text.len() >= 8 && text.len() <= 14 && text.starts_with(|c: char| "UWCGDTESBFA".contains(c)) && text.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn somebody_is_called_by_their_display_name_then_full_name_then_handle() {
        let u = parse_user(&json!({ "id": "U1", "name": "ann", "profile": { "real_name": "Ann Lee", "display_name": "" } })).unwrap();
        assert_eq!(u.shown(), "Ann Lee");
        let u = parse_user(&json!({ "id": "U1", "name": "ann", "profile": { "real_name": "Ann Lee", "display_name": "annie" } })).unwrap();
        assert_eq!(u.shown(), "annie");
        let u = parse_user(&json!({ "id": "U1", "name": "ann", "profile": {} })).unwrap();
        assert_eq!(u.shown(), "ann");
    }

    #[test]
    fn the_four_kinds_of_conversation_are_told_apart() {
        assert_eq!(parse_conversation(&json!({ "id": "C1", "is_channel": true })).unwrap().kind, Kind::Public);
        assert_eq!(parse_conversation(&json!({ "id": "C2", "is_private": true })).unwrap().kind, Kind::Private);
        assert_eq!(parse_conversation(&json!({ "id": "D1", "is_im": true, "user": "U2" })).unwrap().kind, Kind::Im);
        assert_eq!(parse_conversation(&json!({ "id": "G1", "is_mpim": true, "is_private": true })).unwrap().kind, Kind::Mpim);
    }

    #[test]
    fn a_group_message_is_named_by_its_people() {
        let names = |h: &str| (h == "ann").then(|| "Ann Lee".to_string());
        assert_eq!(mpim_title("mpdm-ann--bob--cy-1", names), "Ann Lee, bob, cy");
        assert_eq!(mpim_title("mpdm-ann--bob", |_| None), "ann, bob");
    }

    #[test]
    fn an_archived_or_restricted_channel_says_why_it_cannot_be_written_in() {
        let mut w = World { own_id: "U1".into(), ..Default::default() };
        w.users.insert("U1".into(), User { id: "U1".into(), ..Default::default() });
        let c = parse_conversation(&json!({ "id": "C1", "is_archived": true })).unwrap();
        assert_eq!(w.read_only(&c), Some("This channel is archived"));
        let c = parse_conversation(&json!({ "id": "C1", "is_read_only": true })).unwrap();
        assert_eq!(w.read_only(&c), Some("This channel is read-only"));
        let c = parse_conversation(&json!({ "id": "C1", "posting_restricted_to": { "type": ["admin"], "user": [] } })).unwrap();
        assert!(w.read_only(&c).is_some());
        w.users.get_mut("U1").unwrap().admin = true;
        assert!(w.read_only(&c).is_none(), "an admin may post in an admins-only channel");
        let c = parse_conversation(&json!({ "id": "C1" })).unwrap();
        assert!(w.read_only(&c).is_none());
        // As Slack says it of a channel: its properties, and everybody again once it is opened up.
        w.users.get_mut("U1").unwrap().admin = false;
        let c = parse_conversation(&json!({ "id": "C1", "properties": { "posting_restricted_to": { "type": ["admin"] }, "threads_restricted_to": { "type": ["ra"] } } })).unwrap();
        assert!(w.read_only(&c).unwrap().contains("reply in threads") && w.read_only_thread(&c).is_none());
        let c = parse_conversation(&json!({ "id": "C1", "properties": { "posting_restricted_to": { "type": ["admin"] }, "threads_restricted_to": { "type": ["admin"] } } })).unwrap();
        assert!(w.read_only(&c).is_some() && w.read_only_thread(&c).is_some());
        let c = parse_conversation(&json!({ "id": "C1", "properties": { "posting_restricted_to": { "type": ["ra"] }, "threads_restricted_to": { "type": ["ra"] } } })).unwrap();
        assert!(w.read_only(&c).is_none() && w.read_only_thread(&c).is_none());
        w.users.get_mut("U1").unwrap().restricted = true;
        let c = parse_conversation(&json!({ "id": "C1", "properties": { "posting_restricted_to": { "type": ["regular"] } } })).unwrap();
        assert!(w.read_only(&c).is_some(), "a guest is not everybody but guests");
    }

    #[test]
    fn sections_are_in_the_order_their_chain_says() {
        let v = json!({ "channel_sections": [
            { "channel_section_id": "s2", "type": "channels", "name": "", "next_channel_section_id": "s3", "channel_ids_page": { "channel_ids": ["C1"] } },
            { "channel_section_id": "s1", "type": "standard", "name": "Projects", "next_channel_section_id": "s2", "channel_ids_page": { "channel_ids": ["C2", "C3"] } },
            { "channel_section_id": "s3", "type": "direct_messages", "name": "", "next_channel_section_id": null, "channel_ids_page": { "channel_ids": [] } }
        ] });
        let s = parse_sections(&v);
        assert_eq!(s.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["Projects", "Channels", "Direct messages"]);
        let w = World { sections: s, ..Default::default() };
        assert_eq!(w.filed("C3"), Some(("Projects".to_string(), 1)));
        assert_eq!(w.filed("C1"), Some(("Channels".to_string(), 10_000)));
        assert_eq!(w.filed("C9"), None);
    }

    #[test]
    fn timestamps_compare_as_numbers() {
        assert!(ts_after("1700000001.000100", "1700000000.999999"));
        assert!(ts_after("1700000000.000200", "1700000000.000100"));
        assert!(!ts_after("1700000000.000100", "1700000000.000100"));
        assert!(ts_after("1700000000.1", "1700000000.000100"), "a short fraction is read as the digits it has");
        assert_eq!(ts_seconds("1700000000.123456"), Some(1700000000));
    }

    #[test]
    fn slack_ids_are_recognised() {
        assert!(is_slack_id("U012AB3CD"));
        assert!(is_slack_id("C024BE91L"));
        assert!(!is_slack_id("general"));
        assert!(!is_slack_id("u012ab3cd"));
    }

    #[test]
    fn a_counts_answer_says_what_is_unread() {
        let c = parse_counts(&json!({ "channels": [{ "id": "C1", "has_unreads": true, "mention_count": 2, "latest": "0000000000.000000", "last_read": "1796216198.460789" }], "ims": [{ "id": "D1", "has_unreads": false }] }));
        assert_eq!((c["C1"].latest.as_str(), c["C1"].last_read.as_str()), ("", "1796216198.460789"), "Slack's zero is no time at all");
        assert!(c["C1"].has_unreads && c["C1"].mentions == 2);
        assert!(!c["D1"].has_unreads);
    }
}
