//! Servers: their channels, their roles, and what this account may do.
//!
//! The permission arithmetic here is Discord's own and is done locally on
//! purpose: a channel this account cannot see must not be registered as a
//! buffer at all, and asking the API per channel would be one request per
//! channel per connect.

use crate::net::body::Bounded as _;
use super::*;

/// Makes an invite to a conversation, and returns the link.
///
/// The three options are Discord's own, and the defaults are its defaults: a
/// day, unlimited uses, and full membership. Zero means "never" for the
/// expiry and "no limit" for the uses, which is Discord's convention and not
/// this client's - it is passed through rather than translated, so what the
/// official client offers is what is offered here.
///
/// Works for a group DM as well as a guild channel. Discord treats both as a
/// channel somebody can be invited to, and so does this.
pub async fn create_invite(
    state: &AppState,
    account_id: &str,
    buffer_id: &str,
    max_age: i64,
    max_uses: i64,
    temporary: bool,
) -> Result<Value> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let channel_id = state
        .runtime
        .get_discord_channel(buffer_id)
        .context("no known Discord channel for this conversation")?;
    let resp = send_write(
        http_client_for(&cfg.token)
            .post(format!("{API_BASE}/channels/{channel_id}/invites"))
            .header("Authorization", &cfg.token)
            .json(&json!({
                "max_age": max_age,
                "max_uses": max_uses,
                "temporary": temporary,
            })),
    )
    .await
    .context("making an invite")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, "making an invite"));
    }
    let answer: Value = resp.read_json().await.context("reading the invite back")?;
    // The code is what Discord returns; the link is what a person pastes,
    // and building it here means every caller does not have to know the
    // domain. `discord.gg` rather than `discord.com/invite` because that is
    // the short form the official client copies.
    let code = answer["code"].as_str().context("Discord made an invite with no code in it")?;
    Ok(json!({ "invite": format!("https://discord.gg/{code}") }))
}

/// What the banner says where a channel's message box would be, when the account may read but not write.
pub(super) const NO_SEND_PERMISSION: &str = "You do not have permission to send messages in this channel.";

pub(super) const PERM_ADMINISTRATOR: u64 = 1 << 3;

pub(super) const PERM_MANAGE_CHANNELS: u64 = 1 << 4;

pub(super) const PERM_MANAGE_GUILD: u64 = 1 << 5;

pub(super) const PERM_VIEW_AUDIT_LOG: u64 = 1 << 7;

pub(super) const PERM_VIEW_CHANNEL: u64 = 1 << 10;

pub(super) const PERM_SEND_MESSAGES: u64 = 1 << 11;

pub(super) const PERM_MANAGE_MESSAGES: u64 = 1 << 13;

pub(super) const PERM_KICK_MEMBERS: u64 = 1 << 1;

pub(super) const PERM_BAN_MEMBERS: u64 = 1 << 2;

pub(super) const PERM_MUTE_MEMBERS: u64 = 1 << 22;

pub(super) const PERM_DEAFEN_MEMBERS: u64 = 1 << 23;

pub(super) const PERM_MOVE_MEMBERS: u64 = 1 << 24;

pub(super) const PERM_MANAGE_ROLES: u64 = 1 << 28;

/// Discord's own name for putting somebody in timeout.
pub(super) const PERM_MODERATE_MEMBERS: u64 = 1 << 40;

pub(super) fn parse_perm(v: &Value) -> u64 {
    v.as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0)
}

/// This account's own role ids in `guild`. Discord conveniently includes
/// just the requesting user's own member object in a guild's `members`
/// array for user-account gateway sessions - confirmed live (a guild with
/// hundreds of real members still returned a `members` array of length 1,
/// containing exactly our own entry). The REST fallback covers whatever
/// case that isn't true for (large guilds are the only documented one,
/// though not one observed during development).
/// The rules a server wants agreed to before letting somebody speak.
///
/// Returned as Discord gives it - a version, a description, and the fields of
/// the form, of which the one that matters is the TERMS field carrying the
/// rules themselves. Handed over rather than interpreted here, so what is
/// shown is what the server actually wrote.
pub async fn member_verification(state: &AppState, account_id: &str, guild_id: &str) -> Result<Value> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let resp = http_client_for(&cfg.token)
        .get(format!("{API_BASE}/guilds/{guild_id}/member-verification"))
        .header("Authorization", &cfg.token)
        .send_paced()
        .await
        .context("asking Discord for this server's rules")?;
    let status = resp.status();
    let text = resp.read_text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("{}", discord_error_text(status, &text, "reading this server's rules"));
    }
    serde_json::from_str(&text).context("parsing this server's rules")
}

/// The form's fields with the answers filled in: the rules are agreed to, and every other field takes what the person
/// gave for it (their text, or the number of the choice), by its place in the form. A field nobody answered is sent
/// without a response, which Discord accepts only where the server did not require one.
pub fn responses_for(form: &Value, answers: &[Value]) -> Vec<Value> {
    form["form_fields"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, f)| {
            let mut field = f.clone();
            if f["field_type"] == "TERMS" {
                field["response"] = Value::Bool(true);
            } else if let Some(answer) = answers.get(i).filter(|a| !a.is_null()) {
                field["response"] = answer.clone();
            }
            field
        })
        .collect()
}

/// Agrees to them, which is what lifts the gate.
///
/// The form is fetched again rather than taken from the caller: what is
/// agreed to has to be what the server is currently asking, and a version
/// captured when the dialog opened may not still be it. Every field is
/// returned as sent with its response set - Discord rejects a form that has
/// been reshaped, and it is the server's form, not ours to edit.
pub async fn accept_member_verification(state: &AppState, account_id: &str, guild_id: &str, answers: &[Value]) -> Result<()> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let form = member_verification(state, account_id, guild_id).await?;
    let version = form["version"].clone();
    let fields = responses_for(&form, answers);

    let resp = send_write(
        http_client_for(&cfg.token)
        .put(format!("{API_BASE}/guilds/{guild_id}/requests/@me"))
        .header("Authorization", &cfg.token)
        .json(&json!({ "version": version, "form_fields": fields }))
        )
    .await
        .context("agreeing to this server's rules")?;
    let status = resp.status();
    let text = resp.read_text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("{}", discord_error_text(status, &text, "agreeing to this server's rules"));
    }
    // Discord announces the lifted gate with GUILD_MEMBER_UPDATE, which this
    // client does not listen for - so the group is corrected here instead,
    // otherwise the notice would sit there until the next connection.
    state.runtime.clear_discord_guild_pending(state, account_id, guild_id);
    Ok(())
}

/// Reads a guild again and makes the channel list match what it says.
///
/// The list is otherwise built once, at connect, and never revisited - so it
/// drifted from reality in every direction. A channel added by an operator
/// never appeared; one deleted stayed; agreeing to a server's rules opened
/// everything at once and showed none of it; and a permission change that
/// took access away left the channel sitting there until the next restart,
/// which is the worst of the four, since it looks like a channel you can
/// read and cannot.
///
/// Authoritative in both directions, which is the point: what the guild now
/// says is visible is added, and anything held for this guild that it no
/// longer lists - deleted, or no longer permitted - is taken away.
///
/// Two requests, since a guild's channels do not come with it.
pub(super) fn resync_guild(state: &AppState, config: &DiscordAccountConfig, guild_id: &str, inbox: &ResyncSender) {
    // A burst - one event per channel while a server is rearranged - becomes
    // one pass and at most one more that sees the settled result.
    if !state.runtime.try_start_guild_resync(&guild_group_id(&config.account_id(), guild_id)) {
        return;
    }
    spawn_guild_fetch(state.clone(), config.clone(), guild_id.to_string(), inbox.clone());
}

/// A guild read back over REST, for the gateway loop to apply: the guild id,
/// and what was read (`None` when it could not be).
pub(super) type ResyncResult = (String, Option<Value>);
pub(super) type ResyncSender = tokio::sync::mpsc::UnboundedSender<ResyncResult>;

/// Where a connection's guild re-reads come back to. The reading happens in
/// a task of its own, never on the gateway loop: three paced requests can
/// wait out a rate limit for a minute or more, and a loop waiting on them is
/// not reading the socket - heartbeat acks included, so the connection was
/// declared zombied and dropped every minute or two.
///
/// Dropped with its connection. Anything read but not yet applied, or still
/// being read, gives its claim back so the next connection can read it again.
pub(super) struct ResyncInbox {
    pub(super) rx: tokio::sync::mpsc::UnboundedReceiver<ResyncResult>,
    state: AppState,
    account_id: String,
}

impl ResyncInbox {
    pub(super) fn new(state: &AppState, account_id: &str) -> (ResyncSender, Self) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (tx, ResyncInbox { rx, state: state.clone(), account_id: account_id.to_string() })
    }
}

impl Drop for ResyncInbox {
    fn drop(&mut self) {
        // Closed first, so a read finishing after this fails to send and
        // gives its own claim back; what was sent before is drained here.
        self.rx.close();
        while let Ok((guild_id, _)) = self.rx.try_recv() {
            self.state.runtime.finish_guild_resync(&guild_group_id(&self.account_id, &guild_id));
        }
    }
}

fn spawn_guild_fetch(state: AppState, config: DiscordAccountConfig, guild_id: String, inbox: ResyncSender) {
    tokio::spawn(async move {
        let snapshot = fetch_guild_snapshot(&config, &guild_id).await;
        if let Err(tokio::sync::mpsc::error::SendError((guild_id, _))) = inbox.send((guild_id, snapshot)) {
            state.runtime.finish_guild_resync(&guild_group_id(&config.account_id(), &guild_id));
        }
    });
}

/// Applies a re-read guild on the gateway loop, then reads it once more if
/// anything about it changed while it was being read.
pub(super) async fn finish_guild_resync(
    state: &AppState,
    config: &DiscordAccountConfig,
    result: ResyncResult,
    channel_map: &mut HashMap<String, (String, String)>,
    guild_context: &mut HashMap<String, Value>,
    persist: &mut super::session_store::SessionFile,
    inbox: &ResyncSender,
) {
    let (guild_id, snapshot) = result;
    // A guild left while it was being read is not put back.
    if let Some(guild) = snapshot.filter(|_| guild_context.contains_key(&guild_id)) {
        apply_guild_snapshot(state, config, &guild_id, guild, channel_map, guild_context, persist).await;
    }
    if state.runtime.finish_guild_resync(&guild_group_id(&config.account_id(), &guild_id)) {
        resync_guild(state, config, &guild_id, inbox);
    }
}

