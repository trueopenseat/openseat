//! The dashboard's table as it was before the route table, kept as test
//! data: the tests of the route table compare the `dashboard` column and
//! the scopes it gives with it, row by row. Nothing in a release uses it.

use crate::api::ApiResult;
use openseat_auth::Principal;
use openseat_types::api::tokens::Needed;
use openseat_types::api::{self as types, Route};
use openseat_types::{Error, ErrorCode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    Open,
    Read,
    ReadAsAdmin,
    AdminRead,
    Allow(Needed),
    Refuse,
}

/// One row: the route as the router names it, and its rule.
pub struct Entry {
    /// The name in the router's source, for the test that every mounted
    /// route is here.
    pub name: &'static str,
    pub route: Route,
    pub rule: Rule,
}

macro_rules! rows {
    ($($rule:expr => [$($route:path),+ $(,)?]),+ $(,)?) => {
        &[$($(Entry { name: stringify!($route), route: $route, rule: $rule }),+),+]
    };
}

/// Every route of the API, with its rule.
pub fn table() -> &'static [Entry] {
    use types::{
        access as t_access, addresses as t_addresses, admin as t_admin, auth as t_auth,
        bundles as t_bundles, changes as t_changes, content_types as t_types,
        deployments as t_deployments, device as t_device, foreign_bundles as t_foreign,
        groups as t_groups, hooks as t_hooks, hub_socket as t_hub, identities as t_identities,
        instances as t_instances, integrations as t_integrations, interpreters as t_interpreters,
        logs as t_logs, mail as t_mail, meta as t_meta, params as t_params, runs as t_runs,
        schedules as t_schedules, secrets as t_secrets, sources as t_sources, spaces as t_spaces,
        tokens as t_tokens, users as t_users, variants as t_variants, versions as t_versions,
    };
    rows![
        Rule::Open => [
            t_meta::GET,
            t_auth::TOKEN,
            t_auth::PASSWORD,
            t_auth::DASHBOARD_TOKEN,
            t_auth::DASHBOARD_RENEW,
            t_device::START,
            t_device::TOKEN,
        ],
        Rule::Read => [
            t_users::ME,
            t_spaces::LIST,
            t_spaces::GET,
            t_params::GET,
            t_variants::LIST,
            t_deployments::LIST,
            t_deployments::GET,
            t_deployments::LOG,
            t_versions::LIST,
            t_changes::GET,
            t_runs::LIST,
            t_runs::GET,
            t_runs::LOG,
            t_runs::OUTPUTS,
            t_schedules::GET,
            t_logs::LOGS,
            t_logs::EVENTS,
            t_access::GET,
            t_addresses::LIST,
            t_sources::GET,
            t_secrets::LIST,
            t_interpreters::LIST,
            t_types::LIST,
            t_tokens::LIST,
            t_integrations::LIST,
            t_integrations::GET,
            t_integrations::MY_CONNECTIONS,
            t_hub::LIST_ATTACHMENTS,
            t_hub::MY_GRANTS,
            t_mail::GET,
            t_hooks::NOTIFY_GET,
            types::reviews::GET,
        ],
        Rule::ReadAsAdmin => [t_instances::LIST],
        Rule::AdminRead => [
            t_integrations::DISCOVER,
            t_users::LIST,
            t_users::GET,
            t_groups::LIST,
            t_groups::GET,
            t_identities::LIST,
            t_logs::HUB_EVENTS,
            t_admin::STATUS,
            types::backends::LIST,
            types::rebuilds::GET,
            types::nodes::LIST,
            types::nodes::CONFIRMATION,
            types::images::LIST,
        ],
        Rule::Allow(Needed::Run) => [t_runs::CREATE, t_runs::CANCEL],
        Rule::Allow(Needed::Deploy) => [
            t_deployments::CANCEL,
            t_schedules::PAUSE,
            t_schedules::RESUME,
            types::reviews::CREATE,
        ],
        Rule::Refuse => [
            types::nodes::CONFIRM,
            types::nodes::DRAIN,
            t_spaces::CREATE,
            t_spaces::UPDATE,
            t_spaces::DELETE,
            t_bundles::UPLOAD,
            t_deployments::CREATE,
            t_versions::ACTIVATE,
            t_schedules::PUT,
            t_schedules::DELETE,
            t_instances::RESTART,
            t_access::PUT,
            t_addresses::ADD,
            t_addresses::REMOVE,
            t_addresses::SET_PRIMARY,
            t_sources::PUT,
            t_sources::DELETE,
            t_sources::UNFOLLOW,
            t_secrets::PUT,
            t_secrets::DELETE,
            t_secrets::BATCH,
            t_foreign::UPLOAD,
            t_types::DETECT,
            t_types::CHECK,
            t_types::RELOAD,
            t_users::CREATE,
            t_users::UPDATE,
            t_users::DELETE,
            t_identities::CREATE,
            t_identities::DELETE,
            t_groups::CREATE,
            t_groups::PUT,
            t_groups::DELETE,
            t_tokens::CREATE,
            t_tokens::DELETE,
            t_integrations::CREATE,
            t_integrations::UPDATE,
            t_integrations::DELETE,
            t_integrations::DISCONNECT_MINE,
            t_integrations::DISCONNECT_USER,
            t_hub::ATTACH,
            t_hub::DETACH,
            t_hub::APPROVE,
            t_hub::WITHDRAW_GRANT,
            types::backends::SET_STATE,
            types::rebuilds::CREATE,
            types::rebuilds::CANCEL,
            t_mail::PUT,
            t_mail::ME,
            t_mail::TEST,
            t_hooks::NOTIFY_PUT,
            t_hooks::NOTIFY_ROTATE,
            t_hooks::NOTIFY_TEST,
            t_hooks::NOTIFY_DELETE,
        ],
    ]
}

