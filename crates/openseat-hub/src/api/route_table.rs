//! The route table: one row for every route of the API, naming what the
//! route needs (design `roles.md`, §6). One layer checks the row before the
//! handler runs ([`check::layer`]), and the handler asks the `Caller` for
//! the rest. The check itself is [`check::decide`], a pure function.
//!
//! The `dashboard` column says what a token of the `dashboard` form may do
//! there (design `dashboard.md`, §4). A route that has no row is refused,
//! so that a route added later and not listed can never be reached; a test
//! fails until the route is listed
//! ([`tests::every_mounted_route_has_one_row_and_every_row_a_route`]).
//!
//! | `dashboard` | What the token does there |
//! | --- | --- |
//! | `Open` | The route takes no token of its own (or does its own check). |
//! | `Read` | Answers what the user's role allows. For a route that needs a server permission, an administrator's read needs a sign-in by proof within fifteen minutes (C7). |
//! | `Act` | Performs it, with the one scope it takes. |
//! | `Review` | `403 auth.review_required`. |

use openseat_types::api::{self as types, Route};
use openseat_types::permissions::Perm;

pub mod check;
#[cfg(test)]
mod old_dashboard;

/// What a route needs from the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// The route takes no token of its own, or does its own check.
    Open,
    /// An account permission: every enabled account holds these three, and
    /// the credential's scope limits them.
    Account(Perm),
    /// A server permission.
    Server(Perm),
    /// A permission in the space the route names.
    Space(Perm),
    /// The owner of the space, as a person, and a scope that gives the
    /// permission there (AC-46).
    OwnerPerson { scope: Perm },
    /// The owner of the space, or a server permission.
    OwnerOrServer { space: Perm, server: Perm },
    /// A permission in the galaxy the route names (galaxies, GX-56).
    Galaxy(Perm),
    /// A permission in the galaxy the route names, and one in the space it
    /// names, which is in that galaxy.
    GalaxySpace(Perm, Perm),
    /// The account that a live offer of the space names, if it may create
    /// spaces.
    Offered,
    /// Only the dashboard's token reaches it, and the handler asks the
    /// permission itself (`Caller::space_with`).
    DashboardOnly,
}

impl Need {
    fn of_galaxies(self) -> bool {
        match self {
            Need::Galaxy(_) | Need::GalaxySpace(..) | Need::Offered => true,
            Need::Server(perm) => {
                matches!(
                    perm,
                    Perm::ServerGalaxiesCreate | Perm::ServerGalaxiesManage
                )
            }
            Need::Open
            | Need::Account(_)
            | Need::Space(_)
            | Need::OwnerPerson { .. }
            | Need::OwnerOrServer { .. }
            | Need::DashboardOnly => false,
        }
    }
}

/// What a token of the `dashboard` form may do at a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dash {
    Open,
    Read,
    Act,
    Review,
}

/// A route whose need follows its target: the need of a case is asked once the
/// handler knows that the case applies.
#[derive(Debug)]
pub struct Case {
    pub name: &'static str,
    pub need: Need,
    /// Asked beside the row's need, which stands (who switches the space's
    /// access to its own state may also change its settings). Otherwise the
    /// case takes the place of the row's need.
    pub beside: bool,
}

impl Case {
    /// A case that takes the place of the row's need.
    const fn of(name: &'static str, need: Need) -> Case {
        Case {
            name,
            need,
            beside: false,
        }
    }

    /// A case that is asked beside the row's need.
    const fn beside(name: &'static str, need: Need) -> Case {
        Case {
            name,
            need,
            beside: true,
        }
    }
}

/// The access of a space to its own state, switched by the account that owns
/// the space.
pub const SELF_ACCESS: &str = "self access";
/// The same for a galaxy's space, by who manages its access (GX-72).
pub const SELF_ACCESS_IN_A_GALAXY: &str = "self access of a galaxy's space";

/// An integration for the viewers of a galaxy's space, attached and detached
/// by who may deploy there: a galaxy has no owner in person, and who deploys
/// controls the code that asks for the viewers' tokens.
pub const VIEWERS_IN_A_GALAXY: &str = "viewers of a galaxy's space";

/// A new space of a galaxy that is not `private`, by who will manage its
/// access.
pub const OPEN_IN_A_GALAXY: &str = "a new space that is not private";

/// A volume that is counted now, which can take minutes, instead of shown as
/// it was last counted.
pub const MEASURE_NOW: &str = "a volume that is measured now";

#[derive(Debug)]
pub struct Row {
    /// The name in the router's source, for the test that every mounted
    /// route is here.
    pub name: &'static str,
    pub route: Route,
    /// What every case of the route shares.
    pub need: Need,
    pub cases: &'static [Case],
    /// The permissions a handler may ask with `Caller::holds` or
    /// `Caller::holds_in`, to decide what it shows, and nothing else.
    pub also: &'static [Perm],
    pub dashboard: Dash,
}

impl Row {
    /// The need of a case of this row.
    pub fn case(&self, name: &str) -> Option<Need> {
        self.cases.iter().find(|c| c.name == name).map(|c| c.need)
    }

    /// Whether the route is one of galaxies, their volumes or the offers of
    /// their spaces, which a Hub with `galaxies.enabled = false` refuses
    /// (GX-78): every route of `openseat_types::api::galaxies`, and any other
    /// that needs something of a galaxy.
    pub fn of_galaxies(&self) -> bool {
        self.name.starts_with("t_galaxies")
            || std::iter::once(self.need)
                .chain(self.cases.iter().map(|c| c.need))
                .any(Need::of_galaxies)
    }
}

macro_rules! row {
    ($route:path, $need:expr, $dash:expr) => {
        row!($route, $need, $dash, cases: &[], also: &[])
    };
    ($route:path, $need:expr, $dash:expr, also: $also:expr) => {
        row!($route, $need, $dash, cases: &[], also: $also)
    };
    ($route:path, $need:expr, $dash:expr, cases: $cases:expr) => {
        row!($route, $need, $dash, cases: $cases, also: &[])
    };
    ($route:path, $need:expr, $dash:expr, cases: $cases:expr, also: $also:expr) => {
        Row {
            name: stringify!($route),
            route: $route,
            need: $need,
            cases: const { $cases },
            also: $also,
            dashboard: $dash,
        }
    };
}

/// The routes whose read shows more to a person whose power goes beyond their
/// own spaces, and so give the `admin` scope to such a person with a fresh
/// sign-in: the node of a pod, and whom a role reaches (its holders and the
/// tokens that follow it). Without a fresh sign-in the same route answers
/// without them and refuses nothing. Whether the scope is given is decided by
/// the power beyond a fresh sign-in's (§3), not by the seeded `admin` role.
pub const READ_AS_ADMIN: [Route; 3] = [
    types::instances::LIST,
    types::roles::LIST,
    types::roles::GET,
];

