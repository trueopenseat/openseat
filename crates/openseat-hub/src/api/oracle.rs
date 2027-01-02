//! The oracle per route: what each route of the API decides today, from its
//! handler, and what the seeded permission sets would decide for it, over
//! every server role, every grant, every visibility and every token scope.
//!
//! The comparison proves the design's goal G-1: the seeded roles give
//! today's access. The rows are the contract that the route table of a later
//! piece must keep; it compares its own table with them.

use super::route_scan::{mounted, normal};
use openseat_auth::access::Who;
use openseat_auth::oracle::{grid, kept, reference};
use openseat_types::api::tokens::{Needed, TokenScope};
use openseat_types::api::{self as types, Route};
use openseat_types::id::SpaceName;
use openseat_types::permissions::{Perm, PermSet, ScopeGrant};
use std::collections::BTreeSet;

/// The least role a request needed on a space, in the checks this file
/// states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Viewer,
    Collaborator,
    Owner,
}

/// What a handler checks today.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Old {
    /// No check of its own.
    Open,
    /// `p.require(n, None)`.
    Signed(Needed),
    /// `require_token_management`.
    Tokens,
    /// `require_admin`.
    Admin,
    /// `may_create_space`, then `p.require(Deploy, Some(name))`.
    CreateSpace,
    /// `space_for` or `space_by_id_for` with this role and scope.
    Space(Role, Needed),
    /// `space_for(Viewer, n)`, then the identity of the owner.
    OwnerPerson(Needed),
    /// `space_for(Collaborator, n)`, then the identity of the owner.
    CollaboratorThenOwner(Needed),
    /// `space_for(Viewer, n)`, then `require_admin`.
    SpaceThenAdmin(Needed),
    /// `space_for(Viewer, n)`, then the owner, or an administrator.
    SpaceThenOwnerOrAdmin(Needed),
    /// Only the dashboard's token reaches it.
    DashboardOnly,
}

/// What the design's route table says the route needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum New {
    Open,
    Account(Perm),
    Space(Perm),
    Server(Perm),
    /// A server permission, once the space is found by `space.open`.
    ServerInSpace(Perm),
    /// The owner's identity, and a scope that gives the permission there.
    OwnerPerson(Perm),
    /// A space permission, then the owner's identity and a scope that gives
    /// the second permission there.
    SpaceThenOwnerPerson(Perm, Perm),
    /// The owner's identity, or the server permission.
    OwnerOrServerInSpace(Perm, Perm),
    DashboardOnly,
}

pub(super) struct Row {
    pub name: &'static str,
    pub route: Route,
    /// What the check follows, when it depends on the target: `""` for a
    /// route with one row.
    pub case: &'static str,
    pub old: Old,
    pub new: New,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Allowed,
    NotFound,
    Forbidden,
}

macro_rules! row {
    ($route:path, $old:expr, $new:expr) => {
        Row {
            name: stringify!($route),
            route: $route,
            case: "",
            old: $old,
            new: $new,
        }
    };
    ($route:path, $case:literal, $old:expr, $new:expr) => {
        Row {
            name: stringify!($route),
            route: $route,
            case: $case,
            old: $old,
            new: $new,
        }
    };
}

