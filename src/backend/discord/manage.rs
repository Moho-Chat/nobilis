//! Managing a Discord server: overview (name, description, picture), channels and categories (create, edit, delete,
//! slowmode, order, channel permission overwrites), roles (create, edit, delete, order, permissions), bans (list,
//! unban), invites (list, revoke), and the audit log (read).
//!
//! Wire formats and permission rules are built to spec from `discord-userdoccers` (`docs.discord.food`):
//! - `pages/topics/permissions.mdx` (bitwise flags 0..53, role hierarchy, permission overwrites)
//! - `pages/resources/guild.mdx` (`GET`/`PATCH /guilds/{id}`, `GET`/`POST`/`PATCH`/`DELETE /guilds/{id}/roles`,
//!   `GET`/`DELETE /guilds/{id}/bans` with required `limit` for user accounts)
//! - `pages/resources/channel.mdx` (`GET`/`POST`/`PATCH /guilds/{id}/channels`, `PATCH`/`DELETE /channels/{id}`,
//!   `PUT`/`DELETE /channels/{id}/permissions/{overwrite}`)
//! - `pages/resources/invite.mdx` (`GET /guilds/{id}/invites`, `DELETE /invites/{code}`)
//! - `pages/resources/audit-log.mdx` (`GET /guilds/{id}/audit-logs`, action types 1..213)
//! - `pages/topics/captcha-handling.mdx` and `pages/authentication.mdx` (captcha `captcha_key` and MFA `60003`/`mfa`)
//!
//! Safety rules (see `discord-account-safety.md`):
//! - Every write action is a single user-initiated HTTP request (`send_write_once`), never automatic and never retried
//!   after any refusal (400/401/403/429/5xx).
//! - Captcha and two-factor (MFA) challenges stop immediately and answer with a structured `{ ok: false, blocked,
//!   message, url }` payload so the window can show a plain message and a button to discord.com without retrying or
//!   halting the account's token.
//! - Local permission and role-position checks refuse actions the account is not allowed to take before sending a
//!   doomed request to Discord.
//! - Permissions cross to the window by name, never as raw masks: JavaScript bitwise ops stop at 32 bits and Discord's
//!   permission bits reach 53. Unknown/future bits and bits outside the account's own permissions are preserved on save.

use super::history::snowflake_secs;
use super::http::{challenge_message, classify_challenge, discord_error_text, send_read_once, send_write_once, Challenge};
use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

/// Active Discord permission flags: `(key, bit, label, group, applies_to_channel_overwrites)`.
/// From `discord-userdoccers/pages/topics/permissions.mdx` (bits 0..53; deprecated bit 47 `USE_CLYDE_AI` omitted).
pub const PERMISSIONS: &[(&str, u32, &str, &str, bool)] = &[
    // Server
    ("ADMINISTRATOR", 3, "Administrator (every permission, everywhere)", "Server", false),
    ("MANAGE_GUILD", 5, "Manage the server", "Server", false),
    ("MANAGE_CHANNELS", 4, "Manage channels", "Server", true),
    ("MANAGE_ROLES", 28, "Manage roles and channel permissions", "Server", true),
    ("VIEW_AUDIT_LOG", 7, "View the audit log", "Server", false),
    ("MANAGE_WEBHOOKS", 29, "Manage webhooks", "Server", true),
    ("MANAGE_EXPRESSIONS", 30, "Manage emoji, stickers and sounds", "Server", false),
    ("CREATE_EXPRESSIONS", 43, "Add emoji, stickers and sounds", "Server", false),
    ("MANAGE_EVENTS", 33, "Manage events", "Server", true),
    ("CREATE_EVENTS", 44, "Create events", "Server", false),
    ("VIEW_GUILD_INSIGHTS", 19, "View server insights", "Server", false),
    ("VIEW_CREATOR_MONETIZATION_ANALYTICS", 41, "View creator monetization insights", "Server", false),
    // Members
    ("KICK_MEMBERS", 1, "Kick members", "Members", false),
    ("BAN_MEMBERS", 2, "Ban members", "Members", false),
    ("MODERATE_MEMBERS", 40, "Time members out", "Members", false),
    ("CHANGE_NICKNAME", 26, "Change own nickname", "Members", false),
    ("MANAGE_NICKNAMES", 27, "Change others' nicknames", "Members", false),
    // Text
    ("CREATE_INSTANT_INVITE", 0, "Make invites", "Text", true),
    ("VIEW_CHANNEL", 10, "See the channel", "Text", true),
    ("READ_MESSAGE_HISTORY", 16, "Read earlier messages", "Text", true),
    ("SEND_MESSAGES", 11, "Send messages", "Text", true),
    ("SEND_MESSAGES_IN_THREADS", 38, "Send messages in threads", "Text", true),
    ("CREATE_PUBLIC_THREADS", 35, "Start public threads", "Text", true),
    ("CREATE_PRIVATE_THREADS", 36, "Start private threads", "Text", true),
    ("MANAGE_THREADS", 34, "Manage threads", "Text", true),
    ("MANAGE_MESSAGES", 13, "Delete others' messages", "Text", true),
    ("PIN_MESSAGES", 51, "Pin messages", "Text", true),
    ("EMBED_LINKS", 14, "Send links that unfurl", "Text", true),
    ("ATTACH_FILES", 15, "Attach files", "Text", true),
    ("ADD_REACTIONS", 6, "React", "Text", true),
    ("USE_EXTERNAL_EMOJIS", 18, "Use emoji from elsewhere", "Text", true),
    ("USE_EXTERNAL_STICKERS", 37, "Use stickers from elsewhere", "Text", true),
    ("MENTION_EVERYONE", 17, "Mention everyone", "Text", true),
    ("SEND_TTS_MESSAGES", 12, "Send spoken messages", "Text", true),
    ("SEND_VOICE_MESSAGES", 46, "Send voice messages", "Text", true),
    ("SEND_POLLS", 49, "Send polls", "Text", true),
    ("USE_APPLICATION_COMMANDS", 31, "Use slash commands", "Text", true),
    ("USE_EXTERNAL_APPS", 50, "Use external apps", "Text", true),
    ("BYPASS_SLOWMODE", 52, "Ignore slowmode", "Text", true),
    ("MANAGE_OFFICIAL_MESSAGES", 53, "Manage official messages", "Text", true),
    // Voice
    ("CONNECT", 20, "Join calls", "Voice", true),
    ("SPEAK", 21, "Speak", "Voice", true),
    ("STREAM", 9, "Use a camera or share a screen", "Voice", true),
    ("USE_VAD", 25, "Speak without push-to-talk", "Voice", true),
    ("PRIORITY_SPEAKER", 8, "Priority speaker", "Voice", true),
    ("USE_SOUNDBOARD", 42, "Use soundboard", "Voice", true),
    ("USE_EXTERNAL_SOUNDS", 45, "Use external sounds", "Voice", true),
    ("USE_EMBEDDED_ACTIVITIES", 39, "Use activities", "Voice", true),
    ("SET_VOICE_CHANNEL_STATUS", 48, "Set voice channel status", "Voice", true),
    ("REQUEST_TO_SPEAK", 32, "Request to speak on stage", "Voice", true),
    ("MUTE_MEMBERS", 22, "Mute others in a call", "Voice", true),
    ("DEAFEN_MEMBERS", 23, "Deafen others in a call", "Voice", true),
    ("MOVE_MEMBERS", 24, "Move others between calls", "Voice", true),
];

pub fn names_of(bits: u64) -> Vec<&'static str> {
    PERMISSIONS.iter().filter(|(_, bit, ..)| bits & (1u64 << bit) != 0).map(|(name, ..)| *name).collect()
}

/// The bits the names stand for; an unknown name is refused rather than silently dropped.
pub fn bits_of(names: &[String]) -> Result<u64> {
    let mut bits = 0u64;
    for name in names {
        let (_, bit, ..) = PERMISSIONS.iter().find(|(n, ..)| n == name).ok_or_else(|| anyhow!("{name} is not a permission Discord has"))?;
        bits |= 1u64 << bit;
    }
    Ok(bits)
}

/// Bits not named in `PERMISSIONS` (newer or retired Discord permissions): preserved when saving so editing one
/// permission never quietly strips an unknown one.
pub fn unnamed(bits: u64) -> u64 {
    bits & !PERMISSIONS.iter().fold(0u64, |all, (_, bit, ..)| all | (1u64 << bit))
}

/// A colour typed in the window (`#rrggbb`) as Discord's 24-bit integer; empty is `0` (no colour).
pub fn colour_number(text: &str) -> Option<u32> {
    let hex = text.trim().trim_start_matches('#');
    if hex.is_empty() {
        return Some(0);
    }
    (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok()).flatten()
}

fn colour_of(n: u64) -> Option<String> {
    (n != 0 && n <= 0xffffff).then(|| format!("#{n:06x}"))
}

fn is_snowflake(s: &str) -> bool {
    !s.is_empty() && s.len() <= 22 && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_invite_code(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn names_in(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_string)).collect()
}

/// Cached snapshot from the last `overview` per `(account_id, guild_id)` so writes can preserve unnamed permission
/// bits, check role positions and channel types, and resolve audit-log names without issuing extra GETs before writes.
#[derive(Clone, Default)]
struct GuildSnapshot {
    owner_id: String,
    roles: Vec<Value>,
    channels: Vec<Value>,
    own_roles: Vec<String>,
}

const MAX_SNAPSHOTS: usize = 64;
static SNAPSHOTS: Mutex<Option<HashMap<(String, String), GuildSnapshot>>> = Mutex::new(None);

fn remember_snapshot(account_id: &str, guild_id: &str, snap: GuildSnapshot) {
    let mut guard = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if !map.contains_key(&(account_id.to_string(), guild_id.to_string())) && map.len() >= MAX_SNAPSHOTS {
        if let Some(first) = map.keys().next().cloned() {
            map.remove(&first);
        }
    }
    map.insert((account_id.to_string(), guild_id.to_string()), snap);
}