/// The rule for a route. A route the table does not know is refused.
pub fn rule_of(route: &Route) -> Rule {
    table()
        .iter()
        .find(|e| e.route == *route)
        .map_or(Rule::Refuse, |e| e.rule)
}

/// What the old table did with the scopes of a dashboard token, for a rule
/// already looked up.
pub fn apply_rule(p: &mut Principal, rule: Rule, now: i64) -> ApiResult<()> {
    use openseat_types::api::tokens::TokenScope;
    let mut scopes = vec![TokenScope::Read];
    match rule {
        Rule::Open | Rule::Read => {}
        Rule::Allow(Needed::Run) => scopes.push(TokenScope::RUN),
        Rule::Allow(Needed::Deploy) => scopes.push(TokenScope::DEPLOY),
        Rule::Allow(Needed::Read) => {}
        Rule::Allow(Needed::Admin) | Rule::Refuse => {
            return Err(openseat_auth::dashboard::review_required().into());
        }
        Rule::ReadAsAdmin => {
            // A read that shows an administrator more (the node of a pod):
            // the admin scope only with a fresh sign-in; nothing is refused.
            if openseat_auth::oracle::kept::may_administer(&p.subject())
                && p.has_fresh_dashboard_sign_in(now)
            {
                scopes.push(TokenScope::Admin);
            }
        }
        Rule::AdminRead => {
            // An administrator's read: only for a session that signed in by
            // proof a short while ago (C7). Anyone else is answered as
            // their role says, which for these routes is a refusal.
            if openseat_auth::oracle::kept::may_administer(&p.subject()) {
                if !p.has_fresh_dashboard_sign_in(now) {
                    return Err(Error::new(
                        ErrorCode::AuthFreshSigninRequired,
                        "An administrator's reads need a sign-in within the last 15 minutes, \
                         with the password or the provider asked again. Sign in again, and \
                         the dashboard goes on.",
                    )
                    .into());
                }
                scopes.push(TokenScope::Admin);
            }
        }
    }
    p.scopes = Some(scopes.into_iter().map(Into::into).collect());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_table_refuses_what_it_did() {
        let unknown = Route::new(types::Method::Get, "/api/v1/not-yet-written");
        assert_eq!(rule_of(&unknown), Rule::Refuse);
        assert_eq!(rule_of(&types::spaces::LIST), Rule::Read);
        let mut user = openseat_store::conformance::user("someone");
        user.role = openseat_store::model::ServerRole::Publisher;
        let mut p = Principal {
            role: user.role,
            user,
            groups: Vec::new(),
            galaxies: std::sync::Arc::default(),
            scopes: None,
            session: None,
            token: None,
            signed_in_at: None,
            login_token: false,
            session_signed_in_at: None,
            session_started_at: None,
            dashboard: None,
            source_addr: None,
            roles: openseat_auth::permissions::RoleSnapshot::seeded(),
        };
        assert!(apply_rule(&mut p, Rule::Refuse, 0).is_err());
        apply_rule(&mut p, Rule::Read, 0).expect("a read");
        assert_eq!(
            p.scopes,
            Some(vec![openseat_types::api::tokens::TokenScope::Read.into()])
        );
    }
}
