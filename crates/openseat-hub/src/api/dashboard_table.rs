//! What a token of the `dashboard` form may do (design `dashboard.md`, §4):
//! one table, with every route of the API in it.
//!
//! The Hub looks a request up here, by method and path template, when it
//! authenticates a caller with such a token ([`super::Caller`]). A route
//! that is not in the table is refused, so that a route added later and
//! not listed can never be reached by the dashboard's token; and a test
//! fails until the route is listed ([`tests::every_route_is_in_the_table`]).
//!
//! | Rule | What the token does there |
//! | --- | --- |
//! | `Open` | The route takes no token of its own (or does its own check). |
//! | `Read` | Answers what the user's role allows. |
//! | `ReadAsAdmin` | A `Read` that also carries the `admin` scope for an administrator whose sign-in by proof is within fifteen minutes (C7), for what only an administrator is shown in it; for anyone else it is a plain `Read`, never a refusal. |
//! | `AdminRead` | The same, but an administrator's read needs a sign-in by proof within fifteen minutes (C7). |
//! | `Allow(needed)` | Performs it, with the one scope it takes. |
//! | `Refuse` | `403 auth.review_required`. |

use openseat_types::api::tokens::Needed;
use openseat_types::api::{self as types, Route};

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

/// The rule for a request: its method and the template of the route that
/// matched. A request the table does not know is refused.
pub fn rule_of(method: &str, template: &str) -> Rule {
    table()
        .iter()
        .find(|e| e.route.method.as_str() == method && e.route.path == template)
        .map_or(Rule::Refuse, |e| e.rule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::Method;
    use std::collections::BTreeSet;

    /// The names of the routes `router` mounts, as its source writes them:
    /// `&t_runs::CREATE` in a `.mount(` and `t_types::DETECT.path` in a
    /// `.route(`.
    fn mounted() -> BTreeSet<String> {
        let source = include_str!("mod.rs");
        let start = source.find("pub fn router(").expect("the router");
        let end = source[start..].find("let hub = ").expect("its end") + start;
        let body = &source[start..end];
        let mut names = BTreeSet::new();
        for (at, _) in body
            .match_indices("&t_")
            .chain(body.match_indices("&types::"))
        {
            names.insert(path_at(&body[at + 1..]));
        }
        for (at, _) in body.match_indices(".path") {
            let before = &body[..at];
            let from = before
                .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
                .map_or(0, |i| i + 1);
            names.insert(before[from..].to_owned());
        }
        names
    }

    fn path_at(text: &str) -> String {
        text.chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
            .collect()
    }

    fn normal(name: &str) -> String {
        name.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn every_route_is_in_the_table() {
        let listed: BTreeSet<String> = table().iter().map(|e| normal(e.name)).collect();
        let mounted = mounted();
        assert!(
            mounted.len() > 80,
            "the scan found {} routes",
            mounted.len()
        );
        let open_but_not_mounted = ["t_auth::DASHBOARD_TOKEN", "t_auth::DASHBOARD_RENEW"];
        let missing: Vec<_> = mounted.difference(&listed).collect();
        assert!(
            missing.is_empty(),
            "routes of the router that the dashboard's table does not list (give each a rule \
             in api/dashboard_table.rs): {missing:?}"
        );
        let unknown: Vec<_> = listed
            .difference(&mounted)
            .filter(|n| !open_but_not_mounted.contains(&n.as_str()))
            .collect();
        assert!(
            unknown.is_empty(),
            "rows of the table for routes the router does not mount: {unknown:?}"
        );
    }

    #[test]
    fn a_route_is_listed_once_and_no_route_has_two_rules() {
        let mut seen = BTreeSet::new();
        for e in table() {
            assert!(
                seen.insert((e.route.method.as_str(), e.route.path)),
                "{} {} has two rows",
                e.route.method,
                e.route.path
            );
        }
    }

    #[test]
    fn what_may_change_is_the_five_actions_and_a_review_and_nothing_else() {
        let allowed: BTreeSet<_> = table()
            .iter()
            .filter(|e| matches!(e.rule, Rule::Allow(_)))
            .map(|e| (e.route.method.as_str(), e.route.path))
            .collect();
        assert_eq!(
            allowed,
            BTreeSet::from([
                ("POST", "/api/v1/spaces/{name}/runs"),
                ("POST", "/api/v1/runs/{id}/cancel"),
                ("POST", "/api/v1/deployments/{id}/cancel"),
                ("POST", "/api/v1/spaces/{name}/schedule/pause"),
                ("POST", "/api/v1/spaces/{name}/schedule/resume"),
                // Prepares a review: changes nothing.
                ("POST", "/api/v1/reviews"),
            ])
        );
    }

    #[test]
    fn nothing_that_is_not_a_read_is_read() {
        for e in table() {
            if matches!(e.rule, Rule::Read | Rule::ReadAsAdmin | Rule::AdminRead) {
                assert_eq!(
                    e.route.method,
                    Method::Get,
                    "{} {} is not a GET, so it is not a read",
                    e.route.method,
                    e.route.path
                );
            }
        }
    }

    #[test]
    fn an_unknown_route_is_refused() {
        assert_eq!(rule_of("GET", "/api/v1/not-yet-written"), Rule::Refuse);
        assert_eq!(
            rule_of("DELETE", "/api/v1/spaces/{name}/runs"),
            Rule::Refuse
        );
    }
}