/// The routes mounted after the release before AC4. They have no earlier
/// answer, so the oracle has no row for them: a test of their own says what
/// each needs (`tests/roles.rs`, `tests/route_table.rs`,
/// `tests/galaxies.rs`, `tests/galaxy_spaces.rs`).
pub(super) const ADDED: &[Route] = &[
    types::roles::PERMISSIONS,
    types::roles::LIST,
    types::roles::GET,
    types::roles::CREATE,
    types::roles::UPDATE,
    types::roles::DELETE,
    types::tokens::GET,
    types::admin::BINARIES,
    types::galaxies::LIST,
    types::galaxies::CREATE,
    types::galaxies::GET,
    types::galaxies::UPDATE,
    types::galaxies::DELETE,
    types::galaxies::MEMBERS,
    types::galaxies::PUT_MEMBER,
    types::galaxies::DELETE_MEMBER,
    types::galaxies::EVENTS,
    types::galaxies::PUT_BOUNDS,
    types::galaxies::SPACES,
    types::galaxies::CREATE_SPACE,
    types::galaxies::ADOPT,
    types::galaxies::PUT_OFFER,
    types::galaxies::DELETE_OFFER,
    types::galaxies::SPACE_OFFERS,
    types::galaxies::OFFERS,
    types::galaxies::ACCEPT,
    types::galaxies::DECLINE,
    types::galaxies::VOLUMES,
    types::galaxies::VOLUME,
    types::galaxies::CREATE_VOLUME,
    types::galaxies::UPDATE_VOLUME,
    types::galaxies::DELETE_VOLUME,
    types::galaxies::RESTORE_VOLUME,
    types::galaxies::PUT_MOUNT,
    types::galaxies::DELETE_MOUNT,
    types::caches::CLEAR,
];