fn get_snapshot(ctx: &ManageCtx<'_>) -> GuildSnapshot {
    let key = (ctx.account_id.to_string(), ctx.guild_id.to_string());
    if let Some(snap) = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key).cloned()) {
        return snap;
    }
    // Fall back to what the gateway already populated in Runtime if overview has not run yet.
    let owner_id = ctx.runtime.discord_guild_owner(ctx.guild_id).unwrap_or_default();
    let roles = ctx.runtime.discord_guild_roles(ctx.guild_id);
    let own_roles = ctx.runtime.discord_member(ctx.guild_id, ctx.user_id).map(|m| member_role_ids(Some(&m))).unwrap_or_default();
    GuildSnapshot { owner_id, roles, channels: Vec::new(), own_roles }
}

/// Effective guild-wide standing of this account, derived from the guild's owner, roles, and own membership.
struct Standing {
    is_owner: bool,
    is_admin: bool,
    base_perms: u64,
    own_top: Option<(i64, std::cmp::Reverse<u64>)>,
}

impl Standing {
    fn of(guild_id: &str, user_id: &str, snap: &GuildSnapshot) -> Self {
        let is_owner = snap.owner_id == user_id;
        let mut base = 0u64;
        for role in &snap.roles {
            let id = role["id"].as_str().unwrap_or("");
            if id == guild_id || snap.own_roles.iter().any(|r| r == id) {
                base |= parse_perm(&role["permissions"]);
            }
        }
        let is_admin = is_owner || (base & PERM_ADMINISTRATOR != 0);
        let base_perms = if is_admin { u64::MAX } else { base };
        let own_top = highest_role_rank(guild_id, &snap.roles, &snap.own_roles);
        Standing { is_owner, is_admin, base_perms, own_top }
    }

    fn has(&self, bit: u64) -> bool {
        self.is_admin || (self.base_perms & bit != 0)
    }

    fn can_edit_role(&self, guild_id: &str, role: &Value) -> bool {
        if !self.has(PERM_MANAGE_ROLES) {
            return false;
        }
        if role["id"].as_str() == Some(guild_id) {
            return self.is_owner || self.own_top.is_some();
        }
        outranks_role(self.is_owner, self.own_top, role)
    }

    fn can_delete_role(&self, guild_id: &str, role: &Value) -> bool {
        role["id"].as_str() != Some(guild_id)
            && !role["managed"].as_bool().unwrap_or(false)
            && self.can_edit_role(guild_id, role)
    }
}

/// Computes the new permission bitfield to save, preserving unnamed bits and refusing changes to permissions the
/// account itself does not hold (unless owner or administrator).
fn merge_permission_bits(standing: &Standing, existing: u64, wanted: &[String]) -> Result<u64> {
    let requested = bits_of(wanted)?;
    if standing.is_admin {
        return Ok(requested | unnamed(existing));
    }
    let named_existing = existing & !unnamed(existing);
    let added = requested & !named_existing;
    let removed = named_existing & !requested;
    let disallowed = (added | removed) & !standing.base_perms;
    if disallowed != 0 {
        bail!("You can only change permissions that you hold yourself");
    }
    // Keep unnamed bits and any existing named bits outside `base_perms` untouched.
    Ok((requested & standing.base_perms) | (named_existing & !standing.base_perms) | unnamed(existing))
}

fn blocked_json(guild_id: &str, ch: Challenge, doing: &str) -> Value {
    let url = if is_snowflake(guild_id) {
        format!("https://discord.com/channels/{guild_id}")
    } else {
        "https://discord.com/channels/@me".to_string()
    };
    json!({
        "ok": false,
        "blocked": match ch {
            Challenge::Captcha => "captcha",
            Challenge::Mfa => "mfa",
        },
        "message": challenge_message(ch, doing),
        "url": url,
    })
}

enum ApiReply {
    Ok(Value),
    Blocked(Value),
}

fn parse_reply(guild_id: &str, status: reqwest::StatusCode, body: &str, doing: &str) -> Result<ApiReply> {
    if status.is_success() {
        let value = if body.trim().is_empty() { Value::Null } else { serde_json::from_str(body).unwrap_or(Value::Null) };
        return Ok(ApiReply::Ok(value));
    }
    if let Some(ch) = classify_challenge(status, body) {
        return Ok(ApiReply::Blocked(blocked_json(guild_id, ch, doing)));
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let msg = parsed["message"].as_str().filter(|m| !m.is_empty()).unwrap_or("Discord asked to slow down. Wait a moment and try again.");
        bail!("{msg}");
    }
    bail!("{}", discord_error_text(status, body, doing))
}

pub(crate) struct ManageCtx<'a> {
    pub account_id: &'a str,
    pub user_id: &'a str,
    pub token: &'a str,
    pub guild_id: &'a str,
    pub base: &'a str,
    pub client: reqwest::Client,
    pub runtime: &'a crate::runtime::Runtime,
}

impl<'a> ManageCtx<'a> {
    async fn get(&self, path: &str, doing: &str) -> Result<ApiReply> {
        let url = format!("{}{path}", self.base);
        let (status, body) = send_read_once(self.client.get(url).header("Authorization", self.token)).await?;
        parse_reply(self.guild_id, status, &body, doing)
    }

    async fn write(&self, method: reqwest::Method, path: &str, payload: Option<&Value>, doing: &str) -> Result<ApiReply> {
        let url = format!("{}{path}", self.base);
        let mut req = self.client.request(method, url).header("Authorization", self.token);
        if let Some(body) = payload {
            req = req.json(body);
        }
        let (status, body) = send_write_once(req).await?;
        parse_reply(self.guild_id, status, &body, doing)
    }
}

fn overwrite_lists(c: &Value, everyone: &str) -> (Vec<Value>, Value) {
    let mut roles = Vec::new();
    let mut default = json!({ "allow": [], "deny": [] });
    for o in c["permission_overwrites"].as_array().into_iter().flatten() {
        let (allow, deny) = (names_of(parse_perm(&o["allow"])), names_of(parse_perm(&o["deny"])));
        match (o["id"].as_str(), o["type"].as_i64()) {
            (Some(id), Some(0)) if id == everyone => default = json!({ "allow": allow, "deny": deny }),
            (Some(id), Some(0)) => roles.push(json!({ "roleId": id, "allow": allow, "deny": deny })),
            _ => {}
        }
    }
    (roles, default)
}

fn is_voice_type(t: i64) -> bool {
    matches!(t, 2 | 13)
}

fn is_listed_channel_type(t: i64) -> bool {
    matches!(t, 0 | 2 | 5 | 13 | 15 | 16)
}

