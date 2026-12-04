//! Slack Connect: channels and direct messages shared with another organisation. An invitation somebody sent the account
//! waits with moho's other invitations; a link to one (`join.slack.com/share/...`, `/shareDM/...`) can be joined with; and
//! a channel can be shared by a link of its own.

use super::{events, media, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

/// What accepting an invitation needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Invite {
    pub id: String,
    pub sig: String,
    pub direct: bool,
    pub channel: String,
    pub private: bool,
}

/// What a shared link names: its signature, and whether it is to a direct message.
pub fn link_of(text: &str) -> Option<(String, bool)> {
    let url = url::Url::parse(text.trim()).ok()?;
    if url.host_str() != Some("join.slack.com") {
        return None;
    }
    let parts: Vec<&str> = url.path_segments()?.collect();
    match parts.as_slice() {
        ["share", sig, ..] if !sig.is_empty() => Some((sig.to_string(), false)),
        ["shareDM", sig, ..] if !sig.is_empty() => Some((sig.to_string(), true)),
        _ => None,
    }
}

/// An invitation as Slack lists it, where it came to this account and waits for an answer.
fn waiting(v: &Value, now: i64) -> Option<(Invite, Value)> {
    if v["direction"].as_str() != Some("incoming") || v["status"].as_str() != Some("sent") || v["acceptances"].as_array().is_some_and(|a| !a.is_empty()) {
        return None;
    }
    if v["date_invalid"].as_i64().is_some_and(|t| t > 0 && t < now) {
        return None;
    }
    let of = |k: &str| [&v[k], &v["invite"][k]].into_iter().find(|x| !x.is_null()).cloned().unwrap_or(Value::Null);
    let channel = &v["invite_payload"]["channel"];
    let direct = v["invite_type"].as_str() == Some("im");
    let invite = Invite {
        id: v["id"].as_str().or(v["invite"]["id"].as_str())?.to_string(),
        sig: of("sig").as_str().unwrap_or("").to_string(),
        direct,
        channel: channel["name"].as_str().unwrap_or("").to_string(),
        private: channel["is_private"].as_bool().unwrap_or(false),
    };
    let (person, team) = (of("inviting_user"), of("inviting_team"));
    let who = person["profile"]["display_name"].as_str().filter(|n| !n.is_empty()).or(person["profile"]["real_name"].as_str()).or(person["name"].as_str()).unwrap_or("Somebody").to_string();
    let team_name = team["name"].as_str().unwrap_or("another organisation").to_string();
    let said = v["invite_payload"]["message"].as_str().or(v["invite"]["message"].as_str()).filter(|m| !m.trim().is_empty()).map(|m| format!(": {m}")).unwrap_or_default();
    let row = json!({
        "roomId": invite.id,
        "name": if direct { who.clone() } else { format!("#{}", invite.channel) },
        "inviter": who,
        "icon": person["profile"]["image_72"].as_str().or(team["icon"]["image_68"].as_str()),
        "isDirect": direct,
        "detail": if direct { format!("{who} of {team_name} would like to message you here{said}") } else { format!("{who} of {team_name} shares this channel with your workspace{said}") },
    });
    Some((invite, row))
}

/// The invitations waiting, read from Slack and told to the window.
pub async fn refresh(state: &AppState, handle: &Handle) -> Result<Vec<Value>> {
    let v = handle.api.call("connectInvites.list", &[("invite_types", json!(["channel", "im"]).to_string())]).await.map_err(|e| anyhow!("{e}"))?;
    let now = chrono::Utc::now().timestamp();
    let (kept, mut rows): (Vec<Invite>, Vec<Value>) = v["connect_invites"].as_array().into_iter().flatten().filter_map(|i| waiting(i, now)).unzip();
    for r in rows.iter_mut() {
        r["avatarUrl"] = json!(r["icon"].as_str().and_then(|u| media::public(&handle.account_id, media::AVATARS, u)));
    }
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).invites = kept;
    state.events.emit("matrixInvites", json!({ "accountId": handle.account_id, "invites": rows }));
    Ok(rows)
}

async fn accept(state: &AppState, handle: &Handle, invite: &Invite) -> Result<()> {
    let err = |e: super::api::ApiError| anyhow!("{e}");
    let answer = if invite.direct {
        handle.api.call("sharedInvites.accept", &[("sig", invite.sig.clone()), ("invite", invite.id.clone())]).await.map_err(err)?
    } else {
        let args = [("sig", invite.sig.clone()), ("invite_id", invite.id.clone()), ("channel_name", invite.channel.clone()), ("is_private", invite.private.to_string()), ("free_trial_accepted", "false".to_string())];
        handle.api.call("conversations.acceptSharedInvite", &args).await.map_err(err)?
    };
    // An admin may have to let it in first; then there is nothing to open yet, and Slack says when there is.
    if let Some(id) = answer["channel"].as_str().or(answer["channel"]["id"].as_str()).or(answer["channel_id"].as_str()) {
        events::fetch_conversation(state, handle, id).await;
    }
    Ok(())
}