/// One row per mounted route, and one per case for a route whose check
/// depends on its target.
pub(super) fn rows() -> Vec<Row> {
    use Perm::*;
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
    const V: Role = Role::Viewer;
    const C: Role = Role::Collaborator;
    const O: Role = Role::Owner;
    let read = Needed::Read;
    let deploy = Needed::Deploy;
    let run = Needed::Run;
    let sp = |r, n, p| (Old::Space(r, n), New::Space(p));
    // The row of a route that needs `space` in the role, with the scope.
    macro_rules! space {
        ($route:path, $r:expr, $n:expr, $p:expr) => {{
            let (old, new) = sp($r, $n, $p);
            row!($route, old, new)
        }};
    }
    macro_rules! server {
        ($route:path, $p:expr) => {
            row!($route, Old::Admin, New::Server($p))
        };
    }
    macro_rules! account {
        ($route:path, $n:expr, $p:expr) => {
            row!($route, Old::Signed($n), New::Account($p))
        };
    }
    vec![
        // Open routes.
        row!(t_meta::GET, Old::Open, New::Open),
        row!(t_auth::TOKEN, Old::Open, New::Open),
        row!(t_auth::PASSWORD, Old::Open, New::Open),
        row!(t_auth::DASHBOARD_TOKEN, Old::Open, New::Open),
        row!(t_auth::DASHBOARD_RENEW, Old::Open, New::Open),
        row!(t_device::START, Old::Open, New::Open),
        row!(t_device::TOKEN, Old::Open, New::Open),
        // The dashboard's own.
        row!(
            types::reviews::CREATE,
            Old::DashboardOnly,
            New::DashboardOnly
        ),
        row!(types::reviews::GET, Old::DashboardOnly, New::DashboardOnly),
        // The account's own.
        account!(t_users::ME, read, AccountRead),
        account!(t_spaces::LIST, read, AccountRead),
        account!(t_interpreters::LIST, read, AccountRead),
        account!(t_types::LIST, read, AccountRead),
        account!(t_types::DETECT, read, AccountRead),
        account!(t_integrations::LIST, read, AccountRead),
        account!(t_integrations::GET, read, AccountRead),
        account!(t_integrations::MY_CONNECTIONS, read, AccountRead),
        account!(t_hub::MY_GRANTS, read, AccountRead),
        account!(t_mail::ME, deploy, AccountEdit),
        account!(t_integrations::DISCONNECT_MINE, deploy, AccountEdit),
        account!(t_hub::WITHDRAW_GRANT, deploy, AccountEdit),
        row!(
            t_tokens::LIST,
            "own",
            Old::Tokens,
            New::Account(AccountTokens)
        ),
        row!(
            t_tokens::LIST,
            "another account's",
            Old::Admin,
            New::Server(ServerTokensManage)
        ),
        row!(
            t_tokens::CREATE,
            "own",
            Old::Tokens,
            New::Account(AccountTokens)
        ),
        row!(
            t_tokens::CREATE,
            "another account's",
            Old::Admin,
            New::Server(ServerTokensManage)
        ),
        row!(
            t_tokens::DELETE,
            "own",
            Old::Tokens,
            New::Account(AccountTokens)
        ),
        row!(
            t_tokens::DELETE,
            "another account's",
            Old::Admin,
            New::Server(ServerTokensManage)
        ),
        row!(
            t_spaces::CREATE,
            Old::CreateSpace,
            New::Server(ServerSpacesCreate)
        ),
        // A space.
        space!(t_spaces::GET, V, read, SpaceOpen),
        space!(t_variants::LIST, V, read, SpaceOpen),
        space!(t_params::GET, C, read, SpaceSettingsRead),
        row!(
            t_spaces::UPDATE,
            "the settings",
            Old::Space(C, deploy),
            New::Space(SpaceSettingsEdit)
        ),
        row!(
            t_spaces::UPDATE,
            "self access",
            Old::CollaboratorThenOwner(deploy),
            New::SpaceThenOwnerPerson(SpaceSettingsEdit, SpaceDeploy)
        ),
        space!(t_spaces::DELETE, O, deploy, SpaceDelete),
        space!(t_bundles::UPLOAD, C, deploy, SpaceDeploy),
        space!(t_foreign::UPLOAD, C, deploy, SpaceDeploy),
        space!(t_deployments::CREATE, C, deploy, SpaceDeploy),
        space!(t_deployments::LIST, C, read, SpaceDeploymentsRead),
        space!(t_deployments::GET, C, read, SpaceDeploymentsRead),
        space!(t_deployments::CANCEL, C, deploy, SpaceDeploy),
        space!(t_deployments::LOG, C, read, SpaceLogsRead),
        space!(t_versions::LIST, C, read, SpaceDeploymentsRead),
        space!(t_versions::ACTIVATE, C, deploy, SpaceDeploy),
        space!(t_changes::GET, C, read, SpaceDeploymentsRead),
        space!(t_runs::CREATE, C, run, SpaceRunsStart),
        space!(t_runs::LIST, V, read, SpaceRunsRead),
        space!(t_runs::GET, V, read, SpaceRunsRead),
        row!(
            t_runs::CANCEL,
            "a deployment's run",
            Old::Space(C, deploy),
            New::Space(SpaceDeploy)
        ),
        row!(
            t_runs::CANCEL,
            "another run",
            Old::Space(C, run),
            New::Space(SpaceRunsStart)
        ),
        space!(t_runs::LOG, V, read, SpaceRunsRead),
        space!(t_runs::OUTPUTS, C, read, SpaceOutputsRead),
        space!(t_schedules::GET, C, read, SpaceSettingsRead),
        space!(t_schedules::PUT, C, deploy, SpaceScheduleEdit),
        space!(t_schedules::DELETE, C, deploy, SpaceScheduleEdit),
        space!(t_schedules::PAUSE, C, deploy, SpaceScheduleEdit),
        space!(t_schedules::RESUME, C, deploy, SpaceScheduleEdit),
        space!(t_instances::LIST, C, read, SpaceLogsRead),
        space!(t_instances::RESTART, C, deploy, SpaceDeploy),
        space!(t_logs::LOGS, C, read, SpaceLogsRead),
        space!(t_logs::EVENTS, C, read, SpaceLogsRead),
        space!(t_access::GET, O, read, SpaceAccessRead),
        space!(t_access::PUT, O, deploy, SpaceAccessManage),
        space!(t_addresses::LIST, O, read, SpaceAccessRead),
        space!(t_addresses::ADD, O, deploy, SpaceAddressesManage),
        space!(t_addresses::REMOVE, O, deploy, SpaceAddressesManage),
        space!(t_addresses::SET_PRIMARY, O, deploy, SpaceAddressesManage),
        space!(t_sources::GET, C, read, SpaceSettingsRead),
        space!(t_sources::PUT, C, deploy, SpaceDeploy),
        space!(t_sources::DELETE, C, deploy, SpaceDeploy),
        space!(t_sources::UNFOLLOW, C, deploy, SpaceDeploy),
        space!(t_secrets::LIST, C, read, SpaceSettingsRead),
        space!(t_secrets::PUT, C, deploy, SpaceSecretsEdit),
        space!(t_secrets::DELETE, C, deploy, SpaceSecretsEdit),
        space!(t_secrets::BATCH, C, deploy, SpaceSecretsEdit),
        space!(t_mail::GET, C, read, SpaceSettingsRead),
        space!(t_mail::PUT, O, deploy, SpaceNotificationsManage),
        space!(t_hooks::NOTIFY_GET, C, read, SpaceSettingsRead),
        space!(t_hooks::NOTIFY_PUT, O, deploy, SpaceNotificationsManage),
        space!(t_hooks::NOTIFY_ROTATE, O, deploy, SpaceNotificationsManage),
        space!(t_hooks::NOTIFY_TEST, O, deploy, SpaceNotificationsManage),
        space!(t_hooks::NOTIFY_DELETE, O, deploy, SpaceNotificationsManage),
        space!(t_hub::LIST_ATTACHMENTS, C, read, SpaceSettingsRead),
        // The owner's own acts.
        row!(
            t_hub::ATTACH,
            "personal",
            Old::OwnerPerson(deploy),
            New::OwnerPerson(SpaceDeploy)
        ),
        row!(
            t_hub::ATTACH,
            "service",
            Old::SpaceThenAdmin(deploy),
            New::ServerInSpace(ServerIntegrationsManage)
        ),
        row!(
            t_hub::DETACH,
            "personal",
            Old::OwnerPerson(deploy),
            New::OwnerPerson(SpaceDeploy)
        ),
        row!(
            t_hub::DETACH,
            "service",
            Old::SpaceThenOwnerOrAdmin(deploy),
            New::OwnerOrServerInSpace(SpaceDeploy, ServerIntegrationsManage)
        ),
        row!(
            t_hub::APPROVE,
            Old::OwnerPerson(deploy),
            New::OwnerPerson(SpaceDeploy)
        ),
        // The server.
        server!(t_users::LIST, ServerUsersRead),
        server!(t_users::GET, ServerUsersRead),
        server!(t_users::CREATE, ServerUsersManage),
        server!(t_users::UPDATE, ServerUsersManage),
        server!(t_users::DELETE, ServerUsersManage),
        server!(t_identities::LIST, ServerUsersRead),
        server!(t_identities::CREATE, ServerUsersManage),
        server!(t_identities::DELETE, ServerUsersManage),
        server!(t_groups::LIST, ServerGroupsRead),
        server!(t_groups::GET, ServerGroupsRead),
        server!(t_groups::CREATE, ServerGroupsManage),
        server!(t_groups::PUT, ServerGroupsManage),
        server!(t_groups::DELETE, ServerGroupsManage),
        server!(t_integrations::CREATE, ServerIntegrationsManage),
        server!(t_integrations::DISCOVER, ServerIntegrationsManage),
        server!(t_integrations::UPDATE, ServerIntegrationsManage),
        server!(t_integrations::DELETE, ServerIntegrationsManage),
        server!(t_integrations::DISCONNECT_USER, ServerIntegrationsManage),
        server!(t_admin::STATUS, ServerStatusRead),
        server!(types::backends::LIST, ServerStatusRead),
        server!(types::backends::SET_STATE, ServerBackendsManage),
        server!(types::rebuilds::CREATE, ServerRebuildsManage),
        server!(types::rebuilds::GET, ServerStatusRead),
        server!(types::rebuilds::CANCEL, ServerRebuildsManage),
        server!(types::nodes::LIST, ServerStatusRead),
        server!(types::nodes::CONFIRMATION, ServerStatusRead),
        server!(types::nodes::CONFIRM, ServerNodesManage),
        server!(types::nodes::DRAIN, ServerNodesManage),
        server!(types::images::LIST, ServerStatusRead),
        server!(t_logs::HUB_EVENTS, ServerEventsRead),
        server!(t_mail::TEST, ServerMailTest),
        server!(t_types::CHECK, ServerContentTypesManage),
        server!(t_types::RELOAD, ServerContentTypesManage),
    ]
}