/// Every route of the API, with its row.
pub fn table() -> &'static [Row] {
    use types::{
        access as t_access, addresses as t_addresses, admin as t_admin, auth as t_auth,
        bundles as t_bundles, caches as t_caches, changes as t_changes, content_types as t_types,
        deployments as t_deployments, device as t_device, foreign_bundles as t_foreign,
        galaxies as t_galaxies, groups as t_groups, hooks as t_hooks, hub_socket as t_hub,
        identities as t_identities, instances as t_instances, integrations as t_integrations,
        interpreters as t_interpreters, logs as t_logs, mail as t_mail, meta as t_meta,
        params as t_params, roles as t_roles, runs as t_runs, schedules as t_schedules,
        secrets as t_secrets, sources as t_sources, spaces as t_spaces, tokens as t_tokens,
        users as t_users, variants as t_variants, versions as t_versions,
    };
    &[
        row!(t_meta::GET, Need::Open, Dash::Open),
        row!(t_auth::TOKEN, Need::Open, Dash::Open),
        row!(t_auth::PASSWORD, Need::Open, Dash::Open),
        row!(t_auth::DASHBOARD_TOKEN, Need::Open, Dash::Open),
        row!(t_auth::DASHBOARD_RENEW, Need::Open, Dash::Open),
        row!(t_device::START, Need::Open, Dash::Open),
        row!(t_device::TOKEN, Need::Open, Dash::Open),
        row!(types::reviews::CREATE, Need::DashboardOnly, Dash::Act, also: &[
            Perm::SpaceDeploy,
            Perm::SpaceSettingsEdit,
            Perm::SpaceScheduleEdit,
            Perm::SpaceSecretsEdit,
            Perm::SpaceAccessManage,
            Perm::SpaceAddressesManage,
            Perm::SpaceNotificationsManage,
            Perm::SpaceDelete,
        ]),
        row!(types::reviews::GET, Need::DashboardOnly, Dash::Read),
        row!(t_users::ME, Need::Account(Perm::AccountRead), Dash::Read),
        row!(t_spaces::LIST, Need::Account(Perm::AccountRead), Dash::Read),
        row!(
            t_interpreters::LIST,
            Need::Account(Perm::AccountRead),
            Dash::Read
        ),
        row!(t_types::LIST, Need::Account(Perm::AccountRead), Dash::Read, also: &[Perm::ServerStatusRead]),
        row!(
            t_types::DETECT,
            Need::Account(Perm::AccountRead),
            Dash::Review
        ),
        row!(t_integrations::LIST, Need::Account(Perm::AccountRead), Dash::Read, also: &[Perm::ServerIntegrationsManage]),
        row!(t_integrations::GET, Need::Account(Perm::AccountRead), Dash::Read, also: &[Perm::ServerIntegrationsManage]),
        row!(
            t_integrations::MY_CONNECTIONS,
            Need::Account(Perm::AccountRead),
            Dash::Read
        ),
        row!(
            t_hub::MY_GRANTS,
            Need::Account(Perm::AccountRead),
            Dash::Read
        ),
        row!(
            t_galaxies::LIST,
            Need::Account(Perm::AccountRead),
            Dash::Read
        ),
        row!(
            t_galaxies::CREATE,
            Need::Server(Perm::ServerGalaxiesCreate),
            Dash::Review
        ),
        row!(t_galaxies::GET, Need::Galaxy(Perm::GalaxyOpen), Dash::Read),
        row!(
            t_galaxies::UPDATE,
            Need::Galaxy(Perm::GalaxySettingsEdit),
            Dash::Review
        ),
        row!(
            t_galaxies::DELETE,
            Need::Galaxy(Perm::GalaxyDelete),
            Dash::Review
        ),
        row!(
            t_galaxies::MEMBERS,
            Need::Galaxy(Perm::GalaxyOpen),
            Dash::Read
        ),
        row!(
            t_galaxies::PUT_MEMBER,
            Need::Galaxy(Perm::GalaxyMembersManage),
            Dash::Review
        ),
        row!(
            t_galaxies::DELETE_MEMBER,
            Need::Galaxy(Perm::GalaxyMembersManage),
            Dash::Review
        ),
        row!(t_galaxies::EVENTS, Need::Galaxy(Perm::GalaxyEventsRead), Dash::Read, also: &[Perm::ServerStatusRead]),
        row!(
            t_galaxies::PUT_BOUNDS,
            Need::Server(Perm::ServerGalaxiesManage),
            Dash::Review
        ),
        row!(
            t_galaxies::SPACES,
            Need::Galaxy(Perm::GalaxyOpen),
            Dash::Read
        ),
        row!(t_galaxies::CREATE_SPACE, Need::Galaxy(Perm::GalaxySpacesCreate), Dash::Review, cases: &[Case::beside(OPEN_IN_A_GALAXY, Need::Space(Perm::SpaceAccessManage))], also: &[Perm::SpaceSettingsRead, Perm::SpaceLogsRead, Perm::ServerStatusRead]),
        // The space is not in the galaxy yet: `Caller::space_to_adopt`.
        row!(t_galaxies::ADOPT, Need::GalaxySpace(Perm::GalaxySpacesCreate, Perm::SpaceDelete), Dash::Review, also: &[Perm::SpaceSettingsRead, Perm::SpaceLogsRead, Perm::ServerStatusRead]),
        row!(
            t_galaxies::PUT_OFFER,
            Need::GalaxySpace(Perm::GalaxySpacesTransfer, Perm::SpaceOpen),
            Dash::Review
        ),
        row!(
            t_galaxies::DELETE_OFFER,
            Need::GalaxySpace(Perm::GalaxySpacesTransfer, Perm::SpaceOpen),
            Dash::Review
        ),
        row!(t_galaxies::SPACE_OFFERS, Need::Galaxy(Perm::GalaxySpacesTransfer), Dash::Read, also: &[Perm::SpaceOpen]),
        row!(
            t_galaxies::OFFERS,
            Need::Account(Perm::AccountRead),
            Dash::Read
        ),
        row!(t_galaxies::ACCEPT, Need::Offered, Dash::Review, also: &[Perm::SpaceSettingsRead, Perm::SpaceAccessRead, Perm::SpaceLogsRead, Perm::ServerStatusRead]),
        row!(t_galaxies::DECLINE, Need::Offered, Dash::Review),
        row!(
            t_galaxies::VOLUMES,
            Need::Galaxy(Perm::GalaxyOpen),
            Dash::Read
        ),
        row!(t_galaxies::VOLUME, Need::Galaxy(Perm::GalaxyOpen), Dash::Read, cases: &[Case::beside(MEASURE_NOW, Need::Galaxy(Perm::GalaxyVolumesManage))], also: &[Perm::ServerStatusRead]),
        row!(t_galaxies::CREATE_VOLUME, Need::Galaxy(Perm::GalaxyVolumesManage), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_galaxies::UPDATE_VOLUME, Need::Galaxy(Perm::GalaxyVolumesManage), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_galaxies::DELETE_VOLUME, Need::Galaxy(Perm::GalaxyVolumesManage), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_galaxies::RESTORE_VOLUME, Need::Server(Perm::ServerGalaxiesManage), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_galaxies::PUT_MOUNT, Need::GalaxySpace(Perm::GalaxyVolumesManage, Perm::SpaceSettingsEdit), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_galaxies::DELETE_MOUNT, Need::GalaxySpace(Perm::GalaxyVolumesManage, Perm::SpaceSettingsEdit), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_mail::ME, Need::Account(Perm::AccountEdit), Dash::Review),
        row!(
            t_integrations::DISCONNECT_MINE,
            Need::Account(Perm::AccountEdit),
            Dash::Review
        ),
        row!(
            t_hub::WITHDRAW_GRANT,
            Need::Account(Perm::AccountEdit),
            Dash::Review
        ),
        row!(t_spaces::CREATE, Need::Server(Perm::ServerSpacesCreate), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(t_spaces::GET, Need::Space(Perm::SpaceOpen), Dash::Read, also: &[Perm::GalaxyOpen, Perm::SpaceSettingsRead, Perm::SpaceLogsRead, Perm::ServerStatusRead]),
        row!(t_variants::LIST, Need::Space(Perm::SpaceOpen), Dash::Read),
        row!(
            t_params::GET,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(t_spaces::UPDATE, Need::Space(Perm::SpaceSettingsEdit), Dash::Review, cases: &[Case::beside(SELF_ACCESS, Need::OwnerPerson { scope: Perm::SpaceDeploy }), Case::beside(SELF_ACCESS_IN_A_GALAXY, Need::Space(Perm::SpaceAccessManage))], also: &[Perm::SpaceSettingsRead, Perm::SpaceLogsRead, Perm::ServerStatusRead]),
        row!(t_spaces::DELETE, Need::Space(Perm::SpaceDelete), Dash::Review, also: &[Perm::ServerStatusRead]),
        row!(
            t_bundles::UPLOAD,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_foreign::UPLOAD,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_deployments::CREATE,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_deployments::LIST,
            Need::Space(Perm::SpaceDeploymentsRead),
            Dash::Read
        ),
        row!(
            t_deployments::GET,
            Need::Space(Perm::SpaceDeploymentsRead),
            Dash::Read
        ),
        row!(
            t_deployments::CANCEL,
            Need::Space(Perm::SpaceDeploy),
            Dash::Act
        ),
        row!(
            t_deployments::LOG,
            Need::Space(Perm::SpaceLogsRead),
            Dash::Read
        ),
        row!(
            t_versions::LIST,
            Need::Space(Perm::SpaceDeploymentsRead),
            Dash::Read
        ),
        row!(
            t_versions::ACTIVATE,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_changes::GET,
            Need::Space(Perm::SpaceDeploymentsRead),
            Dash::Read
        ),
        row!(t_runs::CREATE, Need::Space(Perm::SpaceRunsStart), Dash::Act),
        row!(t_runs::LIST, Need::Space(Perm::SpaceRunsRead), Dash::Read, also: &[Perm::SpaceOutputsRead]),
        row!(t_runs::GET, Need::Space(Perm::SpaceRunsRead), Dash::Read, also: &[Perm::SpaceOutputsRead]),
        row!(t_runs::LOG, Need::Space(Perm::SpaceRunsRead), Dash::Read, also: &[Perm::SpaceOutputsRead]),
        row!(
            t_runs::OUTPUTS,
            Need::Space(Perm::SpaceOutputsRead),
            Dash::Read
        ),
        row!(
            t_schedules::GET,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(
            t_schedules::PUT,
            Need::Space(Perm::SpaceScheduleEdit),
            Dash::Review
        ),
        row!(
            t_schedules::DELETE,
            Need::Space(Perm::SpaceScheduleEdit),
            Dash::Review
        ),
        row!(
            t_schedules::PAUSE,
            Need::Space(Perm::SpaceScheduleEdit),
            Dash::Act
        ),
        row!(
            t_schedules::RESUME,
            Need::Space(Perm::SpaceScheduleEdit),
            Dash::Act
        ),
        row!(t_instances::LIST, Need::Space(Perm::SpaceLogsRead), Dash::Read, also: &[Perm::ServerStatusRead]),
        row!(
            t_instances::RESTART,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_caches::CLEAR,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(t_logs::LOGS, Need::Space(Perm::SpaceLogsRead), Dash::Read),
        row!(t_logs::EVENTS, Need::Space(Perm::SpaceLogsRead), Dash::Read, also: &[Perm::SpaceSettingsRead]),
        row!(t_access::GET, Need::Space(Perm::SpaceAccessRead), Dash::Read, also: &[Perm::GalaxyOpen]),
        row!(t_access::PUT, Need::Space(Perm::SpaceAccessManage), Dash::Review, also: &[Perm::GalaxyOpen]),
        row!(
            t_addresses::LIST,
            Need::Space(Perm::SpaceAccessRead),
            Dash::Read
        ),
        row!(t_addresses::ADD, Need::Space(Perm::SpaceAddressesManage), Dash::Review, also: &[Perm::ServerDomainsAttach]),
        row!(
            t_addresses::REMOVE,
            Need::Space(Perm::SpaceAddressesManage),
            Dash::Review
        ),
        row!(
            t_addresses::SET_PRIMARY,
            Need::Space(Perm::SpaceAddressesManage),
            Dash::Review
        ),
        row!(
            t_sources::GET,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(t_sources::PUT, Need::Space(Perm::SpaceDeploy), Dash::Review),
        row!(
            t_sources::DELETE,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_sources::UNFOLLOW,
            Need::Space(Perm::SpaceDeploy),
            Dash::Review
        ),
        row!(
            t_secrets::LIST,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(
            t_secrets::PUT,
            Need::Space(Perm::SpaceSecretsEdit),
            Dash::Review
        ),
        row!(
            t_secrets::DELETE,
            Need::Space(Perm::SpaceSecretsEdit),
            Dash::Review
        ),
        row!(
            t_secrets::BATCH,
            Need::Space(Perm::SpaceSecretsEdit),
            Dash::Review
        ),
        row!(
            t_mail::GET,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(
            t_mail::PUT,
            Need::Space(Perm::SpaceNotificationsManage),
            Dash::Review
        ),
        row!(
            t_hooks::NOTIFY_GET,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(
            t_hooks::NOTIFY_PUT,
            Need::Space(Perm::SpaceNotificationsManage),
            Dash::Review
        ),
        row!(
            t_hooks::NOTIFY_ROTATE,
            Need::Space(Perm::SpaceNotificationsManage),
            Dash::Review
        ),
        row!(
            t_hooks::NOTIFY_TEST,
            Need::Space(Perm::SpaceNotificationsManage),
            Dash::Review
        ),
        row!(
            t_hooks::NOTIFY_DELETE,
            Need::Space(Perm::SpaceNotificationsManage),
            Dash::Review
        ),
        row!(
            t_hub::LIST_ATTACHMENTS,
            Need::Space(Perm::SpaceSettingsRead),
            Dash::Read
        ),
        row!(
            t_users::LIST,
            Need::Server(Perm::ServerUsersRead),
            Dash::Read
        ),
        row!(
            t_users::GET,
            Need::Server(Perm::ServerUsersRead),
            Dash::Read
        ),
        row!(
            t_users::CREATE,
            Need::Server(Perm::ServerUsersManage),
            Dash::Review
        ),
        row!(
            t_users::UPDATE,
            Need::Server(Perm::ServerUsersManage),
            Dash::Review
        ),
        row!(
            t_users::DELETE,
            Need::Server(Perm::ServerUsersManage),
            Dash::Review
        ),
        row!(
            t_identities::LIST,
            Need::Server(Perm::ServerUsersRead),
            Dash::Read
        ),
        row!(
            t_identities::CREATE,
            Need::Server(Perm::ServerUsersManage),
            Dash::Review
        ),
        row!(
            t_identities::DELETE,
            Need::Server(Perm::ServerUsersManage),
            Dash::Review
        ),
        row!(
            t_groups::LIST,
            Need::Server(Perm::ServerGroupsRead),
            Dash::Read
        ),
        row!(
            t_groups::GET,
            Need::Server(Perm::ServerGroupsRead),
            Dash::Read
        ),
        row!(
            t_groups::CREATE,
            Need::Server(Perm::ServerGroupsManage),
            Dash::Review
        ),
        row!(
            t_groups::PUT,
            Need::Server(Perm::ServerGroupsManage),
            Dash::Review
        ),
        row!(
            t_groups::DELETE,
            Need::Server(Perm::ServerGroupsManage),
            Dash::Review
        ),
        row!(
            t_roles::PERMISSIONS,
            Need::Account(Perm::AccountRead),
            Dash::Read
        ),
        row!(t_roles::LIST, Need::Account(Perm::AccountRead), Dash::Read, also: &[Perm::ServerUsersRead]),
        row!(t_roles::GET, Need::Account(Perm::AccountRead), Dash::Read, also: &[Perm::ServerUsersRead, Perm::ServerTokensManage]),
        row!(
            t_roles::CREATE,
            Need::Server(Perm::ServerRolesManage),
            Dash::Review
        ),
        row!(
            t_roles::UPDATE,
            Need::Server(Perm::ServerRolesManage),
            Dash::Review
        ),
        row!(
            t_roles::DELETE,
            Need::Server(Perm::ServerRolesManage),
            Dash::Review,
            also: &[Perm::ServerTokensManage]
        ),
        row!(
            t_integrations::CREATE,
            Need::Server(Perm::ServerIntegrationsManage),
            Dash::Review
        ),
        // Reads a service's metadata and changes nothing: the dashboard
        // calls it itself, with an administrator's fresh sign-in.
        row!(
            t_integrations::DISCOVER,
            Need::Server(Perm::ServerIntegrationsManage),
            Dash::Read
        ),
        row!(
            t_integrations::UPDATE,
            Need::Server(Perm::ServerIntegrationsManage),
            Dash::Review
        ),
        row!(
            t_integrations::DELETE,
            Need::Server(Perm::ServerIntegrationsManage),
            Dash::Review
        ),
        row!(
            t_integrations::DISCONNECT_USER,
            Need::Server(Perm::ServerIntegrationsManage),
            Dash::Review
        ),
        row!(
            t_admin::STATUS,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            t_admin::BINARIES,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            types::backends::LIST,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            types::backends::SET_STATE,
            Need::Server(Perm::ServerBackendsManage),
            Dash::Review
        ),
        row!(
            types::rebuilds::CREATE,
            Need::Server(Perm::ServerRebuildsManage),
            Dash::Review
        ),
        row!(
            types::rebuilds::GET,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            types::rebuilds::CANCEL,
            Need::Server(Perm::ServerRebuildsManage),
            Dash::Review
        ),
        row!(
            types::nodes::LIST,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            types::nodes::CONFIRMATION,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            types::nodes::CONFIRM,
            Need::Server(Perm::ServerNodesManage),
            Dash::Review
        ),
        row!(
            types::nodes::DRAIN,
            Need::Server(Perm::ServerNodesManage),
            Dash::Review
        ),
        row!(
            types::images::LIST,
            Need::Server(Perm::ServerStatusRead),
            Dash::Read
        ),
        row!(
            t_logs::HUB_EVENTS,
            Need::Server(Perm::ServerEventsRead),
            Dash::Read
        ),
        row!(
            t_mail::TEST,
            Need::Server(Perm::ServerMailTest),
            Dash::Review
        ),
        row!(
            t_types::CHECK,
            Need::Server(Perm::ServerContentTypesManage),
            Dash::Review
        ),
        row!(
            t_types::RELOAD,
            Need::Server(Perm::ServerContentTypesManage),
            Dash::Review
        ),
        row!(t_tokens::LIST, Need::Account(Perm::AccountTokens), Dash::Read, cases: &[Case::of("another account's", Need::Server(Perm::ServerTokensManage))]),
        row!(t_tokens::GET, Need::Account(Perm::AccountTokens), Dash::Read, cases: &[Case::of("another account's", Need::Server(Perm::ServerTokensManage))]),
        row!(t_tokens::CREATE, Need::Account(Perm::AccountTokens), Dash::Review, cases: &[Case::of("another account's", Need::Server(Perm::ServerTokensManage))]),
        row!(t_tokens::DELETE, Need::Account(Perm::AccountTokens), Dash::Review, cases: &[Case::of("another account's", Need::Server(Perm::ServerTokensManage))]),
        row!(t_hub::ATTACH, Need::OwnerPerson { scope: Perm::SpaceDeploy }, Dash::Review, cases: &[Case::of("personal", Need::OwnerPerson { scope: Perm::SpaceDeploy }), Case::of("service", Need::Server(Perm::ServerIntegrationsManage)), Case::of(VIEWERS_IN_A_GALAXY, Need::Space(Perm::SpaceDeploy))]),
        row!(t_hub::DETACH, Need::OwnerPerson { scope: Perm::SpaceDeploy }, Dash::Review, cases: &[Case::of("personal", Need::OwnerPerson { scope: Perm::SpaceDeploy }), Case::of("service", Need::OwnerOrServer { space: Perm::SpaceDeploy, server: Perm::ServerIntegrationsManage }), Case::of(VIEWERS_IN_A_GALAXY, Need::Space(Perm::SpaceDeploy))]),
        row!(
            t_hub::APPROVE,
            Need::OwnerPerson {
                scope: Perm::SpaceDeploy
            },
            Dash::Review
        ),
        row!(t_runs::CANCEL, Need::Space(Perm::SpaceOpen), Dash::Act, cases: &[Case::of("a deployment's run", Need::Space(Perm::SpaceDeploy)), Case::of("another run", Need::Space(Perm::SpaceRunsStart))], also: &[Perm::SpaceOutputsRead]),
    ]
}

/// The row for a request: its method and the template of the route that
/// matched.
pub fn row_of(method: &str, template: &str) -> Option<&'static Row> {
    table()
        .iter()
        .find(|r| r.route.method.as_str() == method && r.route.path == template)
}

/// The row of a route. Every route has one: the tests see to it.
pub fn row_for(route: &Route) -> &'static Row {
    row_of(route.method.as_str(), route.path).expect("every route has a row in the route table")
}

#[cfg(test)]
mod tests {
    use super::old_dashboard::{self, Rule};
    use super::*;
    use crate::api::oracle::{self, New};
    use crate::api::route_scan::{mounted, normal};
    use openseat_types::api::Method;
    use openseat_types::api::tokens::Needed;
    use openseat_types::permissions::Class;
    use std::collections::BTreeSet;

    /// Every need of a row: the needs of its cases, or its own need for a
    /// row with none. The need of a row with cases is only what they share.
    fn needs(row: &Row) -> Vec<Need> {
        if row.cases.is_empty() {
            vec![row.need]
        } else {
            row.cases.iter().map(|c| c.need).collect()
        }
    }

    fn perms_of(need: Need) -> Vec<Perm> {
        match need {
            Need::Open | Need::DashboardOnly => vec![],
            Need::Account(p) | Need::Server(p) | Need::Space(p) | Need::Galaxy(p) => vec![p],
            Need::GalaxySpace(p, q) => vec![p, q],
            Need::Offered => vec![Perm::ServerSpacesCreate],
            Need::OwnerPerson { scope } => vec![scope],
            Need::OwnerOrServer { space, server } => vec![space, server],
        }
    }

    #[test]
    fn every_mounted_route_has_one_row_and_every_row_a_route() {
        let listed: BTreeSet<String> = table().iter().map(|r| normal(r.name)).collect();
        let mounted = mounted();
        assert!(
            mounted.len() > 80,
            "the scan found {} routes",
            mounted.len()
        );
        let missing: Vec<_> = mounted.difference(&listed).collect();
        assert!(
            missing.is_empty(),
            "routes of the router that the route table does not list (give each a row in \
             api/route_table.rs): {missing:?}"
        );
        let unknown: Vec<_> = listed.difference(&mounted).collect();
        assert!(
            unknown.is_empty(),
            "rows of the table for routes the router does not mount: {unknown:?}"
        );
        let mut seen = BTreeSet::new();
        for r in table() {
            assert!(
                seen.insert((r.route.method.as_str(), r.route.path)),
                "{} {} has two rows",
                r.route.method,
                r.route.path
            );
        }
    }

    #[test]
    fn every_read_row_and_every_row_of_a_read_permission_is_a_get() {
        for row in table() {
            let reads = row.dashboard == Dash::Read
                // Of a need that asks two permissions, one that changes makes
                // it a change.
                || needs(row).into_iter().map(perms_of).any(|perms| {
                    !perms.is_empty() && perms.iter().all(|p| p.class() == Class::Read)
                });
            // The one exception: a POST that reads the files it is sent and
            // stores nothing.
            if row.route == types::content_types::DETECT {
                assert_eq!(row.route.method, Method::Post);
                continue;
            }
            if reads {
                assert_eq!(
                    row.route.method,
                    Method::Get,
                    "{} {} reads, and is not a GET",
                    row.route.method,
                    row.route.path
                );
            }
        }
    }

    #[test]
    fn the_act_set_is_the_five_actions_and_a_review() {
        let allowed: BTreeSet<_> = table()
            .iter()
            .filter(|r| r.dashboard == Dash::Act)
            .map(|r| (r.route.method.as_str(), r.route.path))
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

    fn runs_start(row: &Row) -> bool {
        needs(row).contains(&Need::Space(Perm::SpaceRunsStart))
    }

    #[test]
    fn the_dashboard_column_is_the_old_table() {
        // The routes made since the old table have no row in it: they are
        // the oracle's `ADDED`, and their column is read here.
        assert_eq!(
            old_dashboard::table().len() + oracle::ADDED.len(),
            table().len()
        );
        for route in oracle::ADDED {
            let want = if route.method == Method::Get {
                Dash::Read
            } else {
                Dash::Review
            };
            assert_eq!(row_for(route).dashboard, want, "{}", route.path);
        }
        // Of the routes made since, the reads of the roles are the two that
        // show more after a fresh sign-in: whom a role reaches.
        let shows_more: Vec<Route> = oracle::ADDED
            .iter()
            .filter(|route| READ_AS_ADMIN.contains(route))
            .copied()
            .collect();
        assert_eq!(shows_more, [types::roles::LIST, types::roles::GET]);
        for e in old_dashboard::table() {
            let row = row_for(&e.route);
            let want = match e.rule {
                Rule::Open => Dash::Open,
                Rule::Read | Rule::ReadAsAdmin | Rule::AdminRead => Dash::Read,
                Rule::Allow(_) => Dash::Act,
                Rule::Refuse => Dash::Review,
            };
            assert_eq!(row.dashboard, want, "{}", e.name);
            assert_eq!(
                e.rule == Rule::AdminRead,
                row.dashboard == Dash::Read && matches!(row.need, Need::Server(_)),
                "{}",
                e.name
            );
            assert_eq!(
                e.rule == Rule::ReadAsAdmin,
                READ_AS_ADMIN.contains(&e.route),
                "{}",
                e.name
            );
            assert_eq!(
                e.rule == Rule::Allow(Needed::Run),
                row.dashboard == Dash::Act && runs_start(row),
                "{}",
                e.name
            );
        }
    }

    #[test]
    fn the_cases_of_added_routes_are_listed() {
        let added: Vec<_> = table()
            .iter()
            .filter(|r| !r.cases.is_empty() && oracle::ADDED.contains(&r.route))
            .collect();
        let added: Vec<(Route, &str, Need)> = added
            .iter()
            .flat_map(|row| row.cases.iter().map(|case| (row.route, case)))
            .map(|(route, case)| (route, case.name, case.need))
            .collect();
        let want = [
            (
                types::tokens::GET,
                "another account's",
                Need::Server(Perm::ServerTokensManage),
            ),
            (
                types::galaxies::CREATE_SPACE,
                OPEN_IN_A_GALAXY,
                Need::Space(Perm::SpaceAccessManage),
            ),
            (
                types::galaxies::VOLUME,
                MEASURE_NOW,
                Need::Galaxy(Perm::GalaxyVolumesManage),
            ),
        ];
        assert_eq!(added.len(), want.len());
        for case in want {
            assert!(added.contains(&case), "{case:?}");
        }
    }

    /// The cases that are asked beside the need of their row. Every other
    /// case takes the row's place: one that lost its `beside` would open the
    /// route to who meets the case and not the row.
    #[test]
    fn the_cases_beside_their_row_are_these() {
        let beside: Vec<(Route, &str, Need)> = table()
            .iter()
            .flat_map(|row| row.cases.iter().map(move |case| (row.route, case)))
            .filter(|(_, case)| case.beside)
            .map(|(route, case)| (route, case.name, case.need))
            .collect();
        assert_eq!(
            beside,
            [
                (
                    types::galaxies::CREATE_SPACE,
                    OPEN_IN_A_GALAXY,
                    Need::Space(Perm::SpaceAccessManage)
                ),
                (
                    types::galaxies::VOLUME,
                    MEASURE_NOW,
                    Need::Galaxy(Perm::GalaxyVolumesManage)
                ),
                (
                    types::spaces::UPDATE,
                    SELF_ACCESS,
                    Need::OwnerPerson {
                        scope: Perm::SpaceDeploy
                    }
                ),
                (
                    types::spaces::UPDATE,
                    SELF_ACCESS_IN_A_GALAXY,
                    Need::Space(Perm::SpaceAccessManage)
                ),
            ]
        );
    }

    #[test]
    fn the_cases_are_those_of_the_oracle() {
        // A route added after the oracle has no old row: its cases are
        // pinned by the test below.
        let old = |r: &&Row| !r.cases.is_empty() && !oracle::ADDED.contains(&r.route);
        let with_cases: BTreeSet<String> =
            table().iter().filter(old).map(|r| normal(r.name)).collect();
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
        let oracle_rows = oracle::rows();
        let mut of_viewers = Vec::new();
        for row in table().iter().filter(old) {
            for case in row.cases {
                // The oracle knows personal spaces only.
                if case.name == SELF_ACCESS_IN_A_GALAXY {
                    assert_eq!(row.route, types::spaces::UPDATE);
                    assert_eq!(case.need, Need::Space(Perm::SpaceAccessManage));
                    continue;
                }
                if case.name == VIEWERS_IN_A_GALAXY {
                    of_viewers.push(row.route);
                    assert_eq!(case.need, Need::Space(Perm::SpaceDeploy));
                    assert!(!case.beside);
                    // The owner in person stays what the route needs.
                    let person = Need::OwnerPerson {
                        scope: Perm::SpaceDeploy,
                    };
                    assert_eq!((row.need, row.case("personal")), (person, Some(person)));
                    continue;
                }
                let found = oracle_rows
                    .iter()
                    .find(|o| o.route == row.route && o.case == case.name)
                    .unwrap_or_else(|| panic!("{} has no case {}", row.name, case.name));
                let same = match (found.new, case.need) {
                    (New::Account(a), Need::Account(b))
                    | (New::Server(a), Need::Server(b))
                    | (New::ServerInSpace(a), Need::Server(b))
                    | (New::Space(a), Need::Space(b)) => a == b,
                    (New::OwnerPerson(a), Need::OwnerPerson { scope })
                    | (New::SpaceThenOwnerPerson(_, a), Need::OwnerPerson { scope }) => a == scope,
                    (New::OwnerOrServerInSpace(a, b), Need::OwnerOrServer { space, server }) => {
                        a == space && b == server
                    }
                    _ => false,
                };
                assert!(same, "{} [{}]", row.name, case.name);
            }
        }
        let routes = [types::hub_socket::ATTACH, types::hub_socket::DETACH];
        assert_eq!(of_viewers, routes);
    }

    #[test]
    fn also_names_only_what_a_handler_shows() {
        use Perm::*;
        let want: &[(Route, &[Perm])] = &[
            (
                types::spaces::GET,
                &[
                    GalaxyOpen,
                    SpaceSettingsRead,
                    SpaceLogsRead,
                    ServerStatusRead,
                ],
            ),
            // Who is a member of the galaxy that owns the space.
            (types::access::GET, &[GalaxyOpen]),
            (types::access::PUT, &[GalaxyOpen]),
            (types::galaxies::SPACE_OFFERS, &[SpaceOpen]),
            (types::galaxies::EVENTS, &[ServerStatusRead]),
            (types::logs::EVENTS, &[SpaceSettingsRead]),
            (types::galaxies::VOLUME, &[ServerStatusRead]),
            (types::galaxies::CREATE_VOLUME, &[ServerStatusRead]),
            (types::galaxies::UPDATE_VOLUME, &[ServerStatusRead]),
            (types::galaxies::DELETE_VOLUME, &[ServerStatusRead]),
            (types::galaxies::RESTORE_VOLUME, &[ServerStatusRead]),
            (types::galaxies::PUT_MOUNT, &[ServerStatusRead]),
            (types::galaxies::DELETE_MOUNT, &[ServerStatusRead]),
            (types::spaces::CREATE, &[ServerStatusRead]),
            (
                types::spaces::UPDATE,
                &[SpaceSettingsRead, SpaceLogsRead, ServerStatusRead],
            ),
            (types::spaces::DELETE, &[ServerStatusRead]),
            (
                types::galaxies::CREATE_SPACE,
                &[SpaceSettingsRead, SpaceLogsRead, ServerStatusRead],
            ),
            (
                types::galaxies::ADOPT,
                &[SpaceSettingsRead, SpaceLogsRead, ServerStatusRead],
            ),
            // What came with a space, as far as the credential reads it.
            (
                types::galaxies::ACCEPT,
                &[
                    SpaceSettingsRead,
                    SpaceAccessRead,
                    SpaceLogsRead,
                    ServerStatusRead,
                ],
            ),
            (types::instances::LIST, &[ServerStatusRead]),
            (types::content_types::LIST, &[ServerStatusRead]),
            (types::integrations::LIST, &[ServerIntegrationsManage]),
            (types::integrations::GET, &[ServerIntegrationsManage]),
            (types::addresses::ADD, &[ServerDomainsAttach]),
            (types::runs::LIST, &[SpaceOutputsRead]),
            (types::runs::GET, &[SpaceOutputsRead]),
            (types::runs::LOG, &[SpaceOutputsRead]),
            (types::runs::CANCEL, &[SpaceOutputsRead]),
            // One for each kind of change a review of a space holds.
            (
                types::reviews::CREATE,
                &[
                    SpaceDeploy,
                    SpaceSettingsEdit,
                    SpaceScheduleEdit,
                    SpaceSecretsEdit,
                    SpaceAccessManage,
                    SpaceAddressesManage,
                    SpaceNotificationsManage,
                    SpaceDelete,
                ],
            ),
            (types::roles::LIST, &[ServerUsersRead]),
            (types::roles::GET, &[ServerUsersRead, ServerTokensManage]),
            (types::roles::DELETE, &[ServerTokensManage]),
        ];
        let with_also: Vec<_> = table().iter().filter(|r| !r.also.is_empty()).collect();
        assert_eq!(with_also.len(), want.len());
        for (route, also) in want {
            assert_eq!(row_for(route).also, *also, "{}", route.path);
        }
    }

    /// What a handler outside the table does with an access function and is
    /// no check of its route: a list that leaves a space out, a flag that
    /// decides what is shown, and the reviews' own rules for a person's
    /// sign-in and for an administrator's changes (a review is made as the
    /// person is now, when it is carried out). A line that is not here fails
    /// the scan: it is a check by hand, or it is named here with its reason.
    const NOT_A_CHECK: &[(&str, &str)] = &[
        (
            "spaces.rs",
            "viewer.is_some_and(|v| space.owner.is_user(v))",
        ),
        ("spaces.rs", "!space.owner.is_user(o)"),
        ("reviews.rs", "space.owner.is_user(caller.user_id())"),
        // Whether the approval shown is the present owner's.
        (
            "attachments.rs",
            "if approved.by.is_some_and(|by| space.owner.is_user(by))",
        ),
        // The cache answers whether the account may open the space, by the
        // evaluation; the page only asks.
        ("web/consent.rs", "user_may_open("),
        // The same, for what is told of a space that moved: the store has
        // refused already. The owner is compared with the one that was read,
        // and not with the caller.
        (
            "attachments.rs",
            ".user_may_open(caller.user_id(), read.id)",
        ),
        ("attachments.rs", "if now.owner == read.owner {"),
        // Which spaces the new owner of a space has already, for a name that
        // is taken: nobody's access is decided by it.
        (
            "reviews/galaxies.rs",
            ".any(|other| other.owner == to && name(other)",
        ),
        // A controller is named by a rule whose role lets it change the code;
        // the owner is the entry `owner`, not one of the others.
        ("web/consent.rs", "if space.owner.is_user(id)"),
        // The owner a grant was given under compared with the present one:
        // whether the grant still counts, not who the caller is.
        ("web/consent.rs", "&& grant.owner == space.owner"),
        // Counts the accounts that hold `admin`, asked of the evaluation.
        ("web/consent.rs", "user_holds_admin("),
        // The `role=collaborator` filter of the list: `role` is the
        // query's, not an account's.
        ("spaces.rs", "query.role =="),
        // The words of the stored server roles as the API names them.
        ("users.rs", "StoredRole::Admin => ServerRole::Admin"),
        ("users.rs", "ServerRole::Admin => Ok(StoredRole::Admin)"),
        // A change of an account or a group is made by an account that holds
        // `admin` now; reviews ask the evaluation when they carry it out
        // (the review's own rule for a person's sign-in).
        ("mod.rs", "rules::holds_admin(&p.subject())"),
        // The list of galaxies leaves out those the caller may not open, and
        // shows what the caller holds in the others.
        (
            "galaxies.rs",
            "access::galaxy_permissions_with(&power, &subject, galaxy.id)",
        ),
        // What the maker of a galaxy holds in it, for the answer.
        (
            "galaxies.rs",
            "access::galaxy_permissions(&p.effective_subject(app.now()), id)",
        ),
        // The status leaves out the galaxies its reader may not open.
        (
            "admin.rs",
            "access::galaxy_permissions(&reader.subject, *id)",
        ),
        // The role asked for an account compared with the one it has: a
        // change that changes nothing.
        ("reviews.rs", "user.role == given"),
        // A rule's role compared with the earlier one of the same principal.
        ("reviews.rs", "was.role != rule.role"),
        // The `role` of a loss of the status reads (a stage of the node),
        // not an account's.
        ("status_reads.rs", "loss.role == role"),
    ];

    /// The files that may name the old checks: the table, its decision, the
    /// old dashboard table that the test compares with, and the oracle.
    const MAY_NAME_THEM: &[&str] = &["route_table.rs", "oracle.rs"];

    /// What a handler may not say: the checks by hand that
    /// the table replaced.
    const BY_HAND: &[&str] = &[
        "Role::Viewer",
        "Role::Collaborator",
        "Role::Owner",
        "Needed::",
        "require_admin",
        ".require(",
        "space_for(",
        "space_by_id_for(",
        "acts_as_collaborator",
        "is_admin()",
        "require_token_management",
        "AdminCaller",
        "ReadingCaller",
        "may_create_space",
        "caller.p.allows(",
        ".allows(Needed::",
        "may_administer",
        "may_open",
        // The function; the field of a role that names one decides nothing.
        "space_role(",
        "ServerRole::Admin",
        ".role ==",
        ".role !=",
        "holds_admin",
        "may_deploy",
        "may_manage_access",
        "may_change_settings",
        ".is_user(",
        "owner ==",
        "owner !=",
        "owner.user() ==",
        "owner.user() !=",
        "galaxy_permissions(",
        "galaxy_permissions_with(",
        "holds_in_galaxy(",
    ];

    /// Whether the line compares something with the owner of a value,
    /// however long the way to it is: `== space.owner`,
    /// `!= checked.space.owner`, `== of(&x).owner.user()`.
    fn compares_with_an_owner(line: &str) -> bool {
        ["==", "!="]
            .iter()
            .flat_map(|sign| line.match_indices(sign))
            .any(|(at, sign)| {
                let path: String = line[at + sign.len()..]
                    .chars()
                    .skip_while(|c| c.is_whitespace())
                    .take_while(|c| c.is_alphanumeric() || "_.:()&*?".contains(*c))
                    .collect();
                path.match_indices(".owner").any(|(at, found)| {
                    let after = path[at + found.len()..].chars().next();
                    !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
                })
            })
    }

    #[test]
    fn a_comparison_with_an_owner_is_found_by_any_path() {
        for line in [
            "if user == space.owner {",
            "if user != space.owner {",
            "if Owner::User(id) == checked.space.owner {",
            "    && p.user.id!=granted.space.owner)",
            "a.b == *of(&row).owner.user()",
            "found == &self.space.owner",
        ] {
            assert!(compares_with_an_owner(line), "{line}");
        }
        for line in [
            "let owner = checked.space.owner;",
            "x == space.owner_kind",
            "x == space.name && show(space.owner)",
        ] {
            assert!(!compares_with_an_owner(line), "{line}");
        }
    }

    /// The lines of `text` that hold `pattern`. `Role::` is the access role
    /// only with no identifier character before it: `ServerRole::` and
    /// `StoredRole::` are not checks.
    fn lines_with(text: &str, pattern: &str) -> Vec<usize> {
        let mut found = Vec::new();
        for (n, line) in text.lines().enumerate() {
            for (at, _) in line.match_indices(pattern) {
                let before = line[..at].chars().next_back();
                let part_of_a_name = pattern.starts_with("Role::")
                    && before.is_some_and(|c| c.is_alphanumeric() || c == '_');
                if !part_of_a_name {
                    found.push(n + 1);
                }
            }
        }
        found
    }

    /// What a credential's scope covers is asked through
    /// `Principal::grant` only: an entry that names a permission or a role
    /// has no legacy word. The oracles and the Connect routes are apart.
    #[test]
    fn scopes_are_asked_through_the_grant() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        let mut dirs: Vec<_> = std::fs::read_dir(&crates)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            // The types define the grant; the extension holds the Connect
            // routes.
            .filter(|path| {
                path.file_name()
                    .is_some_and(|n| n != "openseat-types" && n != "openseat-ext-connect")
            })
            .map(|path| path.join("src"))
            .collect();
        while let Some(at) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&at) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    files.push(path);
                }
            }
        }
        assert!(
            files.len() > 200,
            "the sources were not found: {}",
            files.len()
        );
        let mut found = Vec::new();
        for path in files {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if ["oracle.rs", "old_dashboard.rs", "tests.rs"].contains(&name.as_str()) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let text = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
            for pattern in ["of_scopes(", "TokenScope::allows(", ".allows(Needed::"] {
                for line in lines_with(text, pattern) {
                    found.push(format!("{}:{line} {pattern}", path.display()));
                }
            }
        }
        // The one place: `Principal::allows`, the legacy question itself.
        let legacy = found
            .iter()
            .position(|at| at.contains("openseat-auth/src/lib.rs") && at.ends_with("::allows("));
        if let Some(at) = legacy {
            found.remove(at);
        }
        assert_eq!(found, Vec::<String>::new());
    }

    /// The reads of a field named `scopes` that decide no access: the
    /// entries of a token or of a request shown on a page, and the scopes
    /// an integration asks of a Git service.
    const SHOWN_SCOPES: &[(&str, &str)] = &[
        ("web/account.rs", "view.scopes"),
        ("web/tokens.rs", "token.scopes"),
        ("web/connect_tokens.rs", "token.scopes"),
        ("web/device.rs", ".scopes"),
        ("web/device.rs", "view.scopes"),
        ("web/device.rs", "approved.scopes"),
        ("api/tokens.rs", ".scopes"),
        ("api/tokens.rs", "token.scopes"),
        ("api/tokens.rs", "body.scopes"),
        ("api/integrations.rs", "i.scopes"),
        ("api/integrations.rs", "body.scopes"),
        ("api/integrations.rs", "row.scopes"),
        ("api/reviews.rs", "body.scopes"),
        ("api/reviews.rs", "self.scopes"),
        ("api/reviews.rs", "update.scopes"),
        ("api/reviews.rs", "known.scopes"),
        ("api/reviews.rs", "facts.scopes"),
        ("hub_socket/requests.rs", "integration.scopes"),
    ];

    /// Whether the line reads a field named `scopes`: not a method of that
    /// name, and not a write to it.
    fn reads_scopes(line: &str) -> bool {
        line.match_indices(".scopes").any(|(at, found)| {
            let after = &line[at + found.len()..];
            let longer = after.starts_with(|c: char| c.is_alphanumeric() || c == '_' || c == '(');
            let rest = after.trim_start();
            let written = rest.starts_with('=') && !rest.starts_with("==");
            !longer && !written
        })
    }

    /// The Hub and the Connect routes ask a credential's scope through
    /// `Principal::grant`: neither asks `Principal::allows` with a need
    /// held in a variable, nor reads the entries to decide by them.
    #[test]
    fn the_entries_of_a_credential_are_not_read_to_decide() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut dirs = vec![
            crates.join("openseat-hub/src"),
            crates.join("openseat-ext-connect/src"),
        ];
        let mut files = Vec::new();
        while let Some(at) = dirs.pop() {
            for entry in std::fs::read_dir(&at).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    files.push(path);
                }
            }
        }
        let mut found = Vec::new();
        let mut used = BTreeSet::new();
        for path in files {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if ["oracle.rs", "old_dashboard.rs", "tests.rs"].contains(&name.as_str()) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let text = text.split("\n#[cfg(test)]\nmod ").next().unwrap();
            let shown = path.to_string_lossy();
            for (n, line) in text.lines().enumerate() {
                let line = line.trim();
                if line.contains(".allows(needed") {
                    found.push(format!("{shown}:{}: {line}", n + 1));
                }
                if !reads_scopes(line) {
                    continue;
                }
                // A line that is the field alone is allowed only as
                // written; any other by the value it is read of.
                let allowed = SHOWN_SCOPES.iter().position(|(file, of)| {
                    shown.ends_with(&format!("openseat-hub/src/{file}"))
                        && if *of == ".scopes" {
                            line == *of
                        } else {
                            line.contains(of)
                        }
                });
                match allowed {
                    Some(at) => {
                        used.insert(at);
                    }
                    None => found.push(format!("{shown}:{}: {line}", n + 1)),
                }
            }
        }
        assert_eq!(found, Vec::<String>::new());
        let unused: Vec<_> = (0..SHOWN_SCOPES.len())
            .filter(|at| !used.contains(at))
            .map(|at| SHOWN_SCOPES[at])
            .collect();
        assert_eq!(unused, Vec::<(&str, &str)>::new(), "allowed and not there");
    }

    #[test]
    fn no_file_of_the_api_but_the_table_checks_by_hand() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        // The pages of the dashboard are read as the API is: they decide
        // by the evaluation, not by a role's name.
        let dir = root.clone();
        let mut files = Vec::new();
        let mut dirs = vec![root.join("api"), root.join("web")];
        while let Some(at) = dirs.pop() {
            for entry in std::fs::read_dir(&at).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n != "route_table") {
                        dirs.push(path);
                    }
                } else if path.extension().is_some_and(|e| e == "rs") {
                    files.push(path);
                }
            }
        }
        assert!(files.len() > 40, "the files of the API were not found");
        let mut found = Vec::new();
        for path in files {
            // Files of the API by their name there, the pages as `web/..`.
            let file = path.strip_prefix(&dir).unwrap().display().to_string();
            let file = file.strip_prefix("api/").unwrap_or(&file).to_owned();
            if MAY_NAME_THEM.contains(&file.as_str()) {
                continue;
            }
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {file}: {e}"));
            let compared = text.lines().enumerate().filter_map(|(n, line)| {
                compares_with_an_owner(line).then_some((n + 1, "== or != an owner"))
            });
            let named = BY_HAND
                .iter()
                .flat_map(|&p| lines_with(&text, p).into_iter().map(move |n| (n, p)));
            for (line, pattern) in named.chain(compared) {
                let said = text.lines().nth(line - 1).unwrap_or_default();
                if NOT_A_CHECK
                    .iter()
                    .any(|(f, snippet)| *f == file && said.contains(snippet))
                {
                    continue;
                }
                found.push(format!("{file}:{line}: `{pattern}`"));
            }
        }
        assert!(
            found.is_empty(),
            "checks by hand outside the route table: {found:#?}"
        );
    }

    /// Every route the router adds by hand, and not through `mount`, is
    /// wrapped in `checked(` and takes its path from a `Route`, so that the
    /// table's layer sees it.
    #[test]
    fn every_route_of_the_router_is_checked_and_names_a_path_of_the_table() {
        let source = include_str!("mod.rs");
        let start = source.find("let api = Router::new()").expect("the router");
        let end = start
            + source[start..]
                .find(".layer(DefaultBodyLimit::max(MAX_JSON_BYTES))")
                .expect("its end");
        let router = &source[start..end];
        let by_hand: Vec<&str> = router.split(".route(").skip(1).collect();
        assert!(
            by_hand.len() >= 2,
            "the scan found {} routes by hand",
            by_hand.len()
        );
        for chunk in by_hand {
            let chunk = chunk.split(".mount(").next().unwrap();
            assert!(
                chunk.contains("checked("),
                "a route of the router is not wrapped: {chunk}"
            );
            assert!(
                chunk.trim_start().starts_with("t_") && chunk.contains(".path,"),
                "a route of the router does not name the path of a `Route`: {chunk}"
            );
        }
        // The mount that every other route goes through wraps it too.
        let mount = source.find("impl Mount for Router").expect("the mount");
        assert!(source[mount..mount + 600].contains("checked("));
    }
}
