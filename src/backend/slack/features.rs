//! What a workspace's plan lets it do. Slack says so feature by feature (`features.access.policies.list`: on or off, and
//! why), and says it again when the plan changes, a trial ends, or an admin turns one off - so nothing here knows the plans
//! by name, and the window offers only what would work. What Slack does not speak of is offered, and Slack answers for
//! itself. An account connected through a Slack app is refused what Slack keeps for its own apps, whatever the plan.

use super::{events, Handle};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;

pub const POSTING: &str = "manage_channel_posting__access";
pub const RETENTION: &str = "retention_custom_setting__access";
pub const GROUPS: &str = "user_groups__manage";
pub const SHARE_CHANNEL: &str = "slack_connect_channel__access";
pub const SHARE_DM: &str = "slack_connect_dm__access";
const HUDDLE: &str = "huddle__start";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Features {
    /// Each feature Slack has spoken of; empty until it has.
    on: HashMap<String, bool>,
    /// A huddle holds two people only (the free plan).
    pub pairs_only: bool,
    /// Whether a channel may keep its messages for a time of its own: the workspace's setting, beside its plan's.
    own_retention: Option<bool>,
    /// Whether guests may be invited, and channels have managers: every paid plan, and Slack has no feature by that name.
    pub paid: Option<bool>,
    /// Connected through a Slack app: no huddles, drafts, scheduled messages, Slack Connect or channel policies.
    pub through_app: bool,
}

impl Features {
    pub fn may(&self, feature: &str) -> bool {
        if self.through_app && feature != GROUPS {
            return false;
        }
        if feature == RETENTION && self.own_retention == Some(false) {
            return false;
        }
        self.on.get(feature).copied().unwrap_or(true)
    }

    /// Whether what every paid plan has is here.
    pub fn paid(&self) -> bool {
        !self.through_app && self.paid.unwrap_or(true)
    }

    /// Takes in what Slack says, which may be of some features only.
    pub fn absorb(&mut self, policies: &Value) {
        for (name, p) in policies.as_object().into_iter().flatten() {
            if let Some(on) = p["is_enabled"].as_bool() {
                self.on.insert(name.clone(), on);
            }
            if name == HUDDLE {
                self.pairs_only = p["additional_limits"]["huddle_limit"].as_str() == Some("two_users");
            }
        }
    }

    /// As the window reads it.
    pub fn facts(&self) -> Value {
        json!({
            "groups": self.may(GROUPS),
            "shareDms": self.may(SHARE_DM),
            "shareChannels": self.may(SHARE_CHANNEL),
            "posting": self.may(POSTING),
            "retention": self.may(RETENTION),
            "guests": self.paid(),
            "ownApps": !self.through_app,
            "pairsOnly": self.pairs_only,
        })
    }
}

/// Reads what the workspace may do, and tells the window.
pub async fn load(state: &AppState, handle: &Handle) {
    if handle.api.session().cookie.is_empty() {
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).features = Features { through_app: true, ..Default::default() };
        events::tell_workspace(state, handle);
        return;
    }
    let (policies, guests, prefs) = tokio::join!(handle.api.call("features.access.policies.list", &[]), handle.api.call("users.admin.canAddUltraRestricted", &[]), handle.api.call("team.prefs.get", &[]));
    let mut now = Features::default();
    match policies {
        Ok(v) => now.absorb(&v["feature_policies"]),
        Err(e) => tracing::debug!("slack[{}]: what the plan allows: {e}", handle.account_id),
    }
    now.own_retention = prefs.ok().and_then(|p| p["prefs"]["allow_retention_override"].as_bool());
    now.paid = match guests {
        Ok(_) => Some(true),
        Err(super::api::ApiError::Refused { error, .. }) if error == "paid_teams_only" || error == "team_not_paid" => Some(false),
        Err(_) => None,
    };
    // For the probes: what another plan would answer, since a workspace has one plan at a time.
    if let Some(said) = std::env::var("NOBILIS_SLACK_FEATURES").ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        now.absorb(&said);
        now.paid = said["paid"].as_bool().or(now.paid);
    }
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).features = now;
    events::tell_workspace(state, handle);
}

/// `feature_access_policies_updated`: what changed. `team_plan_change`: everything may have.
pub fn event(state: &AppState, handle: &Handle, event: &Value) {
    let said = &event["feature_access_policies"];
    if said.is_object() {
        handle.world.lock().unwrap_or_else(|e| e.into_inner()).features.absorb(said);
        events::tell_workspace(state, handle);
        return;
    }
    handle.world.lock().unwrap_or_else(|e| e.into_inner()).limit_asked.clear();
    let (state, handle) = (state.clone(), handle.clone());
    tokio::spawn(async move { load(&state, &handle).await });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_slack_turned_off_is_off_and_what_it_did_not_name_is_offered() {
        let mut f = Features::default();
        assert!(f.may(POSTING) && f.may(GROUPS));
        f.absorb(&json!({ POSTING: { "is_enabled": false, "reason": "restricted_plan_level" }, "huddle__start": { "is_enabled": true, "additional_limits": { "huddle_limit": "two_users" } } }));
        assert!(!f.may(POSTING) && f.may(GROUPS) && f.pairs_only);
        // An upgrade says only what changed.
        f.absorb(&json!({ POSTING: { "is_enabled": true } }));
        assert!(f.may(POSTING) && f.pairs_only);
        assert_eq!(f.facts()["posting"], json!(true));
    }

    #[test]
    fn an_app_is_offered_only_what_slack_gives_apps() {
        let f = Features { through_app: true, ..Default::default() };
        assert!(f.may(GROUPS) && !f.may(POSTING) && !f.may(SHARE_DM) && !f.paid());
        assert_eq!(f.facts()["ownApps"], json!(false));
        assert_eq!(Features::default().facts()["ownApps"], json!(true));
    }
}