/// What the old functions say about one request, worked out once for all the
/// rows.
struct OldFacts {
    /// An account whose server role this release does not know. Today it is
    /// taken for a visitor who signed in as none. AC4 states what stands
    /// (the design plan's Notes 19): it holds what a visitor holds, which is
    /// `space.open` in a public space, and no other space permission. The
    /// old checks gave it every viewer-level route of a public space too.
    visitor_only: bool,
    opens: bool,
    deploy: bool,
    owner_role: bool,
    admin: bool,
    may_create: bool,
    may_tokens: bool,
    is_owner: bool,
    /// Whether the scopes cover each need, for the space asked about.
    covers: [bool; 4],
    /// The same, for a request about no space.
    covers_none: [bool; 4],
}

const NEEDS: [Needed; 4] = [Needed::Read, Needed::Deploy, Needed::Run, Needed::Admin];

fn at(n: Needed) -> usize {
    NEEDS.iter().position(|x| *x == n).expect("a need")
}

impl OldFacts {
    fn of(case: &grid::Case, scopes: Option<&[TokenScope]>, name: &SpaceName) -> OldFacts {
        let s = &case.subject;
        let access = case.space.access();
        OldFacts {
            visitor_only: s.role == openseat_store::model::ServerRole::Unknown,
            opens: kept::may_open(Who::User(s), &access),
            deploy: kept::may_deploy(s, &access),
            owner_role: kept::may_manage_access(s, &access),
            admin: kept::may_administer(s) && kept::allows_credential(scopes, Needed::Admin, None),
            may_create: kept::may_create_space(s),
            may_tokens: kept::may_manage_tokens(scopes),
            is_owner: case.space.owner.is_user(s.user_id),
            covers: NEEDS.map(|n| kept::allows_credential(scopes, n, Some(name))),
            covers_none: NEEDS.map(|n| kept::allows_credential(scopes, n, None)),
        }
    }