/// Merges authoritative fields from a REST guild resync into an existing
/// cached guild snapshot, keeping gateway-only fields (`voice_states`,
/// `threads`, `stage_instances`, `presences`) that REST does not return.
pub(super) fn merge_guild_snapshot(existing: &mut Value, refreshed: &Value) {
    let Some(dst) = existing.as_object_mut() else { return };
    let Some(src) = refreshed.as_object() else { return };
    for key in ["channels", "roles", "name", "owner_id", "emojis", "stickers"] {
        if let Some(v) = src.get(key) {
            if !v.is_null() {
                dst.insert(key.to_string(), v.clone());
            }
        }
    }
    if let Some(icon) = src.get("icon") {
        dst.insert("icon".to_string(), icon.clone());
    }
    if let Some(src_members) = src.get("members").and_then(Value::as_array) {
        let dst_members = dst.entry("members").or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = dst_members.as_array_mut() {
            for m in src_members {
                let uid = m["user"]["id"].as_str().or_else(|| m["user_id"].as_str());
                if let Some(uid) = uid {
                    if let Some(slot) = list.iter_mut().find(|e| e["user"]["id"].as_str() == Some(uid) || e["user_id"].as_str() == Some(uid)) {
                        *slot = m.clone();
                    } else {
                        list.push(m.clone());
                    }
                }
            }
        }
    }
}

/// Whether a `CHANNEL_UPDATE` changed anything that affects visibility,
/// category placement, ordering, or channel kind - as opposed to an in-place
/// metadata edit like topic, slowmode, or `last_message_id`.
pub(super) fn channel_structure_changed(prev: Option<&Value>, next: &Value) -> bool {
    let Some(prev) = prev else { return true };
    prev.get("permission_overwrites") != next.get("permission_overwrites")
        || prev.get("parent_id") != next.get("parent_id")
        || prev.get("position") != next.get("position")
        || prev.get("type") != next.get("type")
        || prev.get("name") != next.get("name")
}

/// Removes any buffer belonging to `guild_id` that is no longer in `visible`
/// (deleted, hidden by a permission or role change, or restored from the last
/// run's layout and no longer permitted).
pub(super) fn prune_guild_buffers(
    state: &AppState,
    account_id: &str,
    guild_id: &str,
    visible: &std::collections::HashSet<String>,
    channel_map: &mut HashMap<String, (String, String)>,
) {
    let group_id = guild_group_id(account_id, guild_id);
    let mut to_remove: Vec<(String, Option<String>)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for buffer_id in state.runtime.discord_buffers_in_guild(account_id, guild_id) {
        let channel_id = state.runtime.get_discord_channel(&buffer_id);
        if channel_id.as_deref().is_some_and(|cid| visible.contains(cid)) {
            continue;
        }
        if seen.insert(buffer_id.clone()) {
            to_remove.push((buffer_id, channel_id));
        }
    }

    for buf in state.runtime.list_buffers() {
        if buf.account_id != account_id || buf.group_id.as_deref() != Some(group_id.as_str()) {
            continue;
        }
        let channel_id = state.runtime.get_discord_channel(&buf.id);
        if channel_id.as_deref().is_some_and(|cid| visible.contains(cid)) {
            continue;
        }
        if seen.insert(buf.id.clone()) {
            to_remove.push((buf.id, channel_id));
        }
    }

    for (buffer_id, channel_id) in to_remove {
        if let Some(cid) = channel_id {
            channel_map.remove(&cid);
        }
        state.runtime.remove_buffer(state, &buffer_id);
    }
}

/// The guild, its channels and this account's membership, read over REST.
/// The membership is read here rather than left to `register_guild_channels`
/// to look up, so that applying the result never waits on the network.
async fn fetch_guild_snapshot(config: &DiscordAccountConfig, guild_id: &str) -> Option<Value> {
    let fetch = |path: String| async move {
        let resp = http_client_for(&config.token)
            .get(format!("{API_BASE}/{path}"))
            .header("Authorization", &config.token)
            .send_paced()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.read_json::<Value>().await.ok()
    };
    let (Some(mut guild), Some(channels), Some(mut me)) = (
        fetch(format!("guilds/{guild_id}")).await,
        fetch(format!("guilds/{guild_id}/channels")).await,
        fetch(format!("users/@me/guilds/{guild_id}/member")).await,
    ) else {
        tracing::debug!("discord: could not re-read guild {guild_id}");
        return None;
    };
    if guild["id"].as_str() != Some(guild_id) {
        tracing::debug!("discord: guild {guild_id} returned unexpected payload");
        return None;
    }
    let Some(list) = channels.as_array().cloned() else {
        tracing::debug!("discord: guild {guild_id} returned no channel list");
        return None;
    };
    guild["channels"] = Value::Array(list);
    if me["user"]["id"].is_null() {
        me["user"] = json!({ "id": config.user_id });
    }
    guild["members"] = json!([me]);
    Some(guild)
}

async fn apply_guild_snapshot(
    state: &AppState,
    config: &DiscordAccountConfig,
    guild_id: &str,
    mut guild: Value,
    channel_map: &mut HashMap<String, (String, String)>,
    guild_context: &mut HashMap<String, Value>,
    persist: &mut super::session_store::SessionFile,
) {
    let account_id = config.account_id();
    // Carry known threads forward so active threads under still-visible
    // channels survive a resync, while threads under hidden channels are
    // dropped because their parent is no longer visible.
    if let Some(existing) = guild_context.get(guild_id) {
        if let Some(threads) = existing.get("threads").filter(|t| t.is_array()) {
            guild["threads"] = threads.clone();
        }
    }

    // Adds whatever is newly visible and reports everything it judged
    // visible - which is what tells a channel still ours to read from one
    // that merely used to be, a difference channel_map cannot make since it
    // remembers what was registered rather than what is permitted.
    let visible = register_guild_channels(state, config, &guild, channel_map).await;
    announce_voice_membership(state, &account_id, Some(guild_id), None);
    mutes::apply(state, &account_id);

    // Anything this guild used to have and no longer offers. Deleted, or
    // still there and no longer ours to read - which look the same from
    // here and want the same answer.
    prune_guild_buffers(state, &account_id, guild_id, &visible, channel_map);

    // Keep guild_context and the persisted session snapshot in sync with the
    // refreshed guild, channels, roles, and own membership so a resumed
    // restart does not replay stale permissions.
    if let Some(me) = state.runtime.discord_member(guild_id, &config.user_id) {
        let mut me = me;
        if me["user"]["id"].is_null() {
            me["user"] = json!({ "id": config.user_id });
        }
        guild["members"] = json!([me]);
    }
    match guild_context.get_mut(guild_id) {
        Some(existing) => merge_guild_snapshot(existing, &guild),
        None => {
            guild_context.insert(guild_id.to_string(), guild.clone());
        }
    }
    persist.guild_sync(guild_id, &guild);
}

/// This account's own member object out of READY's `merged_members`, which lists, for each guild in the order READY
/// names them, the account's own membership of it (with a `user_id` where a member elsewhere has a `user`). Handed to
/// `register_guild_channels` inside the guild's own payload, where it is looked for first, so that a guild whose
/// payload leaves the account out costs no request of its own - one request a guild, at every fresh login, was the
/// alternative.
pub(super) fn guild_with_own_member(guild: &Value, merged: Option<&Value>, user_id: &str) -> Option<Value> {
    let has = |list: &Value| list.as_array().is_some_and(|l| l.iter().any(|m| m["user"]["id"].as_str() == Some(user_id)));
    if has(&guild["members"]) {
        return None;
    }
    let mut me = merged?
        .as_array()?
        .iter()
        .find(|m| m["user_id"].as_str() == Some(user_id) || m["user"]["id"].as_str() == Some(user_id))?
        .clone();
    if me["user"]["id"].is_null() {
        me["user"] = json!({ "id": user_id });
    }
    let mut guild = guild.clone();
    match guild["members"].as_array_mut() {
        Some(list) => list.push(me),
        None => guild["members"] = json!([me]),
    }
    Some(guild)
}

/// This account's own membership of a guild.
///
/// From the payload when it is there, and asked for when it is not. The
/// gateway does not promise our own member object in GUILD_CREATE - which is
/// exactly what made the first attempt at reading the screening flag below
/// report every server as ungated: it read the payload only, found nothing,
/// and took nothing to mean no.
///
/// Fetched once and read twice, since roles and the screening flag both live
/// here and asking separately would be two round trips for one answer.
pub(super) async fn own_member(config: &DiscordAccountConfig, guild: &Value) -> Option<Value> {
    if let Some(members) = guild["members"].as_array() {
        if let Some(me) = members.iter().find(|m| m["user"]["id"].as_str() == Some(config.user_id.as_str())) {
            return Some(me.clone());
        }
    }
    // /users/@me/guilds/{id}/member, not /guilds/{id}/members/@me. The
    // latter is a bot endpoint: given a user token it reads "@me" as a
    // literal id and answers 400 every time, so the fallback here silently
    // never worked - which is why a gated server reported as ungated even
    // after the lookup was added. Confirmed against both endpoints with a
    // live account behind a gate.
    let guild_id = guild["id"].as_str()?;
    let resp = http_client_for(&config.token)
        .get(format!("{API_BASE}/users/@me/guilds/{guild_id}/member"))
        .header("Authorization", &config.token)
        .send_paced()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::debug!("discord: no member object for guild {guild_id}: HTTP {}", resp.status());
        return None;
    }
    resp.read_json::<Value>().await.ok()
}

/// Whether this account has joined the guild but cannot speak in it yet.
///
/// Discord calls it membership screening: a server can require agreement to
/// its rules first, and a member sits `pending` until they give it. Without
/// reading this the client has no idea why a channel refuses everything typed
/// into it - the send simply fails, with an error about permissions that
/// names no cause.
///
/// Absent means not pending, which is the ordinary case and the safe
/// assumption: claiming a gate that is not there would put a notice above
/// every composer for no reason.
pub(super) fn member_is_pending(member: Option<&Value>) -> bool {
    member.and_then(|m| m["pending"].as_bool()).unwrap_or(false)
}

