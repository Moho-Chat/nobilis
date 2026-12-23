//! A conversation's settings, for the window's settings dialog: what a space is called, its emoji, description and
//! guidelines, and whether history is on - read fresh from Google, and saved one change at a time.
//!
//! These are what a consumer Google account's spaces have (the web app's "Space details" and "Turn off history", seen
//! live 2026-11-27).
//!
//! A Google Workspace space also has permissions: who may post, reply, react, mention everybody, manage members and so
//! on. The published schema (`SpacePermissions` in `proto/googlechat.proto`) says how to read them, so they are shown,
//! and a space whose posting is kept to its managers is read-only for the others. It has not been seen live. Saving
//! them would need the value of `UpdateGroupRequest`'s update mask that names them, which is published nowhere, so they
//! are not changed from here. Nor is there anything for the access level (restricted or discoverable): the enum
//! `GroupVisibility.GroupVisibilityState` is known and the field that carries it is not. Pinning and deleting have no
//! permission type of their own.

use super::{people, pb, world, Group, Handle};
use crate::model::Buffer;
use crate::state::AppState;
use serde_json::{json, Value};

fn group_of(buffer: &Buffer) -> Result<Group, String> {
    buffer.remote_id.as_deref().and_then(Group::from_remote_id).ok_or_else(|| "not a Google Chat conversation".to_string())
}

/// The conversation's settings as they are now.
pub async fn read(handle: &Handle, buffer: &Buffer) -> Result<Value, String> {
    let group = group_of(buffer)?;
    let response = handle.api.get_group(&group).await.map_err(|e| e.to_string())?;
    let g = response.group.unwrap_or_default();
    let details = g.group_details.clone().unwrap_or_default();
    let history_off = super::retention::is_ephemeral(g.retention_settings.as_ref());
    let own_id = handle.world().own_id.clone();
    let own_role = response
        .memberships
        .iter()
        .find(|m| m.id.as_ref().and_then(|i| i.member_id.as_ref()).and_then(|m| m.id.as_ref()).is_some_and(|id| matches!(id, pb::member_id::Id::UserId(u) if u.id() == own_id)))
        .map(|m| m.membership_role());
    let manager = own_role.is_some_and(world::manages);
    let (emoji, name) = {
        let mut world = handle.world();
        let conversation = world.conversations.entry(group.clone()).or_default();
        conversation.history_off = history_off;
        (conversation.emoji.clone().unwrap_or_default(), g.name.clone().or_else(|| conversation.name.clone()).unwrap_or_default())
    };
    Ok(json!({
        "isSpace": !group.is_dm(),
        "name": name,
        "emoji": emoji,
        "description": details.description.unwrap_or_default(),
        "guidelines": details.guidelines.unwrap_or_default(),
        "historyOn": !history_off,
        // Whether this account manages the space. Google decides what it accepts; this only says what to expect.
        "manager": manager,
        "permissions": permissions(&g),
    }))
}

/// A Workspace space's permissions, by who has each; null for a consumer account's, which has none. An empty list is a
/// Workspace space of which Google said nothing.
fn permissions(g: &pb::Group) -> Value {
    use pb::SpacePermissionType as P;
    let given = g.space_permissions.as_ref();
    let workspace = g.organization_info.as_ref().is_some_and(|o| o.customer_info.is_some());
    if given.is_none() && !workspace {
        return Value::Null;
    }
    let list = given.map(|p| p.space_permission.as_slice()).unwrap_or_default();
    let rows = list.iter().filter_map(|p| {
        let label = match p.space_permission_type() {
            P::PostMessages => "Post messages",
            P::ReplyToMessages => "Reply to messages",
            P::ReactToMessages => "React to messages",
            P::AtMentionAll => "Mention everyone with @all",
            P::ManageMembers => "Add and remove people",
            P::EditSpaceProfile => "Change the space's name, picture and details",
            P::ToggleHistory => "Turn history on and off",
            P::ViewTasks => "See tasks",
            P::ManageApps => "Add and remove apps",
            P::ManageWebhooks => "Add and remove webhooks",
            P::Unspecified => return None,
        };
        let role = p.role_permission.as_ref()?;
        Some(json!({ "label": label, "managers": role.owners_allowed(), "members": role.members_allowed() }))
    });
    Value::Array(rows.collect())
}

/// Whether a space lets this account write in it; `None` where the space does not say. A member who may still reply
/// can write: Google refuses the message that begins a topic.
fn may_write(g: &pb::Group, manager: bool) -> Option<bool> {
    use pb::SpacePermissionType as P;
    let list = &g.space_permissions.as_ref()?.space_permission;
    let may = |kind: P| {
        let role = list.iter().find(|p| p.space_permission_type() == kind)?.role_permission.as_ref()?;
        Some(if manager { role.owners_allowed() } else { role.members_allowed() })
    };
    let post = may(P::PostMessages)?;
    Some(post || may(P::ReplyToMessages).unwrap_or(false))
}