    fn outcome(&self, row: &Row) -> Outcome {
        let judged = |ok: bool| {
            if ok {
                Outcome::Allowed
            } else {
                Outcome::Forbidden
            }
        };
        let in_space = |ok: bool| {
            if self.opens {
                judged(ok)
            } else {
                Outcome::NotFound
            }
        };
        let covers = |n: Needed| self.covers[at(n)];
        match row.old {
            Old::Open | Old::DashboardOnly => unreachable!("not compared"),
            Old::Signed(n) => judged(self.covers_none[at(n)]),
            Old::Tokens => judged(self.may_tokens),
            Old::Admin => judged(self.admin),
            Old::CreateSpace => judged(self.may_create && covers(Needed::Deploy)),
            Old::Space(role, n) => {
                let holds = match role {
                    // The one row of the oracle that AC4 changes: what a
                    // visitor holds is `space.open` only.
                    Role::Viewer => !self.visitor_only || row.new == New::Space(Perm::SpaceOpen),
                    Role::Collaborator => self.deploy,
                    Role::Owner => self.owner_role,
                };
                in_space(holds && covers(n))
            }
            Old::OwnerPerson(n) => in_space(covers(n) && self.is_owner),
            Old::CollaboratorThenOwner(n) => in_space(self.deploy && covers(n) && self.is_owner),
            Old::SpaceThenAdmin(n) => in_space(covers(n) && self.admin),
            Old::SpaceThenOwnerOrAdmin(n) => in_space(covers(n) && (self.is_owner || self.admin)),
        }
    }
}

/// What the seeded sets say about one request, worked out once.
struct NewFacts {
    here: PermSet,
    here_in_scope: PermSet,
    in_name: PermSet,
    server_none: PermSet,
    server_at_name: PermSet,
    is_owner: bool,
}