/// Everything the settings window shows about the Discord server a conversation belongs to.
async fn overview(ctx: &ManageCtx<'_>) -> Result<Value> {
    let g_path = format!("/guilds/{}", ctx.guild_id);
    let c_path = format!("/guilds/{}/channels", ctx.guild_id);
    let r_path = format!("/guilds/{}/roles", ctx.guild_id);

    let (fresh, channels, roles) = tokio::join!(
        ctx.get(&g_path, "reading server settings"),
        ctx.get(&c_path, "reading server channels"),
        ctx.get(&r_path, "reading server roles"),
    );
    let fresh = match fresh? {
        ApiReply::Ok(v) => v,
        ApiReply::Blocked(b) => return Ok(b),
    };
    let channels_val = match channels? {
        ApiReply::Ok(v) => v,
        ApiReply::Blocked(b) => return Ok(b),
    };
    let roles_val = match roles? {
        ApiReply::Ok(v) => v,
        ApiReply::Blocked(b) => return Ok(b),
    };

    let own_roles = match ctx.runtime.discord_member(ctx.guild_id, ctx.user_id) {
        Some(m) => member_role_ids(Some(&m)),
        None => {
            let m_path = format!("/users/@me/guilds/{}/member", ctx.guild_id);
            match ctx.get(&m_path, "reading your roles in this server").await? {
                ApiReply::Ok(m) => {
                    ctx.runtime.remember_discord_member(ctx.guild_id, ctx.user_id, &m);
                    member_role_ids(Some(&m))
                }
                ApiReply::Blocked(b) => return Ok(b),
            }
        }
    };

    let owner_id = fresh["owner_id"].as_str().unwrap_or("").to_string();
    let roles_raw: Vec<Value> = roles_val.as_array().cloned().unwrap_or_default();
    let channels_raw: Vec<Value> = channels_val.as_array().cloned().unwrap_or_default();

    if !owner_id.is_empty() {
        ctx.runtime.set_discord_guild_owner(ctx.guild_id, &owner_id);
    }
    if !roles_raw.is_empty() {
        ctx.runtime.set_discord_guild_roles(ctx.guild_id, roles_raw.clone());
    }

    let snap = GuildSnapshot {
        owner_id: owner_id.clone(),
        roles: roles_raw.clone(),
        channels: channels_raw.clone(),
        own_roles: own_roles.clone(),
    };
    remember_snapshot(ctx.account_id, ctx.guild_id, snap.clone());

    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    let can_server = standing.has(PERM_MANAGE_GUILD);
    let can_channels = standing.has(PERM_MANAGE_CHANNELS);
    let can_roles = standing.has(PERM_MANAGE_ROLES);
    let can_bans = standing.has(PERM_BAN_MEMBERS);
    let can_audit = standing.has(PERM_VIEW_AUDIT_LOG);
    let can_invites = can_server || can_audit;
    let can_revoke_invites = can_server || can_channels;

    // Sort channels as Discord does: text/announcement/forum/media before voice/stage, each by (position, id).
    let mut visible_non_cat: Vec<&Value> = channels_raw
        .iter()
        .filter(|c| is_listed_channel_type(c["type"].as_i64().unwrap_or(-1)))
        .filter(|c| can_view_channel(standing.is_owner, ctx.guild_id, &roles_raw, &own_roles, ctx.user_id, c))
        .collect();
    visible_non_cat.sort_by_key(|c| {
        let t = c["type"].as_i64().unwrap_or(0);
        (
            is_voice_type(t),
            c["position"].as_i64().unwrap_or(0),
            c["id"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        )
    });

    let mut raw_cats: Vec<&Value> = channels_raw
        .iter()
        .filter(|c| c["type"].as_i64() == Some(4))
        .filter(|c| {
            let cid = c["id"].as_str().unwrap_or("");
            can_view_channel(standing.is_owner, ctx.guild_id, &roles_raw, &own_roles, ctx.user_id, c)
                || visible_non_cat.iter().any(|ch| ch["parent_id"].as_str() == Some(cid))
        })
        .collect();
    raw_cats.sort_by_key(|c| {
        (
            c["position"].as_i64().unwrap_or(0),
            c["id"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        )
    });

    let categories: Vec<Value> = raw_cats
        .iter()
        .map(|cat| {
            let id = cat["id"].as_str().unwrap_or("");
            let inside: Vec<&str> = visible_non_cat
                .iter()
                .filter(|c| c["parent_id"].as_str() == Some(id))
                .filter_map(|c| c["id"].as_str())
                .collect();
            json!({
                "id": id,
                "title": cat["name"].as_str().unwrap_or(""),
                "position": cat["position"].as_i64().unwrap_or(0),
                "channels": inside,
            })
        })
        .collect();

    let listed_channels: Vec<Value> = visible_non_cat
        .iter()
        .map(|c| {
            let (ch_roles, default) = overwrite_lists(c, ctx.guild_id);
            let t = c["type"].as_i64().unwrap_or(0);
            json!({
                "id": c["id"],
                "name": c["name"].as_str().unwrap_or(""),
                "description": c["topic"].as_str().unwrap_or(""),
                "voice": is_voice_type(t),
                "channelType": t,
                "nsfw": c["nsfw"].as_bool().unwrap_or(false),
                "slowmode": c["rate_limit_per_user"].as_u64().unwrap_or(0),
                "position": c["position"].as_i64().unwrap_or(0),
                "category": c["parent_id"],
                "roles": ch_roles,
                "default": default,
            })
        })
        .collect();

    let mut named_roles: Vec<&Value> = roles_raw.iter().filter(|r| r["id"].as_str() != Some(ctx.guild_id)).collect();
    named_roles.sort_by_key(|r| std::cmp::Reverse(role_rank_key(r)));
    let role_list: Vec<Value> = named_roles
        .iter()
        .enumerate()
        .map(|(rank, r)| {
            json!({
                "id": r["id"],
                "name": r["name"].as_str().unwrap_or(""),
                "colour": colour_of(r["color"].as_u64().unwrap_or(0)),
                "hoist": r["hoist"].as_bool().unwrap_or(false),
                "rank": rank,
                "position": r["position"].as_i64().unwrap_or(0),
                "managed": r["managed"].as_bool().unwrap_or(false),
                "editable": standing.can_edit_role(ctx.guild_id, r),
                "deletable": standing.can_delete_role(ctx.guild_id, r),
                "allow": names_of(parse_perm(&r["permissions"])),
                "deny": [],
            })
        })
        .collect();

    let everyone_bits = roles_raw
        .iter()
        .find(|r| r["id"].as_str() == Some(ctx.guild_id))
        .map(|r| parse_perm(&r["permissions"]))
        .unwrap_or(0);

    let icon_url = cached_guild_icon(ctx.guild_id, fresh["icon"].as_str()).await;
    let own_permissions = if standing.is_admin {
        PERMISSIONS.iter().map(|(k, ..)| *k).collect::<Vec<_>>()
    } else {
        names_of(standing.base_perms)
    };

    Ok(json!({
        "serverId": ctx.guild_id,
        "name": fresh["name"].as_str().unwrap_or(""),
        "description": fresh["description"].as_str().unwrap_or(""),
        "iconUrl": icon_url,
        "can": {
            "owner": standing.is_owner,
            "server": can_server,
            "channels": can_channels,
            "roles": can_roles,
            "permissions": can_roles,
            "bans": can_bans,
            "invites": can_invites,
            "revokeInvites": can_revoke_invites,
            "webhooks": false,
            "audit": can_audit,
            "allPermissions": standing.is_admin,
        },
        "ownPermissions": own_permissions,
        "canEditEveryone": standing.is_owner || (can_roles && standing.own_top.is_some()),
        "categories": categories,
        "channels": listed_channels,
        "roles": role_list,
        "defaultPermissions": names_of(everyone_bits),
        "permissions": PERMISSIONS
            .iter()
            .map(|(name, _, label, group, on_channel)| json!({ "key": name, "label": label, "group": group, "channel": on_channel }))
            .collect::<Vec<_>>(),
        "limits": { "channels": 500, "roles": 250 },
    }))
}

async fn data_uri(path: &str) -> Result<String> {
    let bytes = tokio::fs::read(path).await.map_err(|e| anyhow!("reading {path}: {e}"))?;
    let name = std::path::Path::new(path).file_name().and_then(|s| s.to_str()).unwrap_or("icon.png");
    Ok(format!("data:{};base64,{}", crate::backend::stoat::send::content_type_of(name), STANDARD.encode(bytes)))
}

async fn edit_server(ctx: &ManageCtx<'_>, name: Option<&str>, description: Option<&str>, icon: Option<&str>) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_GUILD) {
        bail!("You do not have permission to manage this server");
    }
    let mut body = serde_json::Map::new();
    if let Some(n) = name {
        let trimmed = n.trim();
        let len = trimmed.chars().count();
        if !(2..=100).contains(&len) {
            bail!("A server name must be 2 to 100 characters");
        }
        body.insert("name".into(), json!(trimmed));
    }
    if let Some(d) = description {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            body.insert("description".into(), Value::Null);
        } else {
            let clipped: String = trimmed.chars().take(300).collect();
            body.insert("description".into(), json!(clipped));
        }
    }
    match icon {
        Some("") => {
            body.insert("icon".into(), Value::Null);
        }
        Some(path) => {
            body.insert("icon".into(), json!(data_uri(path).await?));
        }
        None => {}
    }
    if body.is_empty() {
        bail!("Nothing to save");
    }
    let payload = Value::Object(body);
    match ctx.write(reqwest::Method::PATCH, &format!("/guilds/{}", ctx.guild_id), Some(&payload), "editing the server").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn create_channel(ctx: &ManageCtx<'_>, name: &str, voice: bool, category_id: Option<&str>) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 100 {
        bail!("A channel name must be 1 to 100 characters");
    }
    let mut body = json!({ "name": trimmed, "type": if voice { 2 } else { 0 } });
    if let Some(cat) = category_id.filter(|s| !s.is_empty()) {
        if !is_snowflake(cat) {
            bail!("Invalid heading id");
        }
        body["parent_id"] = json!(cat);
    }
    match ctx.write(reqwest::Method::POST, &format!("/guilds/{}/channels", ctx.guild_id), Some(&body), "creating the channel").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn create_category(ctx: &ManageCtx<'_>, title: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 100 {
        bail!("A heading name must be 1 to 100 characters");
    }
    let body = json!({ "name": trimmed, "type": 4 });
    match ctx.write(reqwest::Method::POST, &format!("/guilds/{}/channels", ctx.guild_id), Some(&body), "creating the heading").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn rename_category(ctx: &ManageCtx<'_>, category_id: &str, title: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    if !is_snowflake(category_id) {
        bail!("Invalid heading id");
    }
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 100 {
        bail!("A heading name must be 1 to 100 characters");
    }
    let body = json!({ "name": trimmed });
    match ctx.write(reqwest::Method::PATCH, &format!("/channels/{category_id}"), Some(&body), "renaming the heading").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn delete_category(ctx: &ManageCtx<'_>, category_id: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    if !is_snowflake(category_id) {
        bail!("Invalid heading id");
    }
    // Per discord-userdoccers/pages/resources/channel.mdx: deleting a category does not delete its child channels;
    // Discord clears their parent_id server-side.
    match ctx.write(reqwest::Method::DELETE, &format!("/channels/{category_id}"), None, "removing the heading").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn edit_channel(ctx: &ManageCtx<'_>, channel_id: &str, p: &Value) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    if !is_snowflake(channel_id) {
        bail!("Invalid channel id");
    }
    let is_voice_2 = snap
        .channels
        .iter()
        .find(|c| c["id"].as_str() == Some(channel_id))
        .and_then(|c| c["type"].as_i64())
        == Some(2);

    let mut body = serde_json::Map::new();
    if let Some(name) = p["name"].as_str() {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 100 {
            bail!("A channel name must be 1 to 100 characters");
        }
        body.insert("name".into(), json!(trimmed));
    }
    // Voice channels (type 2) do not have a topic field in Discord's Modify Channel schema.
    if !is_voice_2 {
        if let Some(desc) = p["description"].as_str() {
            let trimmed = desc.trim();
            if trimmed.is_empty() {
                body.insert("topic".into(), Value::Null);
            } else {
                let clipped: String = trimmed.chars().take(4096).collect();
                body.insert("topic".into(), json!(clipped));
            }
        }
    }
    if let Some(nsfw) = p["nsfw"].as_bool() {
        body.insert("nsfw".into(), json!(nsfw));
    }
    if let Some(slowmode) = p["slowmode"].as_u64() {
        body.insert("rate_limit_per_user".into(), json!(slowmode.min(21_600)));
    }
    if let Some(cat) = p.get("categoryId") {
        match cat {
            Value::Null => {
                body.insert("parent_id".into(), Value::Null);
            }
            Value::String(s) if s.is_empty() => {
                body.insert("parent_id".into(), Value::Null);
            }
            Value::String(s) if is_snowflake(s) => {
                body.insert("parent_id".into(), json!(s));
            }
            _ => bail!("Invalid heading id"),
        }
    }
    if body.is_empty() {
        bail!("Nothing to save");
    }
    let payload = Value::Object(body);
    match ctx.write(reqwest::Method::PATCH, &format!("/channels/{channel_id}"), Some(&payload), "editing the channel").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn delete_channel(ctx: &ManageCtx<'_>, channel_id: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    if !is_snowflake(channel_id) {
        bail!("Invalid channel id");
    }
    match ctx.write(reqwest::Method::DELETE, &format!("/channels/{channel_id}"), None, "deleting the channel").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn reorder_channels(ctx: &ManageCtx<'_>, positions: &Value) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to manage channels");
    }
    let list = positions.as_array().filter(|a| !a.is_empty()).ok_or_else(|| anyhow!("positions must be a non-empty list"))?;
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let id = item["id"].as_str().filter(|s| is_snowflake(s)).ok_or_else(|| anyhow!("Invalid channel id in positions"))?;
        let pos = item["position"].as_i64().ok_or_else(|| anyhow!("Each position entry needs an integer position"))?;
        let mut entry = serde_json::Map::new();
        entry.insert("id".into(), json!(id));
        entry.insert("position".into(), json!(pos));
        if let Some(parent) = item.get("parentId") {
            match parent {
                Value::Null => {
                    entry.insert("parent_id".into(), Value::Null);
                }
                Value::String(s) if s.is_empty() => {
                    entry.insert("parent_id".into(), Value::Null);
                }
                Value::String(s) if is_snowflake(s) => {
                    entry.insert("parent_id".into(), json!(s));
                }
                _ => bail!("Invalid heading id in positions"),
            }
        }
        out.push(Value::Object(entry));
    }
    let payload = Value::Array(out);
    match ctx.write(reqwest::Method::PATCH, &format!("/guilds/{}/channels", ctx.guild_id), Some(&payload), "reordering channels").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn set_channel_permissions(ctx: &ManageCtx<'_>, channel_id: &str, role_id: Option<&str>, allow: &[String], deny: &[String]) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_ROLES) {
        bail!("You do not have permission to manage channel permissions");
    }
    if !is_snowflake(channel_id) {
        bail!("Invalid channel id");
    }
    let target = match role_id.filter(|r| !r.is_empty()) {
        Some(r) => {
            if !is_snowflake(r) {
                bail!("Invalid role id");
            }
            r
        }
        None => ctx.guild_id,
    };
    // Without the channel as it is now, what is already set there could not be kept.
    let channel = snap.channels.iter().find(|c| c["id"].as_str() == Some(channel_id)).ok_or_else(|| anyhow!("That channel was not found. Open the server settings again and try once more"))?;
    let existing = channel["permission_overwrites"]
        .as_array()
        .and_then(|ows| ows.iter().find(|o| o["id"].as_str() == Some(target) && o["type"].as_i64() == Some(0)));
    let cur_allow = existing.map(|o| parse_perm(&o["allow"])).unwrap_or(0);
    let cur_deny = existing.map(|o| parse_perm(&o["deny"])).unwrap_or(0);
    let next_allow = merge_permission_bits(&standing, cur_allow, allow)?;
    let next_deny = merge_permission_bits(&standing, cur_deny, deny)?;

    let path = format!("/channels/{channel_id}/permissions/{target}");
    let reply = if next_allow == 0 && next_deny == 0 {
        ctx.write(reqwest::Method::DELETE, &path, None, "clearing channel permissions").await?
    } else {
        let payload = json!({ "type": 0, "allow": next_allow.to_string(), "deny": next_deny.to_string() });
        ctx.write(reqwest::Method::PUT, &path, Some(&payload), "updating channel permissions").await?
    };
    match reply {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn create_role(ctx: &ManageCtx<'_>, name: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_ROLES) {
        bail!("You do not have permission to manage roles");
    }
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 100 {
        bail!("A role name must be 1 to 100 characters");
    }
    let body = json!({ "name": trimmed, "permissions": "0" });
    match ctx.write(reqwest::Method::POST, &format!("/guilds/{}/roles", ctx.guild_id), Some(&body), "creating the role").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn edit_role(ctx: &ManageCtx<'_>, role_id: &str, name: Option<&str>, colour: Option<&str>, hoist: Option<bool>) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !is_snowflake(role_id) || role_id == ctx.guild_id {
        bail!("Invalid role id");
    }
    let role = snap.roles.iter().find(|r| r["id"].as_str() == Some(role_id)).ok_or_else(|| anyhow!("That role was not found"))?;
    if !standing.can_edit_role(ctx.guild_id, role) {
        bail!("You can only change roles below your highest role");
    }
    let mut body = serde_json::Map::new();
    if let Some(n) = name {
        let trimmed = n.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 100 {
            bail!("A role name must be 1 to 100 characters");
        }
        body.insert("name".into(), json!(trimmed));
    }
    if let Some(c) = colour {
        let num = colour_number(c).ok_or_else(|| anyhow!("A colour is written #rrggbb"))?;
        body.insert("color".into(), json!(num));
    }
    if let Some(h) = hoist {
        body.insert("hoist".into(), json!(h));
    }
    if body.is_empty() {
        bail!("Nothing to save");
    }
    let payload = Value::Object(body);
    match ctx.write(reqwest::Method::PATCH, &format!("/guilds/{}/roles/{role_id}", ctx.guild_id), Some(&payload), "editing the role").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn delete_role(ctx: &ManageCtx<'_>, role_id: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !is_snowflake(role_id) || role_id == ctx.guild_id {
        bail!("Invalid role id");
    }
    let role = snap.roles.iter().find(|r| r["id"].as_str() == Some(role_id)).ok_or_else(|| anyhow!("That role was not found"))?;
    if role["managed"].as_bool().unwrap_or(false) {
        bail!("Managed roles cannot be deleted here");
    }
    if !standing.can_delete_role(ctx.guild_id, role) {
        bail!("You can only delete roles below your highest role");
    }
    match ctx.write(reqwest::Method::DELETE, &format!("/guilds/{}/roles/{role_id}", ctx.guild_id), None, "deleting the role").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

/// Maps the requested role order (highest first) onto Discord's position numbers, keeping immovable roles at or above
/// the account's own highest role untouched.
fn role_positions_for(guild_id: &str, standing: &Standing, all_roles: &[Value], order: &[String]) -> Result<Value> {
    if !standing.has(PERM_MANAGE_ROLES) {
        bail!("You do not have permission to manage roles");
    }
    if order.is_empty() {
        bail!("No roles to reorder");
    }
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for r in all_roles {
        if let Some(id) = r["id"].as_str() {
            by_id.insert(id, r);
        }
    }
    let mut slots: Vec<i64> = Vec::with_capacity(order.len());
    let mut seen = std::collections::HashSet::new();
    for id in order {
        if !seen.insert(id.as_str()) {
            bail!("Duplicate role id in order");
        }
        let role = by_id.get(id.as_str()).copied().ok_or_else(|| anyhow!("Unknown role {id}"))?;
        if !standing.can_edit_role(guild_id, role) || id == guild_id {
            bail!("You can only move roles below your highest role");
        }
        slots.push(role["position"].as_i64().unwrap_or(1).max(1));
    }
    // Sort available position slots descending and ensure unique positive values when roles previously tied.
    slots.sort_by(|a, b| b.cmp(a));
    // If positions had ties, spread them descending from the highest slot (never reaching own_top if non-owner).
    let max_allowed = if standing.is_owner { i64::MAX } else { standing.own_top.map(|(p, _)| p - 1).unwrap_or(0) };
    let mut assigned: Vec<i64> = Vec::with_capacity(order.len());
    for i in 0..order.len() {
        let desired = if i == 0 {
            slots[0].min(max_allowed).max(1)
        } else {
            let prev = assigned[i - 1];
            slots[i].min(prev.saturating_sub(1)).max(1)
        };
        assigned.push(desired);
    }
    // If descending deduplication bottomed out at 1 (e.g., all movable roles had position 1), assign n..=1 capped by max_allowed.
    let has_dup = assigned.windows(2).any(|w| w[0] <= w[1]);
    if has_dup {
        let n = order.len() as i64;
        let top = n.min(max_allowed);
        for (i, slot) in assigned.iter_mut().enumerate() {
            *slot = (top - i as i64).max(1);
        }
    }
    Ok(json!(order.iter().zip(assigned).map(|(id, pos)| json!({ "id": id, "position": pos })).collect::<Vec<_>>()))
}

async fn reorder_roles(ctx: &ManageCtx<'_>, order: &[String]) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    let payload = role_positions_for(ctx.guild_id, &standing, &snap.roles, order)?;
    match ctx.write(reqwest::Method::PATCH, &format!("/guilds/{}/roles", ctx.guild_id), Some(&payload), "reordering roles").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn set_role_permissions(ctx: &ManageCtx<'_>, role_id: Option<&str>, allow: &[String]) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    let target = match role_id.filter(|r| !r.is_empty()) {
        Some(r) => {
            if !is_snowflake(r) {
                bail!("Invalid role id");
            }
            r
        }
        None => ctx.guild_id,
    };
    let role = snap.roles.iter().find(|r| r["id"].as_str() == Some(target)).ok_or_else(|| anyhow!("That role was not found"))?;
    if !standing.can_edit_role(ctx.guild_id, role) {
        bail!("You can only change permissions for roles below your highest role");
    }
    let existing = parse_perm(&role["permissions"]);
    let next = merge_permission_bits(&standing, existing, allow)?;
    let body = json!({ "permissions": next.to_string() });
    match ctx.write(reqwest::Method::PATCH, &format!("/guilds/{}/roles/{target}", ctx.guild_id), Some(&body), "updating role permissions").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn bans(ctx: &ManageCtx<'_>, after: Option<&str>) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_BAN_MEMBERS) {
        bail!("You do not have permission to view bans");
    }
    // Per discord-userdoccers/pages/resources/guild.mdx: user accounts are required to specify `limit`.
    let limit = 100usize;
    let mut path = format!("/guilds/{}/bans?limit={limit}", ctx.guild_id);
    if let Some(a) = after.filter(|s| !s.is_empty()) {
        if !is_snowflake(a) {
            bail!("Invalid cursor");
        }
        path.push_str(&format!("&after={a}"));
    }
    let list = match ctx.get(&path, "reading the ban list").await? {
        ApiReply::Ok(v) => v,
        ApiReply::Blocked(b) => return Ok(b),
    };
    let rows: Vec<Value> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| {
            let user = &b["user"];
            let id = user["id"].as_str()?;
            let username = user["username"].as_str().unwrap_or("");
            let name = user["global_name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .or_else(|| (!username.is_empty()).then_some(username))
                .unwrap_or(id);
            Some(json!({ "userId": id, "name": name, "username": username, "reason": b["reason"] }))
        })
        .collect();
    let has_more = rows.len() >= limit;
    Ok(json!({ "bans": rows, "hasMore": has_more }))
}

async fn unban(ctx: &ManageCtx<'_>, user_id: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_BAN_MEMBERS) {
        bail!("You do not have permission to lift bans");
    }
    if !is_snowflake(user_id) {
        bail!("Invalid user id");
    }
    match ctx.write(reqwest::Method::DELETE, &format!("/guilds/{}/bans/{user_id}", ctx.guild_id), None, "lifting the ban").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

async fn invites(ctx: &ManageCtx<'_>) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_GUILD) && !standing.has(PERM_VIEW_AUDIT_LOG) {
        bail!("You do not have permission to view server invites");
    }
    let list = match ctx.get(&format!("/guilds/{}/invites", ctx.guild_id), "reading server invites").await? {
        ApiReply::Ok(v) => v,
        ApiReply::Blocked(b) => return Ok(b),
    };
    let rows: Vec<Value> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| {
            let code = i["code"].as_str()?;
            let channel = i["channel"]["name"]
                .as_str()
                .map(str::to_string)
                .or_else(|| {
                    i["channel"]["id"].as_str().and_then(|cid| {
                        snap.channels.iter().find(|c| c["id"].as_str() == Some(cid)).and_then(|c| c["name"].as_str()).map(str::to_string)
                    })
                })
                .unwrap_or_default();
            let inviter = &i["inviter"];
            let by = inviter["global_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| inviter["username"].as_str().filter(|s| !s.is_empty()))
                .unwrap_or("");
            Some(json!({
                "code": code,
                "link": format!("https://discord.gg/{code}"),
                "channel": channel,
                "by": by,
                "uses": i["uses"],
                "maxUses": i["max_uses"],
                "maxAge": i["max_age"],
                "createdAt": i["created_at"],
                "temporary": i["temporary"].as_bool().unwrap_or(false),
            }))
        })
        .collect();
    Ok(json!({ "invites": rows }))
}