pub(super) fn member_role_ids(member: Option<&Value>) -> Vec<String> {
    member
        .and_then(|m| m["roles"].as_array())
        .map(|r| r.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// Discord's documented permission-overwrite algorithm: base permissions
/// (bitwise OR of @everyone's permissions and every role the member has),
/// then the channel's @everyone overwrite, then the union of the member's
/// own role overwrites, then a member-specific overwrite if one exists -
/// each layer applied as `(perms & !deny) | allow`, in that exact order.
/// The guild owner and anyone with ADMINISTRATOR short-circuit to "sees
/// everything," bypassing overwrites entirely, same as Discord's own
/// clients - the owner bypass matters even for an otherwise-roleless
/// owner account (confirmed live: missed 3 channels in a server this
/// account owns outright before this was added).
#[allow(clippy::too_many_arguments)]
pub(super) fn channel_permissions(is_owner: bool, guild_id: &str, roles: &[Value], member_role_ids: &[String], user_id: &str, channel: &Value) -> u64 {
    if is_owner {
        return u64::MAX;
    }
    let mut base: u64 = 0;
    for role in roles {
        let role_id = role["id"].as_str().unwrap_or("");
        if role_id == guild_id || member_role_ids.iter().any(|r| r == role_id) {
            base |= parse_perm(&role["permissions"]);
        }
    }
    if base & PERM_ADMINISTRATOR != 0 {
        return u64::MAX;
    }

    let mut perms = base;
    let empty = Vec::new();
    let overwrites = channel["permission_overwrites"].as_array().unwrap_or(&empty);

    if let Some(ow) = overwrites.iter().find(|o| o["type"].as_i64() == Some(0) && o["id"].as_str() == Some(guild_id)) {
        perms = (perms & !parse_perm(&ow["deny"])) | parse_perm(&ow["allow"]);
    }

    let mut role_allow = 0u64;
    let mut role_deny = 0u64;
    for ow in overwrites {
        if ow["type"].as_i64() == Some(0) {
            let id = ow["id"].as_str().unwrap_or("");
            if id != guild_id && member_role_ids.iter().any(|r| r == id) {
                role_allow |= parse_perm(&ow["allow"]);
                role_deny |= parse_perm(&ow["deny"]);
            }
        }
    }
    perms = (perms & !role_deny) | role_allow;

    if let Some(ow) = overwrites.iter().find(|o| o["type"].as_i64() == Some(1) && o["id"].as_str() == Some(user_id)) {
        perms = (perms & !parse_perm(&ow["deny"])) | parse_perm(&ow["allow"]);
    }

    perms
}

/// Whether this account may see a channel at all.
#[allow(clippy::too_many_arguments)]
pub(super) fn can_view_channel(is_owner: bool, guild_id: &str, roles: &[Value], member_role_ids: &[String], user_id: &str, channel: &Value) -> bool {
    channel_permissions(is_owner, guild_id, roles, member_role_ids, user_id, channel) & PERM_VIEW_CHANNEL != 0
}

/// Whether it may also write there. A channel can be read by everybody and
/// written by almost nobody - rules, announcements - and showing a message box
/// that every send is refused from is a worse answer than saying so.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(super) fn can_send_in_channel(is_owner: bool, guild_id: &str, roles: &[Value], member_role_ids: &[String], user_id: &str, channel: &Value) -> bool {
    channel_permissions(is_owner, guild_id, roles, member_role_ids, user_id, channel) & PERM_SEND_MESSAGES != 0
}

/// Gives a channel's conversation its new name, after the channel or its server got one, with what was said in it. A
/// window that has it open follows it there.
pub(super) fn rename_channel(state: &AppState, account_id: &str, channel_id: &str, old_name: &str, new_name: &str) {
    let (old_id, new_id) = (crate::model::buffer_id(account_id, old_name), crate::model::buffer_id(account_id, new_name));
    // Discord lets channels share a name, and here they then share a conversation: one that is another channel's by now
    // is left alone, and what was said in this one is not put among another's.
    if old_name == new_name || state.runtime.get_discord_channel(&old_id).is_some_and(|c| c != channel_id) {
        return;
    }
    if state.runtime.get_buffer(&new_id).is_some() {
        state.runtime.remove_buffer(state, &old_id);
        return;
    }
    // Known before the window hears of the new name, as it asks for the conversation at once.
    state.runtime.set_discord_channel(state, &new_id, channel_id);
    if let Some(guild) = state.runtime.get_discord_guild(&old_id) {
        state.runtime.set_discord_guild(&new_id, &guild);
    }
    state.runtime.rename_buffer(state, account_id, old_name, new_name, "channel");
}

/// Keeps a guild's cached `channels` array in sync with a live `CHANNEL_CREATE`
/// or `CHANNEL_UPDATE` dispatch, replacing the channel with the same id or
/// appending it when new.
pub(super) fn upsert_guild_channel(guild: &mut Value, channel: Value) {
    let Some(id) = channel["id"].as_str().map(str::to_string) else { return };
    match guild["channels"].as_array_mut() {
        Some(list) => {
            if let Some(slot) = list.iter_mut().find(|c| c["id"].as_str() == Some(id.as_str())) {
                *slot = channel;
            } else {
                list.push(channel);
            }
        }
        None => guild["channels"] = Value::Array(vec![channel]),
    }
}

/// Drops a deleted channel from a guild's cached `channels` array, reporting
/// whether anything was actually removed.
pub(super) fn remove_guild_channel(guild: &mut Value, channel_id: &str) -> bool {
    let Some(list) = guild["channels"].as_array_mut() else { return false };
    let before = list.len();
    list.retain(|c| c["id"].as_str() != Some(channel_id));
    list.len() != before
}

/// Where each of a guild's channels goes in its list: the heading it is under, and its place, in one numbering for
/// every kind of channel.
///
/// As Discord draws it. The channels under no heading come first, then the headings in their order; under each, the
/// text channels (and announcements, forums and media) come before the voice channels and stages, whatever their
/// positions say, and each of the two goes by position. Where two positions are the same the older channel is first.
/// There is room after each for the threads under it (`register_thread`).
fn channel_places(channels: &[Value]) -> HashMap<String, (Option<String>, i64)> {
    let by_position = |c: &&Value| (c["position"].as_i64().unwrap_or(0), c["id"].as_str().and_then(|i| i.parse::<u64>().ok()).unwrap_or(0));
    let mut headings: Vec<&Value> = channels.iter().filter(|c| c["type"].as_i64() == Some(4)).collect();
    headings.sort_by_key(by_position);
    let mut rest: Vec<&Value> = channels.iter().filter(|c| c["type"].as_i64() != Some(4)).collect();
    rest.sort_by_key(by_position);
    let mut out = HashMap::new();
    let mut before: HashMap<(i64, bool), i64> = HashMap::new();
    for channel in rest {
        let Some(id) = channel["id"].as_str() else { continue };
        let heading = channel["parent_id"].as_str().and_then(|p| headings.iter().position(|h| h["id"].as_str() == Some(p)));
        let band = heading.map_or(0, |at| at as i64 + 1);
        let voice = is_voice(channel);
        let nth = before.entry((band, voice)).or_default();
        // A guild has at most 500 channels, so neither half of a heading's run reaches the next.
        let place = band * 10_000 + if voice { 5_000 } else { 0 } + *nth * 10;
        *nth += 1;
        out.insert(id.to_string(), (heading.map(|at| headings[at]["name"].as_str().unwrap_or("category").to_string()), place));
    }
    out
}

/// A voice channel (type 2) or a stage (type 13).
fn is_voice(channel: &Value) -> bool {
    matches!(channel["type"].as_i64(), Some(2) | Some(13))
}

/// The voice and stage channels in `channels` that this account may see, in the order they are listed.
pub(super) fn collect_voice_channels(
    channels: &[Value],
    is_owner: bool,
    guild_id: &str,
    roles: &[Value],
    member_role_ids: &[String],
    user_id: &str,
) -> Vec<crate::runtime::VoiceChannelEntry> {
    let places = channel_places(channels);
    let mut listed: Vec<crate::runtime::VoiceChannelEntry> = channels
        .iter()
        .filter(|c| is_voice(c))
        .filter(|c| can_view_channel(is_owner, guild_id, roles, member_role_ids, user_id, c))
        .filter_map(|c| {
            let id = c["id"].as_str()?.to_string();
            let (category, position) = places.get(&id).cloned()?;
            Some(crate::runtime::VoiceChannelEntry {
                id,
                name: c["name"].as_str().unwrap_or("voice").to_string(),
                user_limit: c["user_limit"].as_u64().unwrap_or(0),
                stage: c["type"].as_i64() == Some(13),
                category,
                position,
            })
        })
        .collect();
    listed.sort_by_key(|c| c.position);
    listed
}

/// Shared by both READY's embedded `guilds` array and live GUILD_CREATE
/// dispatches - same per-guild JSON shape either way (id, name, channels,
/// roles, members). A guild with no `channels` array (an "unavailable"
/// stub, or a guild Discord genuinely didn't include full data for) is a
/// harmless no-op. Channels this account can't VIEW_CHANNEL are silently
/// skipped rather than turned into buffers - Discord's own channel list
/// includes every channel in the guild regardless of the requester's
/// access, so without this check, private/role-gated channels the account
/// has no business seeing would show up right alongside ones it can.
/// Returns the channels this account may currently see, so a caller
/// rebuilding a guild can tell "still there" from "no longer ours to read"
/// without repeating the permission reasoning that happens here.
pub(super) async fn register_guild_channels(state: &AppState, config: &DiscordAccountConfig, guild: &Value, channel_map: &mut HashMap<String, (String, String)>) -> std::collections::HashSet<String> {
    let mut visible = std::collections::HashSet::new();
    let Some(channels) = guild["channels"].as_array() else { return visible };
    let Some(guild_id) = guild["id"].as_str() else { return visible };
    let guild_name = guild["name"].as_str().unwrap_or("guild").to_string();
    let roles = guild["roles"].as_array().cloned().unwrap_or_default();
    let is_owner = guild["owner_id"].as_str() == Some(config.user_id.as_str());
    // Only worth the (possible REST) round-trip if it'll actually be used.
    // One lookup for both facts. The screening flag is wanted for every
    // guild, owned or not, so this no longer skips the fetch for an owner
    // the way the roles-only version could.
    let me = own_member(config, guild).await;
    let own_roles = member_role_ids(me.as_ref());
    // What the server asks of its members, and what the account is to it: see rules.
    super::send_guard::note_guild(&config.account_id(), guild, &config.user_id);
    super::send_guard::note_member(state, &config.account_id(), guild_id, me.as_ref());
    // The account may not have spoken here: see send_guard. Begun before any channel is registered, so they open locked.
    super::send_guard::open_guild(state, config, guild);


    // Kept where every path that registers a guild passes, rather than in the
    // GUILD_CREATE arm alone: for this kind of account Discord sends the
    // guilds inside READY and GUILD_CREATE never fires, so everything that
    // needed the roles - who may moderate here, which roles can be mentioned -
    // was asking an empty table and quietly getting "nobody" and "none".
    state.runtime.set_discord_guild_roles(guild_id, roles.clone());
    if let Some(owner_id) = guild["owner_id"].as_str() {
        state.runtime.set_discord_guild_owner(guild_id, owner_id);
    }
    // Our own membership, which is where our roles here come from. Fetched
    // just above for the permission check; remembered so an RPC asked later
    // does not have to fetch it again.
    if let Some(me) = &me {
        state.runtime.remember_discord_member(guild_id, &config.user_id, me);
    }
    // An owner sees everything regardless, so the permission check is handed
    // an empty list rather than spending the lookup - but the baseline above
    // wants the real ones either way.
    let member_role_ids = if is_owner { Vec::new() } else { own_roles.clone() };
    let is_pending = member_is_pending(me.as_ref());
    let account_id = config.account_id();
    let mut new_channels: Vec<(String, String)> = Vec::new();

    // Type 2 is a voice channel and 13 a stage, which is joined the same way
    // and listened to from the audience. Recorded rather than made into
    // buffers - there is no conversation to show - so a client can list them
    // and join.
    let voice = collect_voice_channels(channels, is_owner, guild_id, &roles, &member_role_ids, &config.user_id);
    // A stage already live when we connect: its topic is in the guild
    // payload, and no STAGE_INSTANCE_CREATE will come for it.
    for stage in guild["stage_instances"].as_array().into_iter().flatten() {
        if let Some(channel) = stage["channel_id"].as_str() {
            state.runtime.set_discord_stage_topic(&config.account_id(), channel, stage["topic"].as_str());
        }
    }
    let voice_changed = state.runtime.set_discord_voice_channels(&account_id, guild_id, voice);

    // Whatever the guild told us about who its people are. Recorded before
    // the voice states below, so anyone already in a channel has a name.
    for m in guild["members"].as_array().into_iter().flatten() {
        if let Some(user_id) = m["user"]["id"].as_str() {
            let nick = m["nick"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| m["user"]["global_name"].as_str().filter(|s| !s.is_empty()))
                .or_else(|| m["user"]["username"].as_str());
            if let Some(nick) = nick {
                state.runtime.remember_discord_name(&account_id, user_id, nick);
            }
        }
    }

    // Who is already in them. This arrives once, with the guild; everything
    // after is VOICE_STATE_UPDATE.
    for vs in guild["voice_states"].as_array().into_iter().flatten() {
        if let (Some(user_id), Some(channel_id)) = (vs["user_id"].as_str(), vs["channel_id"].as_str()) {
            state.runtime.set_discord_voice_presence(
                &account_id,
                user_id,
                Some(channel_id),
                voice_member_name(vs),
                voice_member_avatar(vs).as_deref(),
                crate::runtime::VoiceFlags::from_voice_state(vs),
            );
        }
    }

    // Which voice channels there are, and where: said when it changes, as who is in them is. A window open on this guild
    // since before the account connected has asked already, and was told there were none.
    if voice_changed {
        announce_voice_membership(state, &account_id, Some(guild_id), None);
    }

    // The guild's own rail entry. Registered before its channels so a
    // frontend never briefly sees a buffer pointing at a group it has not
    // heard of. Its place is where it already is, until `folders::place`
    // puts the account's servers in the order kept on Discord.
    let group_id = guild_group_id(&account_id, guild_id);
    // Remembered separately from the flag below, which is about what to
    // show: this is what says the channel list will need rebuilding when the
    // gate lifts, and it has to outlive the flag being cleared.
    state.runtime.note_discord_gated(&group_id, is_pending);
    // The roles we have right now, as the baseline a later change is judged
    // against. Set here because this is where they are known: leaving the
    // first member update to establish it meant that update - which is very
    // often the role grant somebody has just gone and earned - was read as
    // "nothing to compare with" and swallowed.
    state.runtime.set_discord_own_roles(&group_id, own_roles.clone());
    state.runtime.upsert_buffer_group(
        state,
        crate::model::BufferGroup {
            id: group_id.clone(),
            account_id: account_id.clone(),
            service: "discord".to_string(),
            kind: "guild".to_string(),
            name: guild_name.clone(),
            // Filled in by the background fetch below once it lands; the rail
            // shows initials until then rather than waiting on the network.
            icon_url: cached_guild_icon(guild_id, guild["icon"].as_str()).await,
            position: state.runtime.get_buffer_group(&group_id).map_or(0, |g| g.position),
            // Joined, but not yet able to speak: a server with membership
            // screening turned on leaves a new member pending until they
            // agree to its rules.
            pending: is_pending,
        },
    );
    cache_guild_icon(
        state.clone(),
        account_id.clone(),
        guild_id.to_string(),
        guild["icon"].as_str().map(str::to_string),
    );
    if let Some(at) = guild["joined_at"].as_str() {
        state.runtime.note_discord_joined(&account_id, guild_id, at);
    }
    super::folders::place(state, &account_id);

    // Which channel each thread hangs under, by id: its name for the heading
    // and its place for the ordering, so a thread sits with its channel
    // rather than at the end of the list.
    let mut parents: HashMap<String, (String, i64)> = HashMap::new();
    // The heading each channel is filed under, and where in the list it goes.
    let places = channel_places(channels);

    for ch in channels {
        // 0 = GUILD_TEXT, 5 = GUILD_ANNOUNCEMENT - the only channel types
        // this milestone renders as buffers (voice/category/forum/etc.
        // skipped).
        let kind_num = ch["type"].as_i64().unwrap_or(-1);
        if kind_num != 0 && kind_num != 5 {
            continue;
        }
        let Some(channel_id) = ch["id"].as_str() else { continue };
        if !can_view_channel(is_owner, guild_id, &roles, &member_role_ids, &config.user_id, ch) {
            continue;
        }
        visible.insert(channel_id.to_string());
        let chan_name = ch["name"].as_str().unwrap_or("channel");
        let name = format!("{guild_name}/#{chan_name}");
        let (heading, sort) = places.get(channel_id).cloned().unwrap_or_default();
        // Always record the parent so active threads under already-registered
        // channels remain visible across resyncs.
        parents.insert(channel_id.to_string(), (chan_name.to_string(), sort));
        // Said on the conversation, so the window can put a banner where the
        // message box would be. Re-asked every time the guild is read, since
        // permissions change under a channel that is already registered.
        let permissions = channel_permissions(is_owner, guild_id, &roles, &member_role_ids, &config.user_id, ch);
        let read_only = (permissions & PERM_SEND_MESSAGES == 0).then_some(NO_SEND_PERMISSION);
        if let Some((old_name, _)) = channel_map.get(channel_id).cloned() {
            if old_name == name {
                let buf = state.runtime.ensure_buffer(state, &account_id, &name, "channel");
                state.runtime.set_discord_channel(state, &buf.id, channel_id);
                state.runtime.set_discord_guild(&buf.id, guild_id);
                state.runtime.set_buffer_group(state, &buf.id, &group_id);
                state.runtime.set_buffer_category(state, &buf.id, heading.as_deref(), sort);
                state.runtime.set_buffer_topic(state, &buf.id, ch["topic"].as_str().unwrap_or_default());
                super::send_guard::note_channel(state, &buf.id, ch, permissions, is_owner);
                super::send_guard::set_permission(state, &account_id, &buf.id, read_only);
                continue;
            }
            rename_channel(state, &account_id, channel_id, &old_name, &name);
            channel_map.remove(channel_id);
        }
        let buf = state.runtime.ensure_buffer(state, &account_id, &name, "channel");
        // The guild is known before the reason is worked out: the lock is the guild's.
        state.runtime.set_discord_channel(state, &buf.id, channel_id);
        state.runtime.set_discord_guild(&buf.id, guild_id);
        super::send_guard::note_channel(state, &buf.id, ch, permissions, is_owner);
        super::send_guard::set_permission(state, &account_id, &buf.id, read_only);
        state.runtime.set_buffer_group(state, &buf.id, &group_id);
        state.runtime.set_buffer_category(state, &buf.id, heading.as_deref(), sort);
        // What the channel says it is for, which Discord sends with the channel.
        state.runtime.set_buffer_topic(state, &buf.id, ch["topic"].as_str().unwrap_or_default());

        // Custom emoji are per-guild, not per-channel, but buffers only
        // carry a channel id (see discord_channels) - simplest to just
        // hand each of the guild's channels its own copy of the same
        // list rather than adding a separate guild-id lookup for this.
        // Already present in this same GUILD_CREATE payload (`available:
        // false` covers a guild that dropped below the boost tier a slot
        // needed - Discord still lists it, just unusable), so this is
        // free - no extra REST call, unlike the member roster attempt.
        if let Some(emojis) = guild["emojis"].as_array() {
            let usable: Vec<Value> = emojis
                .iter()
                .filter(|e| e["available"].as_bool().unwrap_or(true))
                .filter_map(|e| {
                    let id = e["id"].as_str()?;
                    let name = e["name"].as_str()?;
                    Some(json!({ "id": id, "name": name, "animated": e["animated"].as_bool().unwrap_or(false) }))
                })
                .collect();
            state.runtime.set_discord_buffer_emojis(&buf.id, usable);
        }
        channel_map.insert(channel_id.to_string(), (name, "channel".to_string()));
        new_channels.push((buf.id, channel_id.to_string()));
    }

    // A forum is not a channel anybody talks in: it holds posts, and every
    // post is a thread. So it is registered as the heading its posts are
    // filed under rather than as a buffer that would always be empty.
    for ch in channels {
        let kind_num = ch["type"].as_i64().unwrap_or(-1);
        if kind_num != 15 && kind_num != 16 {
            continue;
        }
        let Some(channel_id) = ch["id"].as_str() else { continue };
        if !can_view_channel(is_owner, guild_id, &roles, &member_role_ids, &config.user_id, ch) {
            continue;
        }
        visible.insert(channel_id.to_string());
        let chan_name = ch["name"].as_str().unwrap_or("forum").to_string();
        let (heading, sort) = places.get(channel_id).cloned().unwrap_or_default();
        // Also a place in the list in its own right, opened as the list of posts
        // it is. It has no history of its own to read - what it holds is the
        // threads - so it is not backfilled, and what can be said in it is said in
        // a post.
        let name = format!("{guild_name}/#{chan_name}");
        if let Some((old_name, _)) = channel_map.get(channel_id) {
            rename_channel(state, &account_id, channel_id, old_name, &name);
        }
        let buf = state.runtime.ensure_buffer(state, &account_id, &name, "channel");
        state.runtime.set_discord_channel(state, &buf.id, channel_id);
        state.runtime.set_discord_guild(&buf.id, guild_id);
        state.runtime.set_buffer_group(state, &buf.id, &group_id);
        state.runtime.set_buffer_category(state, &buf.id, heading.as_deref(), sort);
        state.runtime.set_buffer_forum(state, &buf.id, true);
        state.runtime.set_buffer_topic(state, &buf.id, ch["topic"].as_str().unwrap_or_default());
        state.runtime.set_discord_forum_tags(&account_id, channel_id, ch["available_tags"].as_array().cloned().unwrap_or_default());
        channel_map.insert(channel_id.to_string(), (name, "channel".to_string()));
        parents.insert(channel_id.to_string(), (chan_name, sort));
    }

    // The threads this account is already in, which arrive with the guild.
    // Everything else a channel or forum holds is asked for when it is
    // opened - see list_threads - because a guild can have hundreds and most
    // of them are conversations nobody here is part of.
    for thread in guild["threads"].as_array().cloned().unwrap_or_default() {
        if let Some((buffer_id, thread_id)) =
            register_thread(state, &account_id, guild_id, &guild_name, &group_id, &parents, &thread, channel_map)
        {
            visible.insert(thread_id.clone());
            new_channels.push((buffer_id, thread_id));
        } else if let (Some(thread_id), Some(parent_id)) = (thread["id"].as_str(), thread["parent_id"].as_str()) {
            // Already registered under a parent that is still visible: keep it
            // in `visible` so resync pruning does not drop live threads.
            if parents.contains_key(parent_id) && channel_map.contains_key(thread_id) {
                visible.insert(thread_id.to_string());
            }
        }
    }

    // This guild's emoji, as a place they come from rather than as a copy on
    // every channel. Registered here rather than beside the per-channel copy
    // because it needs the buffers, and they are only known once the channels
    // have been walked: without them every guild's emoji read as usable in
    // every conversation, which is only true with Nitro.
    //
    // The per-channel copy stays. It answers "what does this room own", which
    // is what rendering a message needs; this answers "what can this account
    // send", which is what the picker needs, and with Nitro they differ.
    if let Some(emojis) = guild["emojis"].as_array() {
        let entries: Vec<crate::model::EmojiEntry> = emojis
            .iter()
            .filter(|e| e["available"].as_bool().unwrap_or(true))
            .filter_map(|e| {
                Some(crate::model::EmojiEntry {
                    id: e["id"].as_str()?.to_string(),
                    name: e["name"].as_str()?.to_string(),
                    url: None,
                    animated: e["animated"].as_bool().unwrap_or(false),
                    locked: false,
                })
            })
            .collect();
        if !entries.is_empty() {
            state.runtime.set_emoji_source(
                &account_id,
                crate::model::EmojiSource {
                    id: guild_id.to_string(),
                    name: guild_name.clone(),
                    service: "discord".to_string(),
                    kind: "text".to_string(),
                    icon_url: cached_guild_icon(guild_id, guild["icon"].as_str()).await,
                    buffers: new_channels.iter().map(|(buffer_id, _)| buffer_id.clone()).collect(),
                    sendable_anywhere: state.runtime.emoji_unrestricted(&account_id),
                    emoji: entries,
                },
            );
        }
    }

    // Its calendar: what is scheduled or on now.
    if guild.get("guild_scheduled_events").is_some() {
        super::events::note_guild(&account_id, guild_id, &guild["guild_scheduled_events"]);
    }

    // Its stickers. Where each may go is worked out when they are listed,
    // from the conversation's guild.
    super::stickers::note_guild(
        &account_id,
        guild_id,
        super::stickers::GuildStickers {
            guild_name: guild_name.clone(),
            stickers: super::stickers::read_stickers(guild),
        },
    );

    // No history is fetched for these: a channel is read when it is opened (see getBacklog), which is the only time
    // anyone looks at it. Fetching the latest of every channel of every server when it is first seen was a request a
    // channel, at the moment of a fresh login, for conversations nobody was about to read.
    visible
}

/// Puts one thread on the list, under the channel or forum it belongs to.
///
/// A buffer of its own rather than a panel, because that is what a thread is
/// here: somewhere people are talking, with its own history and its own
/// composer. Discord gives it a channel id like any other, so everything that
/// already works for a channel - sending, backfill, reading - works for it
/// without knowing it is a thread.
///
/// Returns nothing when the thread's parent is not a channel this account can
/// see: a thread is exactly as private as what it hangs under.
#[allow(clippy::too_many_arguments)]
pub(super) fn register_thread(
    state: &AppState,
    account_id: &str,
    guild_id: &str,
    guild_name: &str,
    group_id: &str,
    parents: &HashMap<String, (String, i64)>,
    thread: &Value,
    channel_map: &mut HashMap<String, (String, String)>,
) -> Option<(String, String)> {
    let kind_num = thread["type"].as_i64().unwrap_or(-1);
    // 10 is a thread on an announcement, 11 a public one, 12 a private one.
    if !matches!(kind_num, 10..=12) {
        return None;
    }
    let thread_id = thread["id"].as_str()?;
    let (parent_name, parent_sort) = parents.get(thread["parent_id"].as_str()?)?;
    let thread_name = thread["name"].as_str().unwrap_or("thread");
    // Named for the thread and filed under the channel, so the list reads as
    // a channel with its conversations under it rather than as a wall of
    // similar-looking names.
    let name = format!("{guild_name}/#{thread_name}");
    if channel_map.contains_key(thread_id) {
        return None;
    }
    let buf = state.runtime.ensure_buffer(state, account_id, &name, "channel");
    state.runtime.set_discord_channel(state, &buf.id, thread_id);
    state.runtime.set_discord_guild(&buf.id, guild_id);
    state.runtime.set_buffer_group(state, &buf.id, group_id);
    // Just after the channel it hangs under, and in the order Discord lists
    // them: a thread's own position is its last message, which is what
    // "recent" means for a conversation.
    state.runtime.set_buffer_category(state, &buf.id, Some(parent_name), parent_sort + 1);
    channel_map.insert(thread_id.to_string(), (name.clone(), "channel".to_string()));
    Some((buf.id, thread_id.to_string()))
}

/// The threads a channel or forum is holding, asked for when it is opened.
///
/// Not fetched at connect: a guild can be holding hundreds, most of them
/// conversations nobody here is part of, and the ones this account has joined
/// already arrive with the guild. This is the rest - what a forum's posts
/// are, and what somebody means by "what else is going on in here".
///
/// Archived threads are included, because on a forum that is most of them:
/// a post nobody has answered in a week is still the post somebody came
/// looking for.
pub async fn list_threads(state: &AppState, account_id: &str, buffer_id: &str) -> Result<Value> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let channel_id = state.runtime.get_discord_channel(buffer_id).context("no known Discord channel for this conversation")?;
    let mut out: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // Two lists, because Discord keeps them apart: what is live, and what has
    // gone quiet. Neither alone is the answer to "what threads are here".
    let guild_id = state.runtime.get_discord_guild(buffer_id);
    let mut requests: Vec<String> = Vec::new();
    if let Some(guild) = &guild_id {
        requests.push(format!("{API_BASE}/guilds/{guild}/threads/active"));
    }
    requests.push(format!("{API_BASE}/channels/{channel_id}/threads/archived/public?limit=25"));

    for url in requests {
        let resp = match http_client_for(&cfg.token).get(&url).header("Authorization", &cfg.token).send_paced().await {
            Ok(resp) if resp.status().is_success() => resp,
            // A channel with no archive, or one this account may not read the
            // archive of, is not a failure worth refusing the whole list for.
            Ok(resp) => {
                let status = resp.status();
                let said = resp.read_text().await.unwrap_or_default();
                tracing::debug!("discord: the thread list {url} answered {status}: {}", said.chars().take(300).collect::<String>());
                continue;
            }
            Err(e) => {
                tracing::debug!("discord: reading threads: {e}");
                continue;
            }
        };
        let answer: Value = match resp.read_json().await {
            Ok(answer) => answer,
            Err(_) => continue,
        };
        tracing::debug!(
            "discord: the thread list {url} held {} thread(s), {} under this channel",
            answer["threads"].as_array().map(|t| t.len()).unwrap_or(0),
            answer["threads"].as_array().map(|t| t.iter().filter(|t| t["parent_id"].as_str() == Some(channel_id.as_str())).count()).unwrap_or(0)
        );
        for thread in answer["threads"].as_array().cloned().unwrap_or_default() {
            // The active list covers the whole guild, so the ones under other
            // channels are somebody else's question.
            if thread["parent_id"].as_str() != Some(channel_id.as_str()) {
                continue;
            }
            let Some(id) = thread["id"].as_str() else { continue };
            if !seen.insert(id.to_string()) {
                continue;
            }
            out.push(json!({
                "id": id,
                "name": thread["name"].as_str().unwrap_or("thread"),
                "archived": thread["thread_metadata"]["archived"].as_bool().unwrap_or(false),
                "messageCount": thread["message_count"].as_i64().unwrap_or(0),
                "lastMessageId": thread["last_message_id"],
                "thread": thread,
            }));
        }
    }
    Ok(json!({ "threads": out }))
}