impl NewFacts {
    fn of(case: &grid::Case, scopes: Option<&[TokenScope]>, name: &SpaceName) -> NewFacts {
        let s = &case.subject;
        let grant = ScopeGrant::of_scopes(scopes);
        let here = reference::space_permissions(s, &case.space.access());
        let server = reference::server_permissions(s.role);
        NewFacts {
            here,
            here_in_scope: here & grant.covers(Some(name)),
            in_name: grant.covers(Some(name)),
            server_none: server & grant.covers(None),
            // `POST /spaces` asks for the name it creates.
            server_at_name: server & grant.covers(Some(name)),
            is_owner: case.space.owner.is_user(s.user_id),
        }
    }

    fn outcome(&self, row: &Row) -> Outcome {
        let judged = |ok: bool| {
            if ok {
                Outcome::Allowed
            } else {
                Outcome::Forbidden
            }
        };
        let in_space = |ok: bool| {
            if self.here.contains(Perm::SpaceOpen) {
                judged(ok)
            } else {
                Outcome::NotFound
            }
        };
        let server_holds = |p: Perm| {
            let set = if p == Perm::ServerSpacesCreate {
                self.server_at_name
            } else {
                self.server_none
            };
            set.contains(p)
        };
        match row.new {
            New::Open | New::DashboardOnly => unreachable!("not compared"),
            New::Account(p) | New::Server(p) => judged(server_holds(p)),
            New::Space(p) => in_space(self.here_in_scope.contains(p)),
            New::ServerInSpace(p) => in_space(server_holds(p)),
            New::OwnerPerson(p) => in_space(self.is_owner && self.in_name.contains(p)),
            New::SpaceThenOwnerPerson(held, scope) => in_space(
                self.here_in_scope.contains(held) && self.is_owner && self.in_name.contains(scope),
            ),
            New::OwnerOrServerInSpace(own, p) => {
                in_space((self.is_owner && self.in_name.contains(own)) || server_holds(p))
            }
        }
    }
}

/// What the old check says for the request.
pub(super) fn old_outcome(
    row: &Row,
    case: &grid::Case,
    scopes: Option<&[TokenScope]>,
    name: &SpaceName,
) -> Outcome {
    OldFacts::of(case, scopes, name).outcome(row)
}

/// The same request, decided by the seeded sets.
pub(super) fn new_outcome(
    row: &Row,
    case: &grid::Case,
    scopes: Option<&[TokenScope]>,
    name: &SpaceName,
) -> Outcome {
    NewFacts::of(case, scopes, name).outcome(row)
}

fn scope_text(scopes: Option<&[TokenScope]>) -> String {
    match scopes {
        None => "session".to_owned(),
        Some(held) => held
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("+"),
    }
}

/// Every comparison of every row, as lines of the differences.
fn differences() -> (usize, Vec<String>) {
    let rows: Vec<Row> = rows()
        .into_iter()
        .filter(|r| !matches!(r.old, Old::Open | Old::DashboardOnly))
        .collect();
    let names: [SpaceName; 2] = [grid::IN.parse().unwrap(), grid::OTHER.parse().unwrap()];
    let cases = grid::cases();
    let sets = grid::scope_sets();
    let (mut compared, mut found) = (0, Vec::new());
    for case in &cases {
        for scopes in &sets {
            for name in &names {
                let old = OldFacts::of(case, scopes.as_deref(), name);
                let new = NewFacts::of(case, scopes.as_deref(), name);
                for row in &rows {
                    let (o, n) = (old.outcome(row), new.outcome(row));
                    compared += 1;
                    if o != n {
                        found.push(format!(
                            "{} {} [{}] | {} | {} | {name} | {o:?} -> {n:?}",
                            row.route.method,
                            row.route.path,
                            row.case,
                            case.label,
                            scope_text(scopes.as_deref()),
                        ));
                    }
                }
            }
        }
    }
    eprintln!(
        "oracle: {} routes in {} rows, {} cases, {} scope sets, {} names: {compared} \
         comparisons, {} differences",
        rows.iter()
            .map(|r| (r.route.method.as_str(), r.route.path))
            .collect::<BTreeSet<_>>()
            .len(),
        rows.len(),
        cases.len(),
        sets.len(),
        names.len(),
        found.len()
    );
    (compared, found)
}