/// Accepts an invitation, or lets it be (nobody is told).
pub async fn answer(state: &AppState, handle: &Handle, id: &str, yes: bool) -> Result<()> {
    let invite = handle.world.lock().unwrap_or_else(|e| e.into_inner()).invites.iter().find(|i| i.id == id).cloned().ok_or_else(|| anyhow!("that invitation is no longer there"))?;
    if yes {
        accept(state, handle, &invite).await?;
    } else {
        let method = if invite.direct { "sharedInvites.ignoreInvite" } else { "conversations.ignoreInvite" };
        handle.api.call(method, &[("invite", invite.id.clone())]).await.map_err(|e| anyhow!("{e}"))?;
    }
    let _ = refresh(state, handle).await;
    Ok(())
}

/// Joins with a shared link.
pub async fn join(state: &AppState, handle: &Handle, sig: &str, direct: bool) -> Result<()> {
    if direct {
        return accept(state, handle, &Invite { sig: sig.to_string(), direct, ..Default::default() }).await;
    }
    let v = handle.api.call("conversations.sharedInviteInfo", &[("sig", sig.to_string())]).await.map_err(|e| anyhow!("{e}"))?;
    let i = &v["invite"];
    let channel = [&i["channel"], &i["invite_payload"]["channel"]].into_iter().find(|c| c.is_object()).cloned().unwrap_or(Value::Null);
    let invite = Invite { id: i["id"].as_str().unwrap_or("").to_string(), sig: sig.to_string(), direct, channel: channel["name"].as_str().unwrap_or("").to_string(), private: channel["is_private"].as_bool().unwrap_or(false) };
    accept(state, handle, &invite).await
}

/// A link that shares a channel with another organisation, good for two weeks.
pub async fn share(handle: &Handle, buffer: &Buffer) -> Result<Value> {
    let id = buffer.remote_id.clone().ok_or_else(|| anyhow!("this is not a Slack conversation"))?;
    let v = handle.api.call("conversations.inviteShared", &[("channel", id), ("external_limited", "false".into())]).await.map_err(|e| anyhow!("{e}"))?;
    let (Some(invite), Some(url)) = (v["invite_id"].as_str(), v["url"].as_str()) else { bail!("Slack did not make a link") };
    Ok(json!({ "id": invite, "url": url }))
}

/// A link with which somebody outside the workspace can write to the account.
pub async fn share_dm(handle: &Handle) -> Result<Value> {
    let v = handle.api.call("sharedInvites.getLink", &[]).await.map_err(|e| anyhow!("{e}"))?;
    Ok(json!({ "id": v["id"], "url": v["link"] }))
}

/// Takes such a link back.
pub async fn unshare(handle: &Handle, id: &str, direct: bool) -> Result<()> {
    let (method, name) = if direct { ("sharedInvites.revoke", "id") } else { ("conversations.revokeSharedInvite", "invite_id") };
    handle.api.call(method, &[(name, id.to_string())]).await.map(|_| ()).map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_link_is_told_from_any_other() {
        assert_eq!(link_of("https://join.slack.com/share/enQtABC"), Some(("enQtABC".into(), false)));
        assert_eq!(link_of("https://join.slack.com/shareDM/zt-1-x"), Some(("zt-1-x".into(), true)));
        assert_eq!(link_of("https://join.slack.com/t/acme/shared_invite/zt-1"), None);
        assert_eq!(link_of("https://evil.example/share/x"), None);
    }

    #[test]
    fn an_invitation_waits_until_it_is_answered_or_over() {
        let v = json!({ "direction": "incoming", "status": "sent", "invite_type": "channel", "id": "I1", "date_invalid": 100, "sig": "s", "inviting_team": { "name": "Acme" }, "inviting_user": { "name": "ann" }, "invite_payload": { "channel": { "name": "launch", "is_private": true } } });
        let (i, row) = waiting(&v, 50).unwrap();
        assert_eq!((i.channel.as_str(), i.private, i.sig.as_str()), ("launch", true, "s"));
        assert_eq!((row["name"].as_str(), row["detail"].as_str()), (Some("#launch"), Some("ann of Acme shares this channel with your workspace")));
        assert!(waiting(&v, 200).is_none());
        let mut mine = v.clone();
        mine["direction"] = json!("outgoing");
        assert!(waiting(&mine, 50).is_none());
    }
}