/// Sorting priority of a guild role: higher `position` wins; on equal `position`, the older role (smaller snowflake id)
/// wins. From `discord-userdoccers/pages/topics/permissions.mdx` ("Permission Hierarchy").
pub(super) fn role_rank_key(role: &Value) -> (i64, std::cmp::Reverse<u64>) {
    let pos = role["position"].as_i64().unwrap_or(0);
    let id = role["id"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(u64::MAX);
    (pos, std::cmp::Reverse(id))
}

/// Highest role rank held by `member_roles` among `roles` (excluding `@everyone`), or `None` if the member holds none.
pub(super) fn highest_role_rank(guild_id: &str, roles: &[Value], member_roles: &[String]) -> Option<(i64, std::cmp::Reverse<u64>)> {
    roles
        .iter()
        .filter(|r| {
            let id = r["id"].as_str().unwrap_or("");
            id != guild_id && member_roles.iter().any(|m| m == id)
        })
        .map(role_rank_key)
        .max()
}

/// Whether `role` sits strictly below the account's own highest role (or the account owns the server).
pub(super) fn outranks_role(is_owner: bool, own_top: Option<(i64, std::cmp::Reverse<u64>)>, role: &Value) -> bool {
    if is_owner {
        return true;
    }
    own_top.is_some_and(|top| top > role_rank_key(role))
}

/// What this account may do to other people in a guild.
///
/// Worked out here rather than asked of Discord, because Discord has no
/// endpoint for "what may I do" - a client computes it from the roles it has
/// already been sent, which is what its own client does too. Advisory either
/// way: Discord re-checks every action and refuses it in its own words, so
/// the worst this can be wrong about is which menu entries are offered.
pub fn guild_powers(state: &AppState, account_id: &str, buffer_id: &str) -> Value {
    let nothing = json!({
        "canKick": false,
        "canBan": false,
        "canMute": false,
        "canAssignRoles": false,
        "canVoiceMute": false,
        "canVoiceDeafen": false,
        "canVoiceMove": false,
        "canManageServer": false,
        "canManageChannels": false,
        "canManageRoles": false,
        "canViewAuditLog": false,
        "canRedactOthers": false,
        "canOpenSettings": false,
    });
    let Some(guild_id) = state.runtime.get_discord_guild(buffer_id) else { return nothing };
    let Some(cfg) = state.accounts.get_discord(account_id) else { return nothing };
    // Owning the place is the permission that outranks every role.
    if state.runtime.discord_guild_owner(&guild_id).as_deref() == Some(cfg.user_id.as_str()) {
        return json!({
            "canKick": true,
            "canBan": true,
            "canMute": true,
            "canAssignRoles": true,
            "canVoiceMute": true,
            "canVoiceDeafen": true,
            "canVoiceMove": true,
            "canManageServer": true,
            "canManageChannels": true,
            "canManageRoles": true,
            "canViewAuditLog": true,
            "canRedactOthers": true,
            "canOpenSettings": true,
        });
    }
    let roles = state.runtime.discord_guild_roles(&guild_id);
    let mine = state
        .runtime
        .discord_member(&guild_id, &cfg.user_id)
        .map(|m| member_role_ids(Some(&m)))
        .unwrap_or_default();

    let mut perms: u64 = 0;
    for role in &roles {
        let id = role["id"].as_str().unwrap_or("");
        // The guild's own id is @everyone, which everybody has.
        if id == guild_id || mine.iter().any(|r| r == id) {
            perms |= parse_perm(&role["permissions"]);
        }
    }
    let admin = perms & PERM_ADMINISTRATOR != 0;
    let may = |bit: u64| admin || perms & bit != 0;
    let can_server = may(PERM_MANAGE_GUILD);
    let can_channels = may(PERM_MANAGE_CHANNELS);
    let can_roles = may(PERM_MANAGE_ROLES);
    let can_ban = may(PERM_BAN_MEMBERS);
    let can_audit = may(PERM_VIEW_AUDIT_LOG);
    json!({
        "canKick": may(PERM_KICK_MEMBERS),
        "canBan": can_ban,
        // Timeout, which is what "mute" means on Discord.
        "canMute": may(PERM_MODERATE_MEMBERS),
        "canAssignRoles": can_roles,
        "canVoiceMute": may(PERM_MUTE_MEMBERS),
        "canVoiceDeafen": may(PERM_DEAFEN_MEMBERS),
        "canVoiceMove": may(PERM_MOVE_MEMBERS),
        "canManageServer": can_server,
        "canManageChannels": can_channels,
        "canManageRoles": can_roles,
        "canViewAuditLog": can_audit,
        "canRedactOthers": may(PERM_MANAGE_MESSAGES),
        "canOpenSettings": can_server || can_channels || can_roles || can_ban || can_audit,
    })
}

/// The roles a guild has that this account may hand out.
///
/// `@everyone` is left out - it is not a role anybody is given - and so is anything managed by a bot or integration,
/// and any role at or above this account's own highest role (unless the account owns the server).
pub fn assignable_roles(state: &AppState, account_id: &str, buffer_id: &str) -> Value {
    let Some(guild_id) = state.runtime.get_discord_guild(buffer_id) else { return json!([]) };
    let Some(cfg) = state.accounts.get_discord(account_id) else { return json!([]) };
    let all_roles = state.runtime.discord_guild_roles(&guild_id);
    let is_owner = state.runtime.discord_guild_owner(&guild_id).as_deref() == Some(cfg.user_id.as_str());
    let mine = state
        .runtime
        .discord_member(&guild_id, &cfg.user_id)
        .map(|m| member_role_ids(Some(&m)))
        .unwrap_or_default();
    let own_top = highest_role_rank(&guild_id, &all_roles, &mine);
    let mut roles: Vec<((i64, std::cmp::Reverse<u64>), Value)> = all_roles
        .into_iter()
        .filter(|r| r["id"].as_str() != Some(guild_id.as_str()))
        .filter(|r| !r["managed"].as_bool().unwrap_or(false))
        .filter(|r| outranks_role(is_owner, own_top, r))
        .map(|r| {
            (
                role_rank_key(&r),
                json!({
                    "id": r["id"].as_str().unwrap_or(""),
                    "name": r["name"].as_str().unwrap_or("role"),
                    // Zero means "no colour of its own", which is how
                    // Discord says a role is drawn like everybody else.
                    "colour": r["color"].as_i64().filter(|c| *c > 0).map(|c| format!("#{c:06x}")),
                }),
            )
        })
        .collect();
    // Most senior first, the way Discord lists them.
    roles.sort_by_key(|r| std::cmp::Reverse(r.0));
    json!(roles.into_iter().map(|(_, r)| r).collect::<Vec<_>>())
}

/// Removes somebody from a guild, bars them from it, or puts them in timeout.
///
/// One function because they are one gesture with different weights, and
/// because every one of them is Discord's decision rather than this client's:
/// what comes back when it refuses is worth far more than a guess made here
/// about whether it would.
pub async fn moderate_member(
    state: &AppState,
    account_id: &str,
    buffer_id: &str,
    user_id: &str,
    action: &str,
    minutes: Option<i64>,
    reason: Option<&str>,
) -> Result<()> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let guild_id = state.runtime.get_discord_guild(buffer_id).context("that conversation is not in a server")?;
    let http = http_client_for(&cfg.token);
    let base = format!("{API_BASE}/guilds/{guild_id}");
    let (request, doing) = match action {
        "kick" => (http.delete(format!("{base}/members/{user_id}")), "removing them from the server"),
        "ban" => (
            http.put(format!("{base}/bans/{user_id}"))
                // Nothing deleted by default: a ban is about the person, and
                // taking their last week of messages with them is a separate
                // decision that nobody made here.
                .json(&json!({ "delete_message_seconds": 0 })),
            "banning them",
        ),
        "unban" => (http.delete(format!("{base}/bans/{user_id}")), "lifting the ban"),
        "mute" | "timeout" => {
            // Discord takes the moment it ends rather than how long it lasts.
            let until = chrono::Utc::now() + chrono::Duration::minutes(minutes.unwrap_or(10));
            (
                http.patch(format!("{base}/members/{user_id}"))
                    .json(&json!({ "communication_disabled_until": until.to_rfc3339() })),
                "putting them in timeout",
            )
        }
        "unmute" => (
            http.patch(format!("{base}/members/{user_id}"))
                .json(&json!({ "communication_disabled_until": Value::Null })),
            "lifting the timeout",
        ),
        "voice_mute" => (
            http.patch(format!("{base}/members/{user_id}"))
                .json(&json!({ "mute": true })),
            "server-muting them in voice",
        ),
        "voice_unmute" => (
            http.patch(format!("{base}/members/{user_id}"))
                .json(&json!({ "mute": false })),
            "server-unmuting them in voice",
        ),
        "voice_deafen" => (
            http.patch(format!("{base}/members/{user_id}"))
                .json(&json!({ "deaf": true })),
            "server-deafening them in voice",
        ),
        "voice_undeafen" => (
            http.patch(format!("{base}/members/{user_id}"))
                .json(&json!({ "deaf": false })),
            "server-undeafening them in voice",
        ),
        "voice_disconnect" => (
            http.patch(format!("{base}/members/{user_id}"))
                .json(&json!({ "channel_id": Value::Null })),
            "disconnecting them from voice",
        ),
        other => bail!("moho does not know how to {other} somebody on Discord"),
    };
    let mut request = request.header("Authorization", &cfg.token);
    // Discord records this against the action in the server's audit log,
    // which is where anybody asking "why was I removed" will look.
    if let Some(reason) = reason.filter(|r| !r.trim().is_empty()) {
        request = request.header("X-Audit-Log-Reason", reason);
    }
    let resp = request.send_paced().await.context(doing)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, doing));
    }
    Ok(())
}