#[test]
fn every_mounted_route_has_a_row_of_the_oracle() {
    let listed: BTreeSet<String> = rows().iter().map(|r| normal(r.name)).collect();
    let added: BTreeSet<String> = super::route_table::table()
        .iter()
        .filter(|r| ADDED.contains(&r.route))
        .map(|r| normal(r.name))
        .collect();
    assert_eq!(added.len(), ADDED.len(), "every added route has a row");
    assert!(
        listed.is_disjoint(&added),
        "a route is in the oracle and in ADDED: {:?}",
        listed.intersection(&added).collect::<Vec<_>>()
    );
    let listed: BTreeSet<String> = listed.union(&added).cloned().collect();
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
        "routes without a row of the oracle: {missing:?}"
    );
    let unknown: Vec<_> = listed
        .difference(&mounted)
        .filter(|n| !open_but_not_mounted.contains(&n.as_str()))
        .collect();
    assert!(
        unknown.is_empty(),
        "rows for routes the router does not mount: {unknown:?}"
    );
}

#[test]
fn a_route_whose_check_depends_on_its_target_has_a_row_for_each_case() {
    let rows = rows();
    let mut seen = BTreeSet::new();
    for r in &rows {
        assert!(
            seen.insert((r.route.method.as_str(), r.route.path, r.case)),
            "{} {} [{}] has two rows",
            r.route.method,
            r.route.path,
            r.case
        );
    }
    let mut with_cases = BTreeSet::new();
    for r in &rows {
        let all: Vec<&Row> = rows.iter().filter(|o| o.name == r.name).collect();
        if all.len() == 1 {
            assert_eq!(r.case, "", "{} has one row and a case", r.name);
        } else {
            assert!(
                all.len() >= 2 && all.iter().all(|o| !o.case.is_empty()),
                "{} has several rows, and one without a case",
                r.name
            );
            with_cases.insert(normal(r.name));
        }
    }
    assert_eq!(
        with_cases,
        BTreeSet::from(
            [
                "t_tokens::LIST",
                "t_tokens::CREATE",
                "t_tokens::DELETE",
                "t_hub::ATTACH",
                "t_hub::DETACH",
                "t_runs::CANCEL",
                "t_spaces::UPDATE",
            ]
            .map(String::from)
        )
    );
}

#[test]
fn the_open_and_dashboard_rows_agree_in_both_columns() {
    for r in rows() {
        assert_eq!(r.old == Old::Open, r.new == New::Open, "{}", r.name);
        assert_eq!(
            r.old == Old::DashboardOnly,
            r.new == New::DashboardOnly,
            "{}",
            r.name
        );
    }
}