/// Takes from a space, where it says, whether this account may write in it.
pub fn apply_posting(state: &AppState, buffer: &Buffer, g: Option<&pb::Group>, manager: bool) {
    if let Some(may) = g.and_then(|g| may_write(g, manager)) {
        state.runtime.set_buffer_read_only(state, &buffer.id, (!may).then_some("Only space managers can post here"));
    }
}

/// Applies what changed. Answers the conversation's buffer id, which a rename changes.
pub async fn save(state: &AppState, handle: &Handle, buffer: &Buffer, params: &Value) -> Result<Value, String> {
    let group = group_of(buffer)?;
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::to_string);
    let mut done: Vec<&str> = Vec::new();
    if let Some(on) = params.get("historyOn").and_then(Value::as_bool) {
        people::set_history_state(state, handle, buffer, on).await.map_err(|e| format!("history: {e}"))?;
        done.push("history");
    }
    if group.is_dm() {
        return Ok(json!({ "ok": true, "bufferId": buffer.id, "changed": done }));
    }
    if let Some(emoji) = text("emoji") {
        people::set_space_emoji(handle, buffer, &emoji).await.map_err(|e| format!("emoji: {e}"))?;
        let mut world = handle.world();
        if let Some(c) = world.conversations.get_mut(&group) {
            c.emoji = Some(emoji.trim().to_string()).filter(|e| !e.is_empty());
        }
        done.push("emoji");
    }
    let description = text("description");
    let guidelines = text("guidelines");
    if description.is_some() || guidelines.is_some() {
        people::set_space_details(state, handle, buffer, description.as_deref(), guidelines.as_deref()).await.map_err(|e| format!("details: {e}"))?;
        done.push("details");
    }
    let mut buffer_id = buffer.id.clone();
    if let Some(name) = text("name").map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
        people::rename_space(state, handle, buffer, &name).await.map_err(|e| format!("name: {e}"))?;
        if let Some(b) = super::world::buffer_of(state, &handle.account_id, &group) {
            buffer_id = b.id;
        }
        done.push("name");
    }
    Ok(json!({ "ok": true, "bufferId": buffer_id, "changed": done }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pb::SpacePermissionType as P;

    fn space(permissions: &[(P, bool, bool)]) -> pb::Group {
        let space_permission = permissions
            .iter()
            .map(|(kind, owners, members)| pb::SpacePermission {
                space_permission_type: Some(*kind as i32),
                role_permission: Some(pb::RolePermission { owners_allowed: Some(*owners), members_allowed: Some(*members), invitees_allowed: None }),
            })
            .collect();
        pb::Group { space_permissions: Some(pb::SpacePermissions { space_permission }), ..Default::default() }
    }

    #[test]
    fn a_consumer_space_has_no_permissions_to_show() {
        assert_eq!(permissions(&pb::Group::default()), Value::Null);
        let consumer = pb::OrganizationInfo { consumer_info: Some(pb::organization_info::ConsumerInfo {}), customer_info: None };
        assert_eq!(permissions(&pb::Group { organization_info: Some(consumer), ..Default::default() }), Value::Null);
        assert_eq!(may_write(&pb::Group::default(), false), None);
    }

    #[test]
    fn a_workspace_space_shows_them_and_one_that_sent_none_says_so() {
        let customer = pb::OrganizationInfo { consumer_info: None, customer_info: Some(pb::organization_info::CustomerInfo { customer_id: None }) };
        assert_eq!(permissions(&pb::Group { organization_info: Some(customer), ..Default::default() }), json!([]));
        assert_eq!(
            permissions(&space(&[(P::AtMentionAll, true, false), (P::Unspecified, true, true)])),
            json!([{ "label": "Mention everyone with @all", "managers": true, "members": false }])
        );
    }

    #[test]
    fn posting_kept_to_managers_is_read_only_for_the_rest() {
        let announcements = space(&[(P::PostMessages, true, false), (P::ReplyToMessages, true, false)]);
        assert_eq!(may_write(&announcements, false), Some(false));
        assert_eq!(may_write(&announcements, true), Some(true));
        assert_eq!(may_write(&space(&[(P::PostMessages, true, false), (P::ReplyToMessages, true, true)]), false), Some(true));
        assert_eq!(may_write(&space(&[(P::AtMentionAll, true, false)]), false), None);
    }
}