/// Gives somebody a role, or takes it away.
pub async fn set_member_role(
    state: &AppState,
    account_id: &str,
    buffer_id: &str,
    user_id: &str,
    role_id: &str,
    give: bool,
) -> Result<()> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let guild_id = state.runtime.get_discord_guild(buffer_id).context("that conversation is not in a server")?;
    let url = format!("{API_BASE}/guilds/{guild_id}/members/{user_id}/roles/{role_id}");
    let http = http_client_for(&cfg.token);
    let request = if give { http.put(url).json(&json!({})) } else { http.delete(url) };
    let doing = if give { "giving them the role" } else { "taking the role away" };
    let resp = request.header("Authorization", &cfg.token).send_paced().await.context(doing)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, doing));
    }
    Ok(())
}

/// Opens a thread as a conversation of its own, joining it if need be.
///
/// Discord will not deliver a thread's messages to somebody who is not in it,
/// and reading one is how you end up in it - which is why opening is a call
/// rather than a lookup. Joining an archived thread also un-archives it for
/// this account, which is what makes an old forum post readable at all.
pub async fn open_thread(state: &AppState, account_id: &str, buffer_id: &str, thread_id: &str) -> Result<Value> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let guild_id = state.runtime.get_discord_guild(buffer_id).context("that conversation is not in a server")?;
    let http = http_client_for(&cfg.token);

    // Best-effort: already being a member answers 204 as well, and a thread
    // that refuses the join may still be readable.
    let joined = send_write(
        http.put(format!("{API_BASE}/channels/{thread_id}/thread-members/@me"))
            .header("Authorization", &cfg.token),
    )
    .await;
    if let Err(e) = &joined {
        tracing::debug!("discord: joining thread {thread_id}: {e}");
    }

    let resp = http
        .get(format!("{API_BASE}/channels/{thread_id}"))
        .header("Authorization", &cfg.token)
        .send_paced()
        .await
        .context("opening the thread")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("{}", discord_error_text(status, &text, "opening the thread"));
    }
    let thread: Value = resp.read_json().await.context("reading the thread")?;

    // Named and filed the same way the ones that arrive with the guild are,
    // by the same function - so a thread opened by hand and a thread this
    // account was already in are the same kind of thing in the list.
    let guild_name = state
        .runtime
        .get_buffer(buffer_id)
        .map(|b| b.name.split('/').next().unwrap_or("guild").to_string())
        .unwrap_or_else(|| "guild".to_string());
    let group_id = state
        .runtime
        .get_buffer_group(buffer_id)
        .map(|g| g.id)
        .unwrap_or_default();
    let parent_id = state.runtime.get_discord_channel(buffer_id).unwrap_or_default();
    let parent_name = state
        .runtime
        .get_buffer(buffer_id)
        .and_then(|b| b.name.split('#').nth(1).map(str::to_string))
        .unwrap_or_else(|| "threads".to_string());
    let mut parents: HashMap<String, (String, i64)> = HashMap::new();
    parents.insert(parent_id, (parent_name, 0));

    let mut channel_map: HashMap<String, (String, String)> = HashMap::new();
    let opened = register_thread(state, account_id, &guild_id, &guild_name, &group_id, &parents, &thread, &mut channel_map);
    let name = format!("{guild_name}/#{}", thread["name"].as_str().unwrap_or("thread"));
    let id = opened
        .map(|(buffer_id, _)| buffer_id)
        .unwrap_or_else(|| crate::model::buffer_id(account_id, &name));
    // Its history, so the conversation is there when the buffer opens rather
    // than filling in a moment later.
    backfill_channel_history(state, &cfg.token, &cfg.user_id, cfg.display_name.as_deref(), &id, thread_id).await;
    Ok(json!({ "bufferId": id }))
}