#[test]
fn every_route_answers_as_before_for_every_role_grant_visibility_and_scope() {
    let (compared, found) = differences();
    assert!(compared > 1_000_000, "{compared} comparisons");
    assert!(
        found.is_empty(),
        "{} differences, the first 20:\n{}",
        found.len(),
        found
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// The design's table (§1, `server.integrations.manage`) names only the
/// server permission for detaching a service integration. The handler also
/// lets the owner of the space do it (`attachments::detach_noting`: "the
/// owner may detach whatever is attached to their space"). The row says
/// both. This test keeps the finding: with the permission alone, the answer
/// of an owner who is not an administrator would change, from allowed to
/// forbidden, and nothing else would. The route table of a later piece must
/// carry the owner's part, or the design must say that it is dropped.
#[test]
fn detaching_a_service_integration_is_also_the_owners_and_the_permission_alone_would_change_that() {
    let row = rows()
        .into_iter()
        .find(|r| r.route == types::hub_socket::DETACH && r.case == "service")
        .expect("the row");
    let alone = Row {
        new: New::ServerInSpace(Perm::ServerIntegrationsManage),
        ..row
    };
    let names: [SpaceName; 2] = [grid::IN.parse().unwrap(), grid::OTHER.parse().unwrap()];
    let (mut changed, mut other) = (0, 0);
    for case in grid::cases() {
        for scopes in grid::scope_sets() {
            for name in &names {
                let old = old_outcome(&alone, &case, scopes.as_deref(), name);
                let new = new_outcome(&alone, &case, scopes.as_deref(), name);
                if old == new {
                    continue;
                }
                let by_owner = case.space.owner.is_user(case.subject.user_id);
                if old == Outcome::Allowed && new == Outcome::Forbidden && by_owner {
                    changed += 1;
                } else {
                    other += 1;
                }
            }
        }
    }
    assert!(
        changed > 0,
        "the permission alone would not change anything"
    );
    assert_eq!(other, 0, "no other answer would change");
}

/// The route table of the Hub, called with the production decision function,
/// answers as the old checks did, for every route and case.
#[test]
fn the_route_table_decides_as_the_oracle_for_every_route_and_case() {
    use super::route_table::check::{Facts, Refusal, Where, decide};
    use super::route_table::{Need, row_for};
    use openseat_auth::access;
    let rows: Vec<Row> = rows()
        .into_iter()
        .filter(|r| !matches!(r.old, Old::Open | Old::DashboardOnly))
        .collect();
    let names: [SpaceName; 2] = [grid::IN.parse().unwrap(), grid::OTHER.parse().unwrap()];
    let cases = grid::cases();
    let sets = grid::scope_sets();
    // The need of each row, as the handler checks it.
    let needs: Vec<Vec<Need>> = rows
        .iter()
        .map(|r| {
            let table_row = row_for(&r.route);
            match table_row.case(r.case) {
                None => vec![table_row.need],
                // An owner's act on a row of a space permission comes in
                // addition to it.
                Some(case @ Need::OwnerPerson { .. })
                    if matches!(table_row.need, Need::Space(_)) =>
                {
                    vec![table_row.need, case]
                }
                Some(case) => vec![case],
            }
        })
        .collect();
    let (mut compared, mut found) = (0, Vec::new());
    for case in &cases {
        let s = &case.subject;
        let held = access::space_permissions(s, &case.space.access());
        let server = access::server_permissions(s);
        for scopes in &sets {
            for name in &names {
                let old = OldFacts::of(case, scopes.as_deref(), name);
                let facts = Facts {
                    held,
                    server,
                    grant: ScopeGrant::of_scopes(scopes.as_deref()),
                    is_owner: case.space.owner.is_user(s.user_id),
                    // No route of the old table names a galaxy.
                    galaxy_owned: false,
                    galaxy: PermSet::EMPTY,
                    offered: false,
                };
                for (row, need) in rows.iter().zip(&needs) {
                    let at = match row.old {
                        Old::Admin | Old::Signed(_) | Old::Tokens => Where::Server,
                        Old::CreateSpace => Where::Create(name),
                        _ => Where::Space(name),
                    };
                    let decided = need.iter().try_for_each(|n| decide(*n, &facts, at));
                    let got = match decided {
                        Ok(()) => Outcome::Allowed,
                        Err(Refusal::NotFound) => Outcome::NotFound,
                        Err(_) => Outcome::Forbidden,
                    };
                    let was = old.outcome(row);
                    compared += 1;
                    if got != was {
                        found.push(format!(
                            "{} {} [{}] | {} | {} | {name} | {was:?} -> {got:?}",
                            row.route.method,
                            row.route.path,
                            row.case,
                            case.label,
                            scope_text(scopes.as_deref()),
                        ));
                    }
                }
            }
        }
    }
    assert!(compared > 1_000_000, "{compared} comparisons");
    assert!(
        found.is_empty(),
        "{} differences, the first 20:\n{}",
        found.len(),
        found
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