async fn delete_invite(ctx: &ManageCtx<'_>, code: &str) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_MANAGE_GUILD) && !standing.has(PERM_MANAGE_CHANNELS) {
        bail!("You do not have permission to revoke invites");
    }
    if !is_invite_code(code) {
        bail!("Invalid invite code");
    }
    match ctx.write(reqwest::Method::DELETE, &format!("/invites/{code}"), None, "revoking the invite").await? {
        ApiReply::Ok(_) => Ok(json!({ "ok": true })),
        ApiReply::Blocked(b) => Ok(b),
    }
}

/// Formats one Discord audit log entry into plain English.
/// Action types from `discord-userdoccers/pages/resources/audit-log.mdx`.
pub fn describe_audit_entry(
    users: &HashMap<String, String>,
    channels: &HashMap<String, String>,
    roles: &HashMap<String, String>,
    e: &Value,
) -> String {
    let who = e["user_id"]
        .as_str()
        .map(|u| users.get(u).cloned().unwrap_or_else(|| format!("user {u}")))
        .unwrap_or_else(|| "someone".to_string());
    let target = e["target_id"].as_str().unwrap_or("");
    let person = || users.get(target).cloned().unwrap_or_else(|| if target.is_empty() { "someone".into() } else { format!("user {target}") });
    let channel = |id: &str| channels.get(id).map(|n| format!("#{n}")).unwrap_or_else(|| "a channel".to_string());
    let changes = e["changes"].as_array();
    let change_str = |key: &str| {
        changes
            .into_iter()
            .flatten()
            .find(|c| c["key"].as_str() == Some(key))
            .and_then(|c| c["new_value"].as_str().or(c["old_value"].as_str()))
            .map(str::to_string)
    };
    let named = || change_str("name");
    let role_name = || {
        e["options"]["role_name"]
            .as_str()
            .map(str::to_string)
            .or_else(|| roles.get(target).cloned())
            .or_else(named)
            .unwrap_or_else(|| "a role".to_string())
    };
    let called = |what: &str| {
        named()
            .map(|n| format!("the {what} {n}"))
            .unwrap_or_else(|| format!("{} {what}", if what.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" }))
    };
    let role_delta = |key: &str| -> Vec<String> {
        changes
            .into_iter()
            .flatten()
            .filter(|c| c["key"].as_str() == Some(key))
            .flat_map(|c| c["new_value"].as_array().into_iter().flatten())
            .filter_map(|r| r["name"].as_str().map(str::to_string))
            .collect()
    };

    let what = match e["action_type"].as_i64().unwrap_or(0) {
        1 => "changed the server settings".to_string(),
        10 => named().map(|n| format!("created #{n}")).unwrap_or_else(|| format!("created {}", channel(target))),
        11 => format!("edited {}", channel(target)),
        12 => named().map(|n| format!("deleted #{n}")).unwrap_or_else(|| "deleted a channel".to_string()),
        13..=15 => format!("changed permissions in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(target))),
        20 => format!("kicked {}", person()),
        21 => {
            let count = e["options"]["members_removed"].as_str().unwrap_or("some");
            format!("pruned {count} inactive members")
        }
        22 => format!("banned {}", person()),
        23 => format!("lifted the ban on {}", person()),
        24 => {
            if let Some(c) = changes.into_iter().flatten().find(|c| c["key"].as_str() == Some("communication_disabled_until")) {
                if c.get("new_value").is_some_and(|v| v.is_string()) {
                    format!("timed out {}", person())
                } else {
                    format!("removed the timeout on {}", person())
                }
            } else {
                format!("updated {}", person())
            }
        }
        25 => {
            let added = role_delta("$add");
            let removed = role_delta("$remove");
            match (added.is_empty(), removed.is_empty()) {
                (false, true) => format!("gave {} the role {}", person(), added.join(", ")),
                (true, false) => format!("took the role {} from {}", removed.join(", "), person()),
                (false, false) => format!("changed {}'s roles (+{}, -{})", person(), added.join(", "), removed.join(", ")),
                (true, true) => format!("changed {}'s roles", person()),
            }
        }
        26 => format!("moved {} to another voice channel", person()),
        27 => format!("disconnected {} from voice", person()),
        28 => format!("added the bot {}", person()),
        30 => format!("created the role {}", role_name()),
        31 => format!("edited the role {}", role_name()),
        32 => format!("deleted the role {}", role_name()),
        40 => change_str("code").map(|c| format!("created invite {c}")).unwrap_or_else(|| "created an invite".to_string()),
        41 => change_str("code").map(|c| format!("edited invite {c}")).unwrap_or_else(|| "edited an invite".to_string()),
        42 => change_str("code").map(|c| format!("revoked invite {c}")).unwrap_or_else(|| "revoked an invite".to_string()),
        50 => format!("created {}", called("webhook")),
        51 => format!("edited {}", called("webhook")),
        52 => format!("deleted {}", called("webhook")),
        60 => format!("added {}", called("emoji")),
        61 => format!("edited {}", called("emoji")),
        62 => format!("removed {}", called("emoji")),
        72 => format!("deleted a message in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(""))),
        73 => format!(
            "deleted {} messages in {}",
            e["options"]["count"].as_str().unwrap_or("some"),
            channel(e["options"]["channel_id"].as_str().unwrap_or(""))
        ),
        74 => format!("pinned a message in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(""))),
        75 => format!("unpinned a message in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(""))),
        80 => "added an integration".to_string(),
        81 => "edited an integration".to_string(),
        82 => "removed an integration".to_string(),
        83 => format!("started a stage in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(""))),
        84 => format!("updated a stage in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(""))),
        85 => format!("ended a stage in {}", channel(e["options"]["channel_id"].as_str().unwrap_or(""))),
        90 => format!("added {}", called("sticker")),
        91 => format!("edited {}", called("sticker")),
        92 => format!("removed {}", called("sticker")),
        100 => format!("created {}", called("event")),
        101 => format!("edited {}", called("event")),
        102 => format!("cancelled {}", called("event")),
        110 => format!("started {}", called("thread")),
        111 => format!("edited {}", called("thread")),
        112 => format!("deleted {}", called("thread")),
        121 => "changed application command permissions".to_string(),
        130 => format!("added {}", called("soundboard sound")),
        131 => format!("edited {}", called("soundboard sound")),
        132 => format!("removed {}", called("soundboard sound")),
        140 => format!("created {}", called("AutoMod rule")),
        141 => format!("edited {}", called("AutoMod rule")),
        142 => format!("deleted {}", called("AutoMod rule")),
        143 => "blocked a message with AutoMod".to_string(),
        144 => "flagged a message with AutoMod".to_string(),
        145 => format!("timed out {} with AutoMod", person()),
        146 => format!("quarantined {} with AutoMod", person()),
        163..=167 => "updated server onboarding".to_string(),
        190 | 191 => "updated server welcome settings".to_string(),
        192 => format!("set the voice status on {}", channel(target)),
        193 => format!("cleared the voice status on {}", channel(target)),
        210 => "updated member verification settings".to_string(),
        211 => "updated the server profile".to_string(),
        n => format!("performed action {n}"),
    };
    let reason = e["reason"].as_str().filter(|r| !r.is_empty()).map(|r| format!(" ({r})")).unwrap_or_default();
    format!("{who} {what}{reason}")
}

async fn audit_log(ctx: &ManageCtx<'_>, before: Option<&str>) -> Result<Value> {
    let snap = get_snapshot(ctx);
    let standing = Standing::of(ctx.guild_id, ctx.user_id, &snap);
    if !standing.has(PERM_VIEW_AUDIT_LOG) {
        bail!("You do not have permission to view the audit log");
    }
    let mut path = format!("/guilds/{}/audit-logs?limit=50", ctx.guild_id);
    if let Some(b) = before.filter(|s| !s.is_empty()) {
        if !is_snowflake(b) {
            bail!("Invalid cursor");
        }
        path.push_str(&format!("&before={b}"));
    }
    let answer = match ctx.get(&path, "reading the audit log").await? {
        ApiReply::Ok(v) => v,
        ApiReply::Blocked(b) => return Ok(b),
    };

    let mut users: HashMap<String, String> = HashMap::new();
    for (id, name) in ctx.runtime.discord_known_names(ctx.account_id) {
        users.insert(id, name);
    }
    for u in answer["users"].as_array().into_iter().flatten() {
        if let Some(id) = u["id"].as_str() {
            let name = u["global_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| u["username"].as_str().filter(|s| !s.is_empty()))
                .unwrap_or(id);
            ctx.runtime.remember_discord_name(ctx.account_id, id, name);
            users.insert(id.to_string(), name.to_string());
        }
    }
    let mut channels: HashMap<String, String> = HashMap::new();
    for c in &snap.channels {
        if let (Some(id), Some(name)) = (c["id"].as_str(), c["name"].as_str()) {
            channels.insert(id.to_string(), name.to_string());
        }
    }
    for t in answer["threads"].as_array().into_iter().flatten() {
        if let (Some(id), Some(name)) = (t["id"].as_str(), t["name"].as_str()) {
            channels.insert(id.to_string(), name.to_string());
        }
    }
    let mut roles: HashMap<String, String> = HashMap::new();
    for r in &snap.roles {
        if let (Some(id), Some(name)) = (r["id"].as_str(), r["name"].as_str()) {
            roles.insert(id.to_string(), name.to_string());
        }
    }

    let entries: Vec<Value> = answer["audit_log_entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let id = e["id"].as_str().unwrap_or("");
            json!({
                "id": id,
                "text": describe_audit_entry(&users, &channels, &roles, e),
                "ts": snowflake_secs(id).unwrap_or(0),
            })
        })
        .collect();
    Ok(json!({ "entries": entries }))
}

pub(crate) async fn run_ctx(ctx: &ManageCtx<'_>, action: &str, p: &Value) -> Result<Value> {
    let text = |k: &str| p[k].as_str();
    let id = |k: &str| p[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("{action} needs \"{k}\""));
    match action {
        "overview" => overview(ctx).await,
        "editServer" => edit_server(ctx, text("name"), text("description"), text("icon")).await,
        "createChannel" => create_channel(ctx, text("name").unwrap_or(""), p["voice"].as_bool().unwrap_or(false), text("categoryId")).await,
        "createCategory" => create_category(ctx, text("title").unwrap_or("")).await,
        "renameCategory" => rename_category(ctx, id("categoryId")?, text("title").unwrap_or("")).await,
        "deleteCategory" => delete_category(ctx, id("categoryId")?).await,
        "editChannel" => edit_channel(ctx, id("channelId")?, p).await,
        "deleteChannel" => delete_channel(ctx, id("channelId")?).await,
        "reorderChannels" => reorder_channels(ctx, &p["positions"]).await,
        "setChannelPermissions" => {
            set_channel_permissions(ctx, id("channelId")?, text("roleId").filter(|r| !r.is_empty()), &names_in(&p["allow"]), &names_in(&p["deny"])).await
        }
        "createRole" => create_role(ctx, text("name").unwrap_or("")).await,
        "editRole" => edit_role(ctx, id("roleId")?, text("name"), text("colour"), p["hoist"].as_bool()).await,
        "deleteRole" => delete_role(ctx, id("roleId")?).await,
        "reorderRoles" => reorder_roles(ctx, &names_in(&p["order"])).await,
        "setRolePermissions" => set_role_permissions(ctx, text("roleId").filter(|r| !r.is_empty()), &names_in(&p["allow"])).await,
        "bans" => bans(ctx, text("after")).await,
        "unban" => unban(ctx, id("userId")?).await,
        "invites" => invites(ctx).await,
        "deleteInvite" => delete_invite(ctx, id("code")?).await,
        "auditLog" => audit_log(ctx, text("before")).await,
        other => bail!("no such Discord server action: {other}"),
    }
}

/// Runs one server management action against Discord's REST API for the server `guild_id`.
pub async fn run(state: &AppState, account_id: &str, guild_id: &str, action: &str, p: &Value) -> Result<Value> {
    // It goes into the address of the request.
    if !is_snowflake(guild_id) {
        bail!("that is not a Discord server");
    }
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let ctx = ManageCtx {
        account_id,
        user_id: &cfg.user_id,
        token: &cfg.token,
        guild_id,
        base: API_BASE,
        client: http_client_for(&cfg.token),
        runtime: &state.runtime,
    };
    run_ctx(&ctx, action, p).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn a_server_is_still_found_after_its_channel_and_itself_are_renamed() {
        use crate::rpc::methods::{dispatch, server_asked_about};
        let state = crate::backend::kick::testkit::simulated_daemon("server-asked-about");
        let (account, group) = ("discord:7", "discord:7|guild:42");
        let named = |name: &str| {
            let b = state.runtime.ensure_buffer(&state, account, name, "channel");
            state.runtime.set_buffer_group(&state, &b.id, group);
            b.id
        };
        let found = Some((account.to_string(), "42".to_string()));
        let old = named("Harbour/#general");
        // An older window asks by a conversation in the server.
        assert_eq!(server_asked_about(&state, &json!({ "bufferId": old })), found);

        // As the gateway renames: the old conversation goes, and only then is there one by the new name.
        state.runtime.remove_buffer(&state, &old);
        assert_eq!(server_asked_about(&state, &json!({ "bufferId": old })), None);
        assert_eq!(server_asked_about(&state, &json!({ "groupId": group })), found);
        named("Harbour FM/#lobby");
        assert_eq!(server_asked_about(&state, &json!({ "groupId": group })), found);

        // Stoat's rail entries are written another way.
        let stoat = crate::backend::stoat::events::rail_id("stoat:7", "SRV");
        assert_eq!(server_asked_about(&state, &json!({ "groupId": stoat })), Some(("stoat:7".to_string(), "SRV".to_string())));

        // It is the account that is missing here, and not the server's name.
        let ask = |p: Value| {
            let state = state.clone();
            crate::backend::kick::testkit::on_the_daemons_runtime(async move { dispatch(&state, "discordManage", &p, &Default::default()).await.1.unwrap_or_default() })
        };
        assert_eq!(ask(json!({ "groupId": group, "action": "overview" })), "account not connected");
        for wrong in ["discord:7|guild:", "discord:7|guild:../users", "discord:7", "stoat:7|guild:42", ""] {
            let said = ask(json!({ "groupId": wrong, "action": "overview" }));
            assert!(said.contains("groupId") || said.contains("not a Discord server"), "{wrong}: {said}");
        }
    }

    #[test]
    fn permissions_table_has_unique_keys_and_bits_and_preserves_unnamed_bits() {
        let mut keys = HashSet::new();
        let mut bits = HashSet::new();
        for (key, bit, ..) in PERMISSIONS {
            assert!(keys.insert(*key), "duplicate permission key {key}");
            assert!(bits.insert(*bit), "duplicate permission bit {bit}");
            assert!(*bit <= 53, "bit {bit} outside documented range");
        }
        let encoded = bits_of(&["SEND_MESSAGES".into(), "PIN_MESSAGES".into()]).unwrap();
        assert_eq!(encoded, (1 << 11) | (1 << 51));
        assert_eq!(names_of(encoded), vec!["SEND_MESSAGES", "PIN_MESSAGES"]);
        assert!(bits_of(&["NOT_A_PERMISSION".into()]).is_err());

        let unknown = 1u64 << 61;
        assert_eq!(unnamed(unknown | (1 << 11)), unknown);
    }

    #[test]
    fn non_admin_cannot_grant_permissions_they_do_not_hold_and_keeps_others_intact() {
        let standing = Standing {
            is_owner: false,
            is_admin: false,
            base_perms: PERM_MANAGE_ROLES | PERM_SEND_MESSAGES | (1 << 6), // ADD_REACTIONS
            own_top: Some((5, std::cmp::Reverse(10))),
        };
        let existing = (1 << 13) | (1 << 11) | (1 << 60); // MANAGE_MESSAGES + SEND_MESSAGES + unknown bit 60
        // Keeping MANAGE_MESSAGES unchanged while adding ADD_REACTIONS succeeds and preserves unknown bit 60.
        let next = merge_permission_bits(&standing, existing, &["MANAGE_MESSAGES".into(), "SEND_MESSAGES".into(), "ADD_REACTIONS".into()]).unwrap();
        assert_eq!(next, (1 << 13) | (1 << 11) | (1 << 6) | (1 << 60));
        // Trying to add BAN_MEMBERS (which this account lacks) is refused locally.
        assert!(merge_permission_bits(&standing, existing, &["MANAGE_MESSAGES".into(), "BAN_MEMBERS".into()]).is_err());
        // Trying to remove MANAGE_MESSAGES (which this account lacks) is refused locally.
        assert!(merge_permission_bits(&standing, existing, &["SEND_MESSAGES".into()]).is_err());
    }

    #[test]
    fn audit_log_entries_format_role_deltas_timeouts_invites_and_deleted_channels() {
        let users = HashMap::from([("1".into(), "Ada".into()), ("2".into(), "Bo".into())]);
        let channels = HashMap::from([("10".into(), "general".into())]);
        let roles = HashMap::from([("20".into(), "Helpers".into())]);

        let role_add = json!({
            "user_id": "1", "target_id": "2", "action_type": 25,
            "changes": [{ "key": "$add", "new_value": [{ "id": "20", "name": "Helpers" }] }]
        });
        assert_eq!(describe_audit_entry(&users, &channels, &roles, &role_add), "Ada gave Bo the role Helpers");

        let timeout = json!({
            "user_id": "1", "target_id": "2", "action_type": 24,
            "changes": [{ "key": "communication_disabled_until", "new_value": "2026-12-29T10:00:00Z" }],
            "reason": "spam"
        });
        assert_eq!(describe_audit_entry(&users, &channels, &roles, &timeout), "Ada timed out Bo (spam)");

        let del_ch = json!({
            "user_id": "1", "target_id": "99", "action_type": 12,
            "changes": [{ "key": "name", "old_value": "old-chat" }]
        });
        assert_eq!(describe_audit_entry(&users, &channels, &roles, &del_ch), "Ada deleted #old-chat");

        let revoke = json!({
            "user_id": "1", "target_id": "0", "action_type": 42,
            "changes": [{ "key": "code", "old_value": "AbCd12" }]
        });
        assert_eq!(describe_audit_entry(&users, &channels, &roles, &revoke), "Ada revoked invite AbCd12");
    }

    /// Minimal HTTP/1.1 request reader for local stand-in Discord REST server tests.
    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String, HashMap<String, String>, String)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.lines();
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                }
                headers.insert(key, val);
            }
        }
        while buf.len() < header_end + content_length {
            let n = socket.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).to_string();
        Some((method, target, headers, body))
    }

    struct Recorded {
        method: String,
        target: String,
        body: String,
    }

    struct MockState {
        guild: Value,
        channels: Vec<Value>,
        roles: Vec<Value>,
        bans: Vec<Value>,
        invites: Vec<Value>,
        audit: Value,
        recorded: Vec<Recorded>,
        next_override: Option<(u16, String)>,
    }

    async fn start_standin(initial: MockState) -> (String, Arc<Mutex<MockState>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/v10", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(initial));
        let shared = state.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let Some((method, target, _headers, body)) = read_http_request(&mut sock).await else { return };
                    let (status, resp_body) = {
                        let mut st = shared.lock().unwrap();
                        st.recorded.push(Recorded { method: method.clone(), target: target.clone(), body: body.clone() });
                        if let Some((code, custom)) = st.next_override.take() {
                            (code, custom)
                        } else {
                            let path = target.strip_prefix("/api/v10").unwrap_or(&target);
                            let (route, _query) = path.split_once('?').unwrap_or((path, ""));
                            match (method.as_str(), route) {
                                ("GET", "/guilds/100") => (200, st.guild.to_string()),
                                ("PATCH", "/guilds/100") => {
                                    let patch: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                                    if let Some(n) = patch.get("name") {
                                        st.guild["name"] = n.clone();
                                    }
                                    if let Some(d) = patch.get("description") {
                                        st.guild["description"] = d.clone();
                                    }
                                    (200, st.guild.to_string())
                                }
                                ("GET", "/guilds/100/channels") => (200, Value::Array(st.channels.clone()).to_string()),
                                ("POST", "/guilds/100/channels") => {
                                    let mut ch: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                                    let id = format!("{}", 500 + st.channels.len());
                                    ch["id"] = json!(id);
                                    ch["position"] = json!(st.channels.len());
                                    st.channels.push(ch.clone());
                                    (201, ch.to_string())
                                }
                                ("PATCH", "/guilds/100/channels") => {
                                    let list: Vec<Value> = serde_json::from_str(&body).unwrap_or_default();
                                    for item in list {
                                        if let Some(cid) = item["id"].as_str() {
                                            if let Some(ch) = st.channels.iter_mut().find(|c| c["id"].as_str() == Some(cid)) {
                                                if let Some(pos) = item.get("position") {
                                                    ch["position"] = pos.clone();
                                                }
                                                if let Some(parent) = item.get("parent_id") {
                                                    ch["parent_id"] = parent.clone();
                                                }
                                            }
                                        }
                                    }
                                    (204, String::new())
                                }
                                ("PATCH", r) if r.starts_with("/channels/") && !r.contains("/permissions/") => {
                                    let cid = r.trim_start_matches("/channels/");
                                    let patch: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                                    if let Some(ch) = st.channels.iter_mut().find(|c| c["id"].as_str() == Some(cid)) {
                                        for (k, v) in patch.as_object().into_iter().flatten() {
                                            ch[k] = v.clone();
                                        }
                                        (200, ch.to_string())
                                    } else {
                                        (404, r#"{"message":"Unknown Channel"}"#.into())
                                    }
                                }
                                ("DELETE", r) if r.starts_with("/channels/") && !r.contains("/permissions/") => {
                                    let cid = r.trim_start_matches("/channels/");
                                    st.channels.retain(|c| c["id"].as_str() != Some(cid));
                                    for ch in &mut st.channels {
                                        if ch["parent_id"].as_str() == Some(cid) {
                                            ch["parent_id"] = Value::Null;
                                        }
                                    }
                                    (200, json!({ "id": cid }).to_string())
                                }
                                ("PUT", r) if r.starts_with("/channels/") && r.contains("/permissions/") => (204, String::new()),
                                ("DELETE", r) if r.starts_with("/channels/") && r.contains("/permissions/") => (204, String::new()),
                                ("GET", "/guilds/100/roles") => (200, Value::Array(st.roles.clone()).to_string()),
                                ("POST", "/guilds/100/roles") => {
                                    let mut role: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                                    let id = format!("{}", 900 + st.roles.len());
                                    role["id"] = json!(id);
                                    role["position"] = json!(1);
                                    st.roles.push(role.clone());
                                    (200, role.to_string())
                                }
                                ("PATCH", "/guilds/100/roles") => (200, Value::Array(st.roles.clone()).to_string()),
                                ("PATCH", r) if r.starts_with("/guilds/100/roles/") => {
                                    let rid = r.trim_start_matches("/guilds/100/roles/");
                                    let patch: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                                    if let Some(role) = st.roles.iter_mut().find(|x| x["id"].as_str() == Some(rid)) {
                                        for (k, v) in patch.as_object().into_iter().flatten() {
                                            role[k] = v.clone();
                                        }
                                        (200, role.to_string())
                                    } else {
                                        (404, r#"{"message":"Unknown Role"}"#.into())
                                    }
                                }
                                ("DELETE", r) if r.starts_with("/guilds/100/roles/") => {
                                    let rid = r.trim_start_matches("/guilds/100/roles/");
                                    st.roles.retain(|x| x["id"].as_str() != Some(rid));
                                    (204, String::new())
                                }
                                ("GET", "/guilds/100/bans") => {
                                    assert!(target.contains("limit="), "user accounts require limit on /bans: {target}");
                                    (200, Value::Array(st.bans.clone()).to_string())
                                }
                                ("DELETE", r) if r.starts_with("/guilds/100/bans/") => {
                                    let uid = r.trim_start_matches("/guilds/100/bans/");
                                    st.bans.retain(|b| b["user"]["id"].as_str() != Some(uid));
                                    (204, String::new())
                                }
                                ("GET", "/guilds/100/invites") => (200, Value::Array(st.invites.clone()).to_string()),
                                ("DELETE", r) if r.starts_with("/invites/") => {
                                    let code = r.trim_start_matches("/invites/");
                                    st.invites.retain(|i| i["code"].as_str() != Some(code));
                                    (200, json!({ "code": code }).to_string())
                                }
                                ("GET", "/guilds/100/audit-logs") => (200, st.audit.to_string()),
                                _ => (404, format!(r#"{{"message":"unhandled {method} {target}"}}"#)),
                            }
                        }
                    };
                    let reason = match status {
                        200 => "OK",
                        201 => "Created",
                        204 => "No Content",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        429 => "Too Many Requests",
                        _ => "Not Found",
                    };
                    let raw = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = sock.write_all(raw.as_bytes()).await;
                });
            }
        });
        (base, state, handle)
    }

    fn sample_mock() -> MockState {
        MockState {
            guild: json!({ "id": "100", "name": "Harbour Radio", "description": "Community station", "owner_id": "10", "icon": null }),
            channels: vec![
                json!({ "id": "200", "type": 4, "name": "Studio", "position": 0 }),
                json!({ "id": "201", "type": 0, "name": "general", "topic": "Daily chat", "parent_id": "200", "position": 0, "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [] }),
                json!({ "id": "202", "type": 2, "name": "On Air", "parent_id": "200", "position": 0, "nsfw": false, "rate_limit_per_user": 0, "permission_overwrites": [] }),
            ],
            roles: vec![
                json!({ "id": "100", "name": "@everyone", "position": 0, "color": 0, "hoist": false, "managed": false, "permissions": (PERM_VIEW_CHANNEL | PERM_SEND_MESSAGES).to_string() }),
                json!({ "id": "301", "name": "Admin", "position": 5, "color": 0xe67e22, "hoist": true, "managed": false, "permissions": PERM_ADMINISTRATOR.to_string() }),
                json!({ "id": "302", "name": "Mod", "position": 3, "color": 0x3498db, "hoist": true, "managed": false, "permissions": (PERM_MANAGE_ROLES | PERM_BAN_MEMBERS | PERM_VIEW_AUDIT_LOG | PERM_SEND_MESSAGES).to_string() }),
                json!({ "id": "303", "name": "Helper", "position": 1, "color": 0x2ecc71, "hoist": false, "managed": false, "permissions": PERM_SEND_MESSAGES.to_string() }),
                json!({ "id": "304", "name": "BotRole", "position": 2, "color": 0, "hoist": false, "managed": true, "permissions": "0" }),
            ],
            bans: vec![
                json!({ "user": { "id": "801", "username": "troll99", "global_name": "Spam Account" }, "reason": "Flooding links" }),
            ],
            invites: vec![
                json!({ "code": "harbour24", "channel": { "id": "201", "name": "general" }, "inviter": { "id": "10", "username": "robin", "global_name": "Robin" }, "uses": 4, "max_uses": 25, "max_age": 86400, "created_at": "2026-12-28T12:00:00Z", "temporary": false }),
            ],
            audit: json!({
                "users": [{ "id": "10", "username": "robin", "global_name": "Robin" }, { "id": "801", "username": "troll99", "global_name": "Spam Account" }],
                "audit_log_entries": [
                    { "id": "1322000000000000000", "user_id": "10", "target_id": "801", "action_type": 22, "reason": "Flooding links" },
                    { "id": "1321900000000000000", "user_id": "10", "target_id": "201", "action_type": 11 }
                ]
            }),
            recorded: Vec::new(),
            next_override: None,
        }
    }

    #[tokio::test]
    async fn owner_manages_server_channels_roles_bans_invites_and_audit_against_standin() {
        let (base, mock, handle) = start_standin(sample_mock()).await;
        let runtime = crate::runtime::Runtime::new();
        runtime.remember_discord_member("100", "10", &json!({ "roles": [] }));
        let ctx = ManageCtx {
            account_id: "discord:10",
            user_id: "10",
            token: "tok-owner-standin",
            guild_id: "100",
            base: &base,
            client: reqwest::Client::new(),
            runtime: &runtime,
        };

        // 1. Overview
        let ov = run_ctx(&ctx, "overview", &json!({})).await.unwrap();
        assert_eq!(ov["name"], "Harbour Radio");
        assert_eq!(ov["description"], "Community station");
        assert_eq!(ov["can"]["owner"], true);
        assert_eq!(ov["can"]["server"], true);
        assert_eq!(ov["can"]["channels"], true);
        assert_eq!(ov["can"]["roles"], true);
        assert_eq!(ov["can"]["bans"], true);
        assert_eq!(ov["can"]["invites"], true);
        assert_eq!(ov["can"]["audit"], true);
        assert_eq!(ov["roles"].as_array().unwrap().len(), 4);

        // 2. Edit server name + description: single PATCH
        mock.lock().unwrap().recorded.clear();
        let res = run_ctx(&ctx, "editServer", &json!({ "name": "Harbour FM", "description": "Night broadcast" })).await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(mock.lock().unwrap().recorded.len(), 1, "editServer must be one request");
        assert_eq!(mock.lock().unwrap().recorded[0].target, "/api/v10/guilds/100");
        assert_eq!(mock.lock().unwrap().guild["name"], "Harbour FM");
        assert_eq!(mock.lock().unwrap().guild["description"], "Night broadcast");

        // 3. Create channel, edit channel (with slowmode + heading in ONE PATCH), reorder, delete
        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "createChannel", &json!({ "name": "requests", "voice": false })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1);

        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "editChannel", &json!({ "channelId": "201", "name": "lounge", "description": "Hang out", "nsfw": false, "slowmode": 30, "categoryId": "" })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1, "editChannel + category move must be one PATCH");
        let sent_body: Value = serde_json::from_str(&mock.lock().unwrap().recorded[0].body).unwrap();
        assert_eq!(sent_body["rate_limit_per_user"], 30);
        assert!(sent_body["parent_id"].is_null());

        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "createCategory", &json!({ "title": "Backstage" })).await.unwrap();
        run_ctx(&ctx, "renameCategory", &json!({ "categoryId": "200", "title": "Main Studio" })).await.unwrap();
        run_ctx(&ctx, "reorderChannels", &json!({ "positions": [{ "id": "200", "position": 1 }] })).await.unwrap();
        run_ctx(&ctx, "deleteCategory", &json!({ "categoryId": "200" })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 4, "one request per category click");

        // 4. Channel permission overwrite
        mock.lock().unwrap().recorded.clear();
        // A channel nothing is known of is refused before anything is sent: what is set there already would be lost.
        assert!(run_ctx(&ctx, "setChannelPermissions", &json!({ "channelId": "999", "roleId": "303", "allow": ["SEND_MESSAGES"], "deny": [] })).await.is_err());
        run_ctx(&ctx, "setChannelPermissions", &json!({ "channelId": "201", "roleId": "303", "allow": ["SEND_MESSAGES"], "deny": ["ATTACH_FILES"] })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1);
        assert_eq!(mock.lock().unwrap().recorded[0].method, "PUT");

        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "setChannelPermissions", &json!({ "channelId": "201", "roleId": "303", "allow": [], "deny": [] })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1);
        assert_eq!(mock.lock().unwrap().recorded[0].method, "DELETE");

        // 5. Roles: create, edit, permissions, reorder, delete
        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "createRole", &json!({ "name": "DJ" })).await.unwrap();
        run_ctx(&ctx, "editRole", &json!({ "roleId": "303", "name": "Stagehand", "colour": "#ff8800", "hoist": true })).await.unwrap();
        run_ctx(&ctx, "setRolePermissions", &json!({ "roleId": "303", "allow": ["VIEW_CHANNEL", "SEND_MESSAGES"] })).await.unwrap();
        run_ctx(&ctx, "reorderRoles", &json!({ "order": ["301", "302", "304", "303"] })).await.unwrap();
        run_ctx(&ctx, "deleteRole", &json!({ "roleId": "303" })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 5, "one request per role click");

        // 6. Bans: list (with limit) and unban
        let ban_list = run_ctx(&ctx, "bans", &json!({})).await.unwrap();
        assert_eq!(ban_list["bans"].as_array().unwrap().len(), 1);
        assert_eq!(ban_list["bans"][0]["name"], "Spam Account");
        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "unban", &json!({ "userId": "801" })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1);
        assert_eq!(mock.lock().unwrap().recorded[0].method, "DELETE");
        assert_eq!(mock.lock().unwrap().recorded[0].target, "/api/v10/guilds/100/bans/801");
        assert!(mock.lock().unwrap().bans.is_empty());

        // 7. Invites: list and revoke
        let inv = run_ctx(&ctx, "invites", &json!({})).await.unwrap();
        assert_eq!(inv["invites"][0]["code"], "harbour24");
        assert_eq!(inv["invites"][0]["link"], "https://discord.gg/harbour24");
        mock.lock().unwrap().recorded.clear();
        run_ctx(&ctx, "deleteInvite", &json!({ "code": "harbour24" })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1);
        assert_eq!(mock.lock().unwrap().recorded[0].target, "/api/v10/invites/harbour24");
        assert!(mock.lock().unwrap().invites.is_empty());

        // 8. Refresh overview so cached channel names reflect the rename, then read audit log.
        let refreshed = run_ctx(&ctx, "overview", &json!({})).await.unwrap();
        assert_eq!(refreshed["name"], "Harbour FM");
        let log = run_ctx(&ctx, "auditLog", &json!({})).await.unwrap();
        let entries = log["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["text"], "Robin banned Spam Account (Flooding links)");
        assert_eq!(entries[1]["text"], "Robin edited #lounge");

        handle.abort();
    }

    #[tokio::test]
    async fn moderator_is_held_to_own_permissions_and_role_position() {
        let (base, mock, handle) = start_standin(sample_mock()).await;
        let runtime = crate::runtime::Runtime::new();
        // User 20 holds only "Mod" (position 3: MANAGE_ROLES, BAN_MEMBERS, VIEW_AUDIT_LOG, SEND_MESSAGES).
        runtime.remember_discord_member("100", "20", &json!({ "roles": ["302"] }));
        let ctx = ManageCtx {
            account_id: "discord:20",
            user_id: "20",
            token: "tok-mod-standin",
            guild_id: "100",
            base: &base,
            client: reqwest::Client::new(),
            runtime: &runtime,
        };

        let ov = run_ctx(&ctx, "overview", &json!({})).await.unwrap();
        assert_eq!(ov["can"]["owner"], false);
        assert_eq!(ov["can"]["server"], false);
        assert_eq!(ov["can"]["channels"], false);
        assert_eq!(ov["can"]["roles"], true);
        assert_eq!(ov["can"]["bans"], true);
        assert_eq!(ov["can"]["audit"], true);
        assert_eq!(ov["can"]["invites"], true, "VIEW_AUDIT_LOG may list guild invites");
        assert_eq!(ov["can"]["revokeInvites"], false, "revoking requires MANAGE_GUILD or MANAGE_CHANNELS");

        let roles = ov["roles"].as_array().unwrap();
        let by_id = |id: &str| roles.iter().find(|r| r["id"] == id).unwrap();
        assert_eq!(by_id("301")["editable"], false, "Admin (pos 5) is above Mod (pos 3)");
        assert_eq!(by_id("302")["editable"], false, "Mod (pos 3) is own highest role");
        assert_eq!(by_id("304")["editable"], true, "BotRole (pos 2) is below Mod");
        assert_eq!(by_id("304")["deletable"], false, "managed role is not deletable");
        assert_eq!(by_id("303")["editable"], true, "Helper (pos 1) is below Mod");
        assert_eq!(by_id("303")["deletable"], true);

        // Forbidden writes are refused locally with ZERO HTTP requests sent!
        mock.lock().unwrap().recorded.clear();
        assert!(run_ctx(&ctx, "editServer", &json!({ "name": "Nope" })).await.is_err());
        assert!(run_ctx(&ctx, "createChannel", &json!({ "name": "nope" })).await.is_err());
        assert!(run_ctx(&ctx, "editRole", &json!({ "roleId": "301", "name": "Hijack" })).await.is_err());
        assert!(run_ctx(&ctx, "editRole", &json!({ "roleId": "302", "name": "Self" })).await.is_err());
        assert!(run_ctx(&ctx, "deleteRole", &json!({ "roleId": "304" })).await.is_err());
        assert!(run_ctx(&ctx, "setRolePermissions", &json!({ "roleId": "303", "allow": ["ADMINISTRATOR"] })).await.is_err());
        assert!(run_ctx(&ctx, "deleteInvite", &json!({ "code": "harbour24" })).await.is_err());
        assert_eq!(mock.lock().unwrap().recorded.len(), 0, "locally refused actions must send zero requests");

        // Permitted write on lower role succeeds with 1 request.
        run_ctx(&ctx, "editRole", &json!({ "roleId": "303", "name": "Crew" })).await.unwrap();
        assert_eq!(mock.lock().unwrap().recorded.len(), 1);

        handle.abort();
    }

    #[tokio::test]
    async fn captcha_and_mfa_stop_immediately_with_discord_com_button_and_no_retry() {
        let (base, mock, handle) = start_standin(sample_mock()).await;
        let runtime = crate::runtime::Runtime::new();
        runtime.remember_discord_member("100", "10", &json!({ "roles": [] }));
        let ctx = ManageCtx {
            account_id: "discord:10-ch",
            user_id: "10",
            token: "tok-challenge-standin",
            guild_id: "100",
            base: &base,
            client: reqwest::Client::new(),
            runtime: &runtime,
        };
        run_ctx(&ctx, "overview", &json!({})).await.unwrap();

        // Captcha on editServer
        mock.lock().unwrap().recorded.clear();
        mock.lock().unwrap().next_override = Some((
            400,
            r#"{"captcha_key":["captcha-required"],"captcha_sitekey":"k","captcha_service":"hcaptcha"}"#.into(),
        ));
        let cap = run_ctx(&ctx, "editServer", &json!({ "name": "New Name" })).await.unwrap();
        assert_eq!(cap["ok"], false);
        assert_eq!(cap["blocked"], "captcha");
        assert_eq!(cap["url"], "https://discord.com/channels/100");
        assert!(cap["message"].as_str().unwrap().contains("discord.com"));
        assert_eq!(mock.lock().unwrap().recorded.len(), 1, "never retried after captcha");

        // MFA 401 on deleteChannel
        mock.lock().unwrap().recorded.clear();
        mock.lock().unwrap().next_override = Some((
            401,
            r#"{"message":"Two factor is required for this operation","code":60003,"mfa":{"ticket":"t","methods":[{"type":"totp"}]}}"#.into(),
        ));
        let mfa = run_ctx(&ctx, "deleteChannel", &json!({ "channelId": "201" })).await.unwrap();
        assert_eq!(mfa["ok"], false);
        assert_eq!(mfa["blocked"], "mfa");
        assert_eq!(mfa["url"], "https://discord.com/channels/100");
        assert!(mfa["message"].as_str().unwrap().contains("two-factor"));
        assert_eq!(mock.lock().unwrap().recorded.len(), 1, "never retried after MFA");
        assert!(!super::super::http::token_is_halted("tok-challenge-standin"), "MFA 401 must not halt token");

        handle.abort();
    }
}