/// Rail entry id for one guild. Scoped by account so two accounts in the same
/// guild get their own entry rather than colliding on one.
pub fn guild_group_id(account_id: &str, guild_id: &str) -> String {
    format!("{account_id}|guild:{guild_id}")
}

/// Leaves a guild.
///
/// Not undoable from here: rejoining needs an invite, and for a guild you were
/// invited to once, years ago, there may be nobody left to ask. A frontend
/// offering this should say so before it happens rather than after.
pub async fn leave_guild(state: &AppState, account_id: &str, guild_id: &str) -> Result<()> {
    let cfg = state.accounts.get_discord(account_id).context("account not connected")?;
    let resp = send_write(
        http_client_for(&cfg.token)
            .delete(format!("{API_BASE}/users/@me/guilds/{guild_id}"))
            .header("Authorization", &cfg.token)
            // Discord distinguishes leaving from being removed; this is a leave.
            .json(&json!({ "lurking": false })),
    )
    .await
    .context("leaving the server")?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.read_text().await.unwrap_or_default();
        bail!("Discord API error {status}: {text}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_renamed_channel_and_server_keep_what_was_said_and_stay_open() {
        let state = crate::backend::kick::testkit::simulated_daemon("discord-renames");
        let config = DiscordAccountConfig { user_id: "7".into(), ..Default::default() };
        let account = config.account_id();
        let guild = |server: &str, talk: &str, forum: &str| {
            json!({
                "id": "42", "name": server, "owner_id": "7",
                "roles": [{ "id": "42", "permissions": "0" }],
                "members": [{ "user": { "id": "7" }, "roles": [] }],
                "channels": [
                    { "id": "1", "type": 0, "name": talk, "position": 0 },
                    { "id": "2", "type": 0, "name": "other", "position": 1 },
                    { "id": "3", "type": 15, "name": forum, "position": 2 },
                ],
            })
        };
        let names = || {
            let mut all: Vec<String> = state.runtime.list_buffers().into_iter().map(|b| b.name).collect();
            all.sort();
            all
        };
        let of = |name: &str| crate::model::buffer_id(&account, name);
        super::super::send_guard::asked_before(&account, "42");
        let mut map = HashMap::new();
        register_guild_channels(&state, &config, &guild("Harbour", "general", "help"), &mut map).await;
        assert_eq!(names(), ["Harbour/#general", "Harbour/#help", "Harbour/#other"]);
        let said = |name: &str| state.store.has_messages(&of(name)).unwrap();
        let general = of("Harbour/#general");
        state.store.append_message(&general, "m1", "someone", "hello", 1, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[]).unwrap();

        let mut events = state.events.subscribe();
        register_guild_channels(&state, &config, &guild("Harbour", "lobby", "help"), &mut map).await;
        assert_eq!(names(), ["Harbour/#help", "Harbour/#lobby", "Harbour/#other"]);
        assert!(said("Harbour/#lobby") && !said("Harbour/#general"));
        let mut followed = false;
        while let Ok(e) = events.try_recv() {
            followed |= format!("{e:?}").contains("bufferRenamed");
        }
        assert!(followed, "an open window is told where it went");

        // The server's own name is in every one of them, a forum's too.
        register_guild_channels(&state, &config, &guild("Harbour FM", "lobby", "questions"), &mut map).await;
        assert_eq!(names(), ["Harbour FM/#lobby", "Harbour FM/#other", "Harbour FM/#questions"]);
        assert!(said("Harbour FM/#lobby"));
        assert_eq!(state.runtime.get_discord_channel(&of("Harbour FM/#lobby")).as_deref(), Some("1"));
        assert_eq!(state.runtime.get_discord_guild(&of("Harbour FM/#lobby")).as_deref(), Some("42"));

        // Another channel has the name already: what was said here is not put among what was said there.
        rename_channel(&state, &account, "1", "Harbour FM/#lobby", "Harbour FM/#other");
        assert_eq!(names(), ["Harbour FM/#other", "Harbour FM/#questions"]);
        assert!(!said("Harbour FM/#other"));
    }

    /// A member update arrives for a nickname as readily as for a role, and
    /// only one of those changes what may be read.
    ///
    /// Connecting sets the baseline, so the first change after it counts.
    /// Leaving the first update to establish it meant that update - very
    /// often the role grant somebody has just gone and earned - was read as
    /// "nothing to compare with" and swallowed.
    #[test]
    fn only_a_real_role_change_counts() {
        let rt = crate::runtime::Runtime::new();
        let g = "discord:me|guild:1";

        // What connecting does.
        assert!(!rt.set_discord_own_roles(g, vec!["a".into()]), "the baseline is not a change");
        // And the grant that follows it is.
        assert!(rt.set_discord_own_roles(g, vec!["a".into(), "member".into()]), "gained a role");
        assert!(!rt.set_discord_own_roles(g, vec!["a".into(), "member".into()]), "same roles again");
        assert!(rt.set_discord_own_roles(g, vec!["a".into()]), "lost one");
        // Order is Discord's business, not a change.
        assert!(rt.set_discord_own_roles(g, vec!["a".into(), "b".into()]));
        assert!(!rt.set_discord_own_roles(g, vec!["b".into(), "a".into()]), "reordered is unchanged");
    }

    /// A burst of role edits collapses into one pass and a single follow-up
    /// that sees the settled result, rather than one two-request re-read per
    /// event while a server is being rearranged.
    #[test]
    fn a_burst_of_changes_collapses() {
        let rt = crate::runtime::Runtime::new();
        let g = "discord:me|guild:1";

        assert!(rt.try_start_guild_resync(g), "first claim runs");
        assert!(!rt.try_start_guild_resync(g), "second is folded into the first");
        assert!(!rt.try_start_guild_resync(g), "and so is the third");
        assert!(rt.finish_guild_resync(g), "something arrived while it ran, so run once more");
        assert!(!rt.finish_guild_resync(g), "and nothing since, so stop");
        // Free again afterwards.
        assert!(rt.try_start_guild_resync(g));
    }

    /// The rebuild is owed once and only for a guild that was actually
    /// gated. Ordinary member updates - a nickname, a role - arrive on the
    /// same event and are no reason to re-read a whole guild.
    #[test]
    fn a_rebuild_is_owed_once_and_only_where_it_was_gated() {
        let rt = crate::runtime::Runtime::new();
        let gated = "discord:me|guild:1";
        let plain = "discord:me|guild:2";

        rt.note_discord_gated(gated, true);
        rt.note_discord_gated(plain, false);

        assert!(rt.take_discord_gated(gated), "a gated guild owes a rebuild");
        assert!(!rt.take_discord_gated(gated), "and owes it only once");
        assert!(!rt.take_discord_gated(plain), "an ungated one never did");
    }

    /// The first attempt at this read the gateway payload only, found no
    /// member object for us, and reported every server as ungated. Absent
    /// still has to mean "no gate" - it is the ordinary case - which is
    /// exactly why the caller has to look somewhere else before deciding.
    #[test]
    fn a_missing_member_is_not_a_gate() {
        assert!(!member_is_pending(None));
        assert!(!member_is_pending(Some(&json!({ "roles": [] }))));
        assert!(!member_is_pending(Some(&json!({ "pending": false }))));
        assert!(member_is_pending(Some(&json!({ "pending": true }))));
    }

    #[test]
    fn roles_come_off_the_same_member_object() {
        assert_eq!(member_role_ids(None), Vec::<String>::new());
        assert_eq!(
            member_role_ids(Some(&json!({ "roles": ["1", "2"] }))),
            vec!["1".to_string(), "2".to_string()]
        );
        // A member object with no roles at all is ordinary, not an error.
        assert_eq!(member_role_ids(Some(&json!({ "pending": true }))), Vec::<String>::new());
    }
}

#[cfg(test)]
mod send_permission_tests {
    use super::*;
    use serde_json::json;

    const EVERYONE: &str = "g1";

    fn roles(everyone_perms: u64) -> Vec<Value> {
        vec![json!({ "id": EVERYONE, "permissions": everyone_perms.to_string() })]
    }

    #[test]
    fn a_member_who_can_see_and_send_may_write() {
        let r = roles(PERM_VIEW_CHANNEL | PERM_SEND_MESSAGES);
        assert!(can_send_in_channel(false, EVERYONE, &r, &[], "me", &json!({})));
    }

    #[test]
    fn a_channel_that_denies_everyone_sending_is_read_only() {
        let r = roles(PERM_VIEW_CHANNEL | PERM_SEND_MESSAGES);
        let rules = json!({ "permission_overwrites": [{ "id": EVERYONE, "type": 0, "allow": "0", "deny": PERM_SEND_MESSAGES.to_string() }] });
        assert!(can_view_channel(false, EVERYONE, &r, &[], "me", &rules));
        assert!(!can_send_in_channel(false, EVERYONE, &r, &[], "me", &rules));
    }

    #[test]
    fn a_role_can_allow_what_everyone_is_denied() {
        let mut r = roles(PERM_VIEW_CHANNEL);
        r.push(json!({ "id": "mod", "permissions": "0" }));
        let rules = json!({ "permission_overwrites": [{ "id": "mod", "type": 0, "allow": PERM_SEND_MESSAGES.to_string(), "deny": "0" }] });
        assert!(!can_send_in_channel(false, EVERYONE, &r, &[], "me", &rules));
        assert!(can_send_in_channel(false, EVERYONE, &r, &["mod".to_string()], "me", &rules));
    }

    #[test]
    fn the_owner_and_an_administrator_may_always_write() {
        let rules = json!({ "permission_overwrites": [{ "id": EVERYONE, "type": 0, "allow": "0", "deny": PERM_SEND_MESSAGES.to_string() }] });
        assert!(can_send_in_channel(true, EVERYONE, &roles(0), &[], "me", &rules));
        assert!(can_send_in_channel(false, EVERYONE, &roles(PERM_ADMINISTRATOR), &[], "me", &rules));
    }
}

#[cfg(test)]
mod system_dm_tests {
    use super::super::people::is_system_dm;
    use serde_json::json;

    #[test]
    fn discords_own_account_is_a_system_dm() {
        assert!(is_system_dm(&json!({ "recipients": [{ "id": "1", "username": "Discord", "system": true }] })));
    }

    #[test]
    fn an_ordinary_person_or_a_group_is_not() {
        assert!(!is_system_dm(&json!({ "recipients": [{ "id": "2", "username": "alice" }] })));
        assert!(!is_system_dm(&json!({ "recipients": [{ "id": "1", "system": true }, { "id": "2" }] })));
    }
}

#[cfg(test)]
mod verification_tests {
    use super::*;

    #[test]
    fn the_rules_are_agreed_to_and_other_fields_take_the_persons_answers() {
        let form = json!({
            "version": "2026-01-01",
            "form_fields": [
                { "field_type": "TERMS", "label": "Read and agree to the server rules", "values": ["Be kind"], "required": true },
                { "field_type": "TEXT_INPUT", "label": "Why are you joining?", "required": true },
                { "field_type": "MULTIPLE_CHOICE", "label": "Pick one", "values": ["a", "b"], "required": false },
            ]
        });
        let sent = responses_for(&form, &[Value::Null, json!("to talk"), json!(1)]);
        assert_eq!(sent[0]["response"], true);
        assert_eq!(sent[1]["response"], "to talk");
        assert_eq!(sent[2]["response"], 1);
        assert_eq!(sent[0]["values"], json!(["Be kind"]), "the server's own form is not reshaped");
        // Nothing answered: no response key at all, not a made-up one.
        let bare = responses_for(&form, &[]);
        assert!(bare[1].get("response").is_none() && bare[2].get("response").is_none());
        assert_eq!(bare[0]["response"], true);
    }
}

#[cfg(test)]
mod merged_member_tests {
    use super::*;

    #[test]
    fn a_guild_that_leaves_the_account_out_is_given_the_membership_ready_listed() {
        let guild = json!({ "id": "g", "members": [{ "user": { "id": "other" } }] });
        let merged = json!([{ "user_id": "me", "roles": ["r1"], "pending": true }, { "user_id": "x" }]);
        let with = guild_with_own_member(&guild, Some(&merged), "me").expect("added");
        let mine = with["members"].as_array().unwrap().iter().find(|m| m["user"]["id"] == "me").expect("the member is there");
        assert_eq!(mine["roles"], json!(["r1"]));
        assert!(member_is_pending(Some(mine)), "what the account's membership says survives");
        assert_eq!(with["members"].as_array().unwrap().len(), 2, "the others stay");
        // And it is what `own_member` would find first, without a request.
        assert!(guild_with_own_member(&with, Some(&merged), "me").is_none());
    }

    #[test]
    fn nothing_is_made_up_when_there_is_nothing_to_add() {
        let guild = json!({ "id": "g" });
        assert!(guild_with_own_member(&guild, None, "me").is_none());
        assert!(guild_with_own_member(&guild, Some(&json!([{ "user_id": "someone-else" }])), "me").is_none());
        let with = guild_with_own_member(&guild, Some(&json!([{ "user_id": "me" }])), "me").unwrap();
        assert_eq!(with["members"][0]["user"]["id"], "me");
    }
}

#[cfg(test)]
mod voice_channel_tests {
    use super::*;

    const GUILD: &str = "g1";

    fn roles(everyone_perms: u64) -> Vec<Value> {
        vec![json!({ "id": GUILD, "permissions": everyone_perms.to_string() })]
    }

    #[test]
    fn voice_and_stage_channels_respect_permissions_and_discord_order() {
        let r = roles(PERM_VIEW_CHANNEL);
        let channels = vec![
            json!({ "id": "cat_b", "type": 4, "name": "Stages", "position": 2 }),
            json!({ "id": "cat_a", "type": 4, "name": "Voice", "position": 1 }),
            json!({ "id": "v2", "type": 2, "name": "VC-2", "parent_id": "cat_a", "position": 2 }),
            json!({ "id": "stage1", "type": 13, "name": "Town Hall", "parent_id": "cat_b", "position": 0 }),
            json!({ "id": "v1", "type": 2, "name": "VC-1", "parent_id": "cat_a", "position": 1 }),
            json!({ "id": "top", "type": 2, "name": "Lobby", "position": 0 }),
            json!({
                "id": "secret",
                "type": 2,
                "name": "Mods Only",
                "parent_id": "cat_a",
                "position": 0,
                "permission_overwrites": [{ "id": GUILD, "type": 0, "allow": "0", "deny": PERM_VIEW_CHANNEL.to_string() }]
            }),
            json!({ "id": "txt", "type": 0, "name": "general", "position": 0 }),
        ];

        let listed = collect_voice_channels(&channels, false, GUILD, &r, &[], "me");
        let names: Vec<(&str, bool)> = listed.iter().map(|c| (c.name.as_str(), c.stage)).collect();
        assert_eq!(
            names,
            vec![("Lobby", false), ("VC-1", false), ("VC-2", false), ("Town Hall", true)]
        );

        // The guild owner sees the restricted channel too, in its position before VC-1.
        let owned = collect_voice_channels(&channels, true, GUILD, &r, &[], "me");
        assert!(owned.iter().any(|c| c.id == "secret"));
    }

    /// A guild as Discord sends one: positions count over the whole guild and separately for text and voice, two
    /// headings can have the same one, and nothing arrives in order.
    #[test]
    fn voice_channels_are_placed_in_their_heading_after_its_text_channels() {
        let channels = vec![
            json!({ "id": "31", "type": 2, "name": "Workshop", "parent_id": "20", "position": 0 }),
            json!({ "id": "32", "type": 0, "name": "plans", "parent_id": "20", "position": 9 }),
            json!({ "id": "33", "type": 15, "name": "ideas", "parent_id": "20", "position": 3 }),
            json!({ "id": "34", "type": 13, "name": "Talks", "parent_id": "20", "position": 1 }),
            json!({ "id": "20", "type": 4, "name": "Projects", "position": 1 }),
            json!({ "id": "10", "type": 4, "name": "Lounge", "position": 1 }),
            json!({ "id": "11", "type": 2, "name": "Sofa", "parent_id": "10", "position": 4 }),
            json!({ "id": "1", "type": 2, "name": "Lobby", "position": 0 }),
            json!({ "id": "2", "type": 0, "name": "welcome", "position": 6 }),
            json!({ "id": "3", "type": 0, "name": "rules", "parent_id": "gone", "position": 7 }),
        ];
        let places = channel_places(&channels);
        let mut listed: Vec<(&str, Option<&str>, i64)> = channels
            .iter()
            .filter_map(|c| places.get(c["id"].as_str()?).map(|(h, at)| (c["name"].as_str().unwrap(), h.as_deref(), *at)))
            .collect();
        listed.sort_by_key(|c| c.2);
        let order: Vec<(&str, Option<&str>)> = listed.iter().map(|c| (c.0, c.1)).collect();
        assert_eq!(
            order,
            [
                ("welcome", None),
                ("rules", None),
                ("Lobby", None),
                ("Sofa", Some("Lounge")),
                ("ideas", Some("Projects")),
                ("plans", Some("Projects")),
                ("Workshop", Some("Projects")),
                ("Talks", Some("Projects")),
            ]
        );
        // A thread goes one after its channel, and that is still before the next one.
        assert!(listed.windows(2).all(|w| w[0].2 + 1 < w[1].2));

        // What the window is told of the voice ones is the same.
        let voice = collect_voice_channels(&channels, true, GUILD, &[], &[], "me");
        assert_eq!(
            voice.iter().map(|v| (v.name.as_str(), v.category.as_deref(), v.position)).collect::<Vec<_>>(),
            listed.iter().filter(|c| ["Lobby", "Sofa", "Workshop", "Talks"].contains(&c.0)).copied().collect::<Vec<_>>()
        );
    }

    #[test]
    fn live_channel_upsert_and_remove_preserve_siblings() {
        let r = roles(PERM_VIEW_CHANNEL);
        let mut guild = json!({
            "id": GUILD,
            "channels": [
                { "id": "cat", "type": 4, "name": "Voice Channels", "position": 1 },
                { "id": "v1", "type": 2, "name": "VC-1", "parent_id": "cat", "position": 0 },
                { "id": "v2", "type": 2, "name": "VC-2", "parent_id": "cat", "position": 1 }
            ]
        });

        // A dynamic voice channel created mid-session is added alongside existing ones.
        upsert_guild_channel(
            &mut guild,
            json!({ "id": "v3", "type": 2, "name": "booting up GTA VI (on linux)", "parent_id": "cat", "position": 2 }),
        );
        let listed = collect_voice_channels(guild["channels"].as_array().unwrap(), false, GUILD, &r, &[], "me");
        assert_eq!(
            listed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["VC-1", "VC-2", "booting up GTA VI (on linux)"]
        );

        // Renaming it updates in place without duplicating.
        upsert_guild_channel(
            &mut guild,
            json!({ "id": "v3", "type": 2, "name": "GTA VI live", "parent_id": "cat", "position": 2 }),
        );
        let listed = collect_voice_channels(guild["channels"].as_array().unwrap(), false, GUILD, &r, &[], "me");
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[2].name, "GTA VI live");

        // Deleting it removes only that channel; deleting the rest empties the list.
        assert!(remove_guild_channel(&mut guild, "v3"));
        assert!(!remove_guild_channel(&mut guild, "v3"));
        assert!(remove_guild_channel(&mut guild, "v1"));
        assert!(remove_guild_channel(&mut guild, "v2"));
        assert!(collect_voice_channels(guild["channels"].as_array().unwrap(), false, GUILD, &r, &[], "me").is_empty());
    }

    #[test]
    fn channel_structure_change_distinguishes_permissions_from_metadata() {
        let base = json!({
            "id": "c1",
            "type": 0,
            "name": "general",
            "parent_id": "cat1",
            "position": 1,
            "topic": "old",
            "rate_limit_per_user": 0,
            "permission_overwrites": []
        });
        let topic_only = json!({
            "id": "c1",
            "type": 0,
            "name": "general",
            "parent_id": "cat1",
            "position": 1,
            "topic": "new topic",
            "rate_limit_per_user": 5,
            "permission_overwrites": []
        });
        assert!(!channel_structure_changed(Some(&base), &topic_only));

        let hidden = json!({
            "id": "c1",
            "type": 0,
            "name": "general",
            "parent_id": "cat1",
            "position": 1,
            "topic": "old",
            "permission_overwrites": [{ "id": GUILD, "type": 0, "allow": "0", "deny": PERM_VIEW_CHANNEL.to_string() }]
        });
        assert!(channel_structure_changed(Some(&base), &hidden));
        assert!(channel_structure_changed(None, &base));
    }

    #[test]
    fn merge_guild_snapshot_updates_rest_fields_and_keeps_gateway_fields() {
        let mut existing = json!({
            "id": GUILD,
            "name": "old",
            "channels": [{ "id": "c1" }, { "id": "c2" }],
            "roles": [{ "id": GUILD, "permissions": "1024" }],
            "members": [
                { "user": { "id": "me" }, "roles": ["r1"] },
                { "user": { "id": "other" }, "roles": ["r2"] }
            ],
            "threads": [{ "id": "t1" }],
            "voice_states": [{ "user_id": "other", "channel_id": "v1" }]
        });
        let refreshed = json!({
            "id": GUILD,
            "name": "new",
            "channels": [{ "id": "c1" }],
            "roles": [{ "id": GUILD, "permissions": "0" }],
            "members": [{ "user": { "id": "me" }, "roles": [] }]
        });
        merge_guild_snapshot(&mut existing, &refreshed);
        assert_eq!(existing["name"], "new");
        assert_eq!(existing["channels"].as_array().unwrap().len(), 1);
        assert_eq!(existing["roles"][0]["permissions"], "0");
        assert_eq!(existing["members"].as_array().unwrap().len(), 2);
        assert_eq!(existing["members"][0]["roles"], json!([]));
        assert_eq!(existing["members"][1]["user"]["id"], "other");
        assert_eq!(existing["threads"][0]["id"], "t1");
        assert_eq!(existing["voice_states"][0]["user_id"], "other");
    }
}
