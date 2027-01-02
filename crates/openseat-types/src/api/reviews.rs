//! Reviews (dashboard, piece D3a3): a change the dashboard's token may not
//! make is prepared by the dashboard, read and agreed to by the person on
//! a page of the Hub's own, and made by the Hub as the person, by their
//! session (`docs/designs/dashboard.md` section 5, DB-5).

use super::access::{AccessRule, PrincipalRef};
use super::backends::BackendState;
use super::galaxies::{CreateVolume, PutBounds, PutMount, UpdateVolume};
use super::hub_socket::AttachedAs;
use super::integrations::{CreateIntegration, UpdateIntegration};
use super::roles::{CreateRole, UpdateRole};
use super::{Method, PrincipalKind, Route, Timestamp};
use crate::id::{ChangeId, SpaceName};
use crate::permissions::RoleKind;
use crate::project::Visibility;
use crate::schedule::Missed;
use crate::settings::SpaceSettings;
use crate::units::Duration;
use serde::{Deserialize, Serialize};

/// `POST /reviews`. Only the dashboard's token. Body [`PrepareReview`];
/// answers `201` with [`Review`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/reviews");

/// `GET /reviews/{id}`. Only the dashboard's token of the session that
/// prepared the review. Answers `200` with [`Review`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/reviews/{id}");

/// How long a review waits for the person, in seconds.
pub const REVIEW_SECS: i64 = 300;
/// The most changes one review holds.
pub const MAX_CHANGES: usize = 20;
/// The most reviews one session has waiting.
pub const MAX_WAITING: usize = 5;
/// The longest address the person is sent back to.
pub const MAX_RETURN_BYTES: usize = 200;

/// One change to the space of a review.
// A request body of at most twenty, read once: the size of the variants is no cost.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewChange {
    /// Settings to set and settings to return to their default, as the
    /// update of a space gives them (`PATCH /spaces/{name}`).
    Settings {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings: Option<SpaceSettings>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unset: Vec<String>,
    },
    /// A secret's value.
    SecretSet {
        name: String,
        value: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
    /// A secret removed.
    SecretDelete {
        name: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
    /// The space's access in the form the API takes it (`PUT
    /// /spaces/{name}/access`): who may open it, and the whole rule list.
    /// The review shows what changes, and is refused if the access is not
    /// as it was when the review was prepared. Strong.
    Access {
        visibility: Visibility,
        rules: Vec<AccessRule>,
        /// The accounts and groups whose rule as a member of the galaxy ends,
        /// as the route takes them; one that is not a member of the galaxy
        /// any more has no other way to end.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        end_bound: Vec<PrincipalRef>,
        /// The revision of the [`Access`](super::access::Access) that the
        /// person saw. With another one now the review is not prepared, and
        /// the answer is `conflict.revision`. Absent, nothing is compared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<i64>,
    },
    /// The space's access to its own state over its Hub socket, on or off
    /// (`PATCH /spaces/{name}` with `self_access`). Strong. Made in the one
    /// update of the review's settings.
    SelfAccess { enabled: bool },
    /// An alias, or a custom domain (`domain: true`), added to the space.
    /// Strong.
    AddressAdd {
        value: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        domain: bool,
    },
    /// An alias or domain taken off the space. Strong.
    AddressRemove { value: String },
    /// The address that names the space is the one given. Strong.
    AddressPrimary { value: String },
    /// An integration attached to the space, as `viewer`, `service` or
    /// `owner` (for `owner`, with the state the owner saw). Strong.
    IntegrationAttach {
        integration: String,
        #[serde(rename = "as")]
        attached_as: AttachedAs,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<String>,
    },
    /// An integration detached. Strong.
    IntegrationDetach { integration: String },
    /// The owner approves the state of the integrations of the space that
    /// jobs use their token for. Strong.
    OwnerApprove { state: String },
    /// The space deleted, with what it holds. The only change of its
    /// review. Strong.
    DeleteSpace {},
    /// An earlier version made the active one again (`POST
    /// /spaces/{name}/versions/{number}/activate`), with the space's
    /// current settings kept or the version's own brought back. Confirm. The
    /// only change of its review: the deployer makes it, and a rollback
    /// moves the space's settings, schedule and source.
    Rollback {
        /// The number of the version, counted per space from 1.
        version: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_settings: bool,
    },
    /// A schedule set on the space, as `PUT /spaces/{name}/schedule` takes
    /// it. Confirm. Made on the revision the review noted.
    ScheduleSet {
        /// Five cron fields.
        schedule: String,
        /// An IANA zone name. UTC when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        /// `skip` when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        missed: Option<Missed>,
    },
    /// The space's schedule cleared (`DELETE /spaces/{name}/schedule`).
    /// Confirm.
    ScheduleClear {},
    /// The space's Git source set, as `PUT /spaces/{name}/source` takes it
    /// (the integration by name, the repository, the ref, the directory,
    /// and whether the space follows the ref). Strong: it chooses the code
    /// that later deployments run.
    SourceSet {
        integration: String,
        repository: String,
        #[serde(rename = "ref")]
        git_ref: String,
        /// The directory of the repository; the root when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        follow: bool,
    },
    /// The space's Git source removed (`DELETE /spaces/{name}/source`).
    /// Confirm.
    SourceClear {},
    /// Following of the space's Git source turned off (`DELETE
    /// /spaces/{name}/source/follow`). Confirm.
    SourceUnfollow {},
    /// What the Rust builds of the space keep for later ones cleared (`POST
    /// /spaces/{name}/cache/clear`). Confirm.
    CacheClear {},
    /// The space's mail settings set, as `PUT /spaces/{name}/mail` takes
    /// them: the whole of both lists. Confirm. The variants' own settings
    /// are not part of it.
    MailSet {
        #[serde(default)]
        on_success: Vec<String>,
        #[serde(default)]
        on_failure: Vec<String>,
    },
    /// The space's notification cleared (`DELETE /spaces/{name}/notify`), and
    /// the notifications still waiting for it with it. Confirm. The owner's
    /// change: setting, rotating and testing one are done with the command
    /// line, since each shows a secret once.
    NotifyClear {},
    /// An account created (`POST /users`): its name, its email address if it
    /// has one, and its role: any server role, by its name. The one-time
    /// password is shown once, on the Hub's page after the review is agreed
    /// to. Strong. The only change of its review, which names no space.
    UserCreate {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        email: Option<String>,
        role: String,
    },
    /// An account's role changed to any server role, by its name (`PATCH
    /// /users/{name}`). Strong. The only change of its review, which names no
    /// space.
    UserRole { name: String, role: String },
    /// An account disabled, which ends its sessions (`PATCH /users/{name}`
    /// with `disabled`). Strong. The only change of its review.
    UserDisable { name: String },
    /// An account enabled. Strong. The only change of its review.
    UserEnable { name: String },
    /// An account's password replaced by a one-time password, shown once on
    /// the Hub's page; its sessions and tokens end (`PATCH /users/{name}`
    /// with `reset_password`). Strong. The only change of its review.
    UserResetPassword { name: String },
    /// A group created, with members (`POST /groups`). Strong. The only
    /// change of its review.
    GroupCreate {
        name: String,
        #[serde(default)]
        members: Vec<String>,
    },
    /// Users added to and taken off a group (`PUT /groups/{name}` with the
    /// members as they come to be). Strong. The only change of its review.
    GroupMembers {
        name: String,
        #[serde(default)]
        add: Vec<String>,
        #[serde(default)]
        remove: Vec<String>,
    },
    /// A group deleted, with its memberships and the access rules that name
    /// it (`DELETE /groups/{name}`). Strong. The only change of its review.
    GroupDelete { name: String },
    /// An integration registered (`POST /integrations`), as the route takes
    /// it. The client secret is sealed when the review is prepared, never
    /// shown, and opened to make the change. Strong. The only change of its
    /// review, which names no space.
    IntegrationCreate { integration: CreateIntegration },
    /// An integration's display name, client secret or scopes changed
    /// (`PATCH /integrations/{name}`). Strong. The only change of its
    /// review.
    IntegrationUpdate {
        name: String,
        update: UpdateIntegration,
    },
    /// An integration deleted, with its connections, the attachments to it
    /// and the Git sources through it (`DELETE /integrations/{name}`).
    /// Strong. The only change of its review.
    IntegrationDelete { name: String },
    /// A backend's state set (`POST /admin/backends/{name}/state`). Strong.
    /// The only change of its review.
    BackendState { name: String, state: BackendState },
    /// A node drained (`POST /admin/nodes/{name}/drain`), with a deadline
    /// or none (DB-38). Strong. The only change of its review.
    NodeDrain {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline: Option<Duration>,
    },
    /// A role made (`POST /roles`), as the route takes it. Strong. The only
    /// change of its review, which names no space.
    RoleCreate { role: CreateRole },
    /// A role changed (`PATCH /roles/{kind}/{name}`), as the route takes it:
    /// a field that is absent is kept, and `every_space: null` clears it.
    /// `revision` is the one the person saw: the review is refused if the
    /// role has another. Strong. The only change of its review.
    RoleUpdate {
        role_kind: RoleKind,
        name: String,
        revision: i64,
        update: UpdateRole,
    },
    /// A role deleted (`DELETE /roles/{kind}/{name}`), with the role that
    /// takes its place where it is held. The tokens that follow it are
    /// revoked. Strong. The only change of its review.
    RoleDelete {
        role_kind: RoleKind,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replace_with: Option<String>,
    },
    /// The server role of a group (`role` of `PUT /groups/{name}`), by its
    /// name; `null` or absent takes the role away. Strong. The only change of
    /// its review.
    GroupRole {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
    /// A member of a galaxy: an account or a group with its galaxy role, by
    /// the role's name (`PUT /galaxies/{name}/members/{kind}/{member}`); with
    /// `role` `null` or absent the member is taken out (`DELETE`). Strong. The
    /// only change of its review, which names no space.
    GalaxyMember {
        galaxy: String,
        principal_kind: PrincipalKind,
        /// The name of the account or the group.
        principal: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
    /// The bounds of a galaxy (`PUT /galaxies/{name}/bounds`): a bound that
    /// is absent stays. Strong. The only change of its review, which names no
    /// space.
    GalaxyBounds { galaxy: String, bounds: PutBounds },
    /// A volume of a galaxy is made (`POST /galaxies/{name}/volumes`).
    /// Strong. The only change of its review, which names no space.
    VolumeCreate {
        galaxy: String,
        volume: CreateVolume,
    },
    /// The quota of a volume, or how many may write to it (`PATCH
    /// /galaxies/{name}/volumes/{volume}`): what is absent stays. Strong. The
    /// only change of its review, which names no space.
    VolumeUpdate {
        galaxy: String,
        volume: String,
        update: UpdateVolume,
    },
    /// A volume that no space mounts is deleted (`DELETE
    /// /galaxies/{name}/volumes/{volume}`). Strong. The only change of its
    /// review, which names no space.
    VolumeDelete { galaxy: String, volume: String },
    /// A deleted volume is brought back (`POST
    /// /galaxies/{name}/volumes/{volume}/restore`). Strong. The only change
    /// of its review, which names no space.
    VolumeRestore { galaxy: String, volume: String },
    /// The space of the review mounts a volume of its galaxy, or mounts it in
    /// another way (`PUT /galaxies/{name}/volumes/{volume}/mounts/{space}`);
    /// with `mount` `null` or absent it no longer does (`DELETE`). Strong.
    /// The only change of its review.
    VolumeMount {
        galaxy: String,
        volume: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mount: Option<PutMount>,
    },
    /// The space of the review gets another owner. Strong. The only change
    /// of its review.
    SpaceMove { to: SpaceMoveTo },
}

/// Where a space goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceMoveTo {
    /// A space of the person moves into the galaxy of this name (`POST
    /// /galaxies/{name}/spaces/{space}/adopt`).
    Galaxy(String),
    /// A space of a galaxy is offered to the account of this name (`PUT
    /// /galaxies/{name}/spaces/{space}/offer`). It moves when the account
    /// accepts.
    Account(String),
    /// The person takes a space of a galaxy that was offered to them (`POST
    /// /offers/{space}/accept`).
    Me,
}

impl ReviewChange {
    /// Whether the change is to an account, a group, a role, an integration, a
    /// backend or a node of the Hub or to a galaxy, which a review of its own
    /// holds, and not to a space (D4a, D4b).
    pub fn is_administration(&self) -> bool {
        matches!(
            self,
            Self::UserCreate { .. }
                | Self::UserRole { .. }
                | Self::UserDisable { .. }
                | Self::UserEnable { .. }
                | Self::UserResetPassword { .. }
                | Self::GroupCreate { .. }
                | Self::GroupMembers { .. }
                | Self::GroupDelete { .. }
                | Self::IntegrationCreate { .. }
                | Self::IntegrationUpdate { .. }
                | Self::IntegrationDelete { .. }
                | Self::BackendState { .. }
                | Self::NodeDrain { .. }
                | Self::RoleCreate { .. }
                | Self::RoleUpdate { .. }
                | Self::RoleDelete { .. }
                | Self::GroupRole { .. }
                | Self::GalaxyMember { .. }
                | Self::GalaxyBounds { .. }
                | Self::VolumeCreate { .. }
                | Self::VolumeUpdate { .. }
                | Self::VolumeDelete { .. }
                | Self::VolumeRestore { .. }
        )
    }
}

/// How much a review asks of the person (`dashboard.md`, §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strength {
    /// Read the change; press the button.
    Confirm,
    /// The same, after the password (or a sign-in again at the provider,
    /// for this review), and the name of the space typed.
    Strong,
}

impl std::fmt::Debug for ReviewChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Settings { settings, unset } => f
                .debug_struct("Settings")
                .field("settings", settings)
                .field("unset", unset)
                .finish(),
            // A value is never printed.
            Self::SecretSet { name, force, .. } => f
                .debug_struct("SecretSet")
                .field("name", name)
                .field("force", force)
                .finish_non_exhaustive(),
            Self::SecretDelete { name, force } => f
                .debug_struct("SecretDelete")
                .field("name", name)
                .field("force", force)
                .finish(),
            Self::Access {
                visibility,
                rules,
                end_bound,
                revision,
            } => f
                .debug_struct("Access")
                .field("visibility", visibility)
                .field("rules", rules)
                .field("end_bound", end_bound)
                .field("revision", revision)
                .finish(),
            Self::SelfAccess { enabled } => f
                .debug_struct("SelfAccess")
                .field("enabled", enabled)
                .finish(),
            Self::AddressAdd { value, domain } => f
                .debug_struct("AddressAdd")
                .field("value", value)
                .field("domain", domain)
                .finish(),
            Self::AddressRemove { value } => f
                .debug_struct("AddressRemove")
                .field("value", value)
                .finish(),
            Self::AddressPrimary { value } => f
                .debug_struct("AddressPrimary")
                .field("value", value)
                .finish(),
            Self::IntegrationAttach {
                integration,
                attached_as,
                state,
            } => f
                .debug_struct("IntegrationAttach")
                .field("integration", integration)
                .field("as", attached_as)
                .field("state", state)
                .finish(),
            Self::IntegrationDetach { integration } => f
                .debug_struct("IntegrationDetach")
                .field("integration", integration)
                .finish(),
            Self::OwnerApprove { state } => f
                .debug_struct("OwnerApprove")
                .field("state", state)
                .finish(),
            Self::DeleteSpace {} => f.debug_struct("DeleteSpace").finish(),
            Self::Rollback {
                version,
                keep_settings,
            } => f
                .debug_struct("Rollback")
                .field("version", version)
                .field("keep_settings", keep_settings)
                .finish(),
            Self::ScheduleSet {
                schedule,
                timezone,
                missed,
            } => f
                .debug_struct("ScheduleSet")
                .field("schedule", schedule)
                .field("timezone", timezone)
                .field("missed", missed)
                .finish(),
            Self::ScheduleClear {} => f.debug_struct("ScheduleClear").finish(),
            Self::SourceSet {
                integration,
                repository,
                git_ref,
                path,
                follow,
            } => f
                .debug_struct("SourceSet")
                .field("integration", integration)
                .field("repository", repository)
                .field("ref", git_ref)
                .field("path", path)
                .field("follow", follow)
                .finish(),
            Self::SourceClear {} => f.debug_struct("SourceClear").finish(),
            Self::SourceUnfollow {} => f.debug_struct("SourceUnfollow").finish(),
            Self::MailSet {
                on_success,
                on_failure,
            } => f
                .debug_struct("MailSet")
                .field("on_success", on_success)
                .field("on_failure", on_failure)
                .finish(),
            Self::CacheClear {} => f.debug_struct("CacheClear").finish(),
            Self::NotifyClear {} => f.debug_struct("NotifyClear").finish(),
            Self::UserCreate { name, email, role } => f
                .debug_struct("UserCreate")
                .field("name", name)
                .field("email", email)
                .field("role", role)
                .finish(),
            Self::UserRole { name, role } => f
                .debug_struct("UserRole")
                .field("name", name)
                .field("role", role)
                .finish(),
            Self::UserDisable { name } => {
                f.debug_struct("UserDisable").field("name", name).finish()
            }
            Self::UserEnable { name } => f.debug_struct("UserEnable").field("name", name).finish(),
            Self::UserResetPassword { name } => f
                .debug_struct("UserResetPassword")
                .field("name", name)
                .finish(),
            Self::GroupCreate { name, members } => f
                .debug_struct("GroupCreate")
                .field("name", name)
                .field("members", members)
                .finish(),
            Self::GroupMembers { name, add, remove } => f
                .debug_struct("GroupMembers")
                .field("name", name)
                .field("add", add)
                .field("remove", remove)
                .finish(),
            Self::GroupDelete { name } => {
                f.debug_struct("GroupDelete").field("name", name).finish()
            }
            // The secrets are `Sensitive`, which print nothing of them.
            Self::IntegrationCreate { integration } => f
                .debug_struct("IntegrationCreate")
                .field("integration", integration)
                .finish(),
            Self::IntegrationUpdate { name, update } => f
                .debug_struct("IntegrationUpdate")
                .field("name", name)
                .field("update", update)
                .finish(),
            Self::IntegrationDelete { name } => f
                .debug_struct("IntegrationDelete")
                .field("name", name)
                .finish(),
            Self::BackendState { name, state } => f
                .debug_struct("BackendState")
                .field("name", name)
                .field("state", state)
                .finish(),
            Self::NodeDrain { name, deadline } => f
                .debug_struct("NodeDrain")
                .field("name", name)
                .field("deadline", deadline)
                .finish(),
            Self::RoleCreate { role } => f.debug_struct("RoleCreate").field("role", role).finish(),
            Self::RoleUpdate {
                role_kind,
                name,
                revision,
                update,
            } => f
                .debug_struct("RoleUpdate")
                .field("role_kind", role_kind)
                .field("name", name)
                .field("revision", revision)
                .field("update", update)
                .finish(),
            Self::RoleDelete {
                role_kind,
                name,
                replace_with,
            } => f
                .debug_struct("RoleDelete")
                .field("role_kind", role_kind)
                .field("name", name)
                .field("replace_with", replace_with)
                .finish(),
            Self::GroupRole { name, role } => f
                .debug_struct("GroupRole")
                .field("name", name)
                .field("role", role)
                .finish(),
            Self::GalaxyMember {
                galaxy,
                principal_kind,
                principal,
                role,
            } => f
                .debug_struct("GalaxyMember")
                .field("galaxy", galaxy)
                .field("principal_kind", principal_kind)
                .field("principal", principal)
                .field("role", role)
                .finish(),
            Self::GalaxyBounds { galaxy, bounds } => f
                .debug_struct("GalaxyBounds")
                .field("galaxy", galaxy)
                .field("bounds", bounds)
                .finish(),
            Self::VolumeCreate { galaxy, volume } => f
                .debug_struct("VolumeCreate")
                .field("galaxy", galaxy)
                .field("volume", volume)
                .finish(),
            Self::VolumeUpdate {
                galaxy,
                volume,
                update,
            } => f
                .debug_struct("VolumeUpdate")
                .field("galaxy", galaxy)
                .field("volume", volume)
                .field("update", update)
                .finish(),
            Self::VolumeDelete { galaxy, volume } => f
                .debug_struct("VolumeDelete")
                .field("galaxy", galaxy)
                .field("volume", volume)
                .finish(),
            Self::VolumeRestore { galaxy, volume } => f
                .debug_struct("VolumeRestore")
                .field("galaxy", galaxy)
                .field("volume", volume)
                .finish(),
            Self::VolumeMount {
                galaxy,
                volume,
                mount,
            } => f
                .debug_struct("VolumeMount")
                .field("galaxy", galaxy)
                .field("volume", volume)
                .field("mount", mount)
                .finish(),
            Self::SpaceMove { to } => f.debug_struct("SpaceMove").field("to", to).finish(),
        }
    }
}

/// The body of `POST /reviews`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareReview {
    /// The space every change is to. Absent for a review of an account, a
    /// group, a role or a galaxy of the Hub (D4a), which holds one such change
    /// and names no space; a review of a space names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<SpaceName>,
    /// One to [`MAX_CHANGES`] changes, made in this order.
    pub changes: Vec<ReviewChange>,
    /// Where the browser goes back to: a path of the dashboard's own
    /// address in its simplest form (`/`, then letters, digits and
    /// `-._~/`, no `..`, no `//`).
    pub return_to: String,
}

/// Where a review stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    /// Waiting for the person.
    Waiting,
    /// The person agreed, and the changes are being made (or the Hub
    /// stopped before it could say how they ended).
    Running,
    /// The person agreed and every change was made. For a secret that
    /// means the Hub holds it; instances take it as the deployer replaces
    /// them.
    Done,
    /// The person agreed, and the Hub took every change but some are still
    /// being made: a change of settings or a secret that replaces the
    /// instances can still fail after this. The space's page shows how it
    /// ends. Nothing was refused.
    Begun,
    /// The person agreed and a change was refused; see `error`.
    Failed,
    /// The person did not agree in time.
    Expired,
}

/// What kind of thing a review of administration is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    User,
    Group,
    Integration,
    Backend,
    Node,
    Role,
    Galaxy,
    Volume,
}

/// The account, group or other object a review of administration is of, by kind and name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewObject {
    pub kind: ObjectKind,
    pub name: String,
}

/// A review, as the dashboard reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub id: String,
    /// The space the review is of; absent for a review of an account, a
    /// group or another object of the Hub, which has `object`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<SpaceName>,
    /// The account, group or other object a review of one is of (D4a), also
    /// after the review ended. A review that ended in an older release may
    /// have neither this nor `space`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<ReviewObject>,
    pub state: ReviewState,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// The page of the Hub the browser is sent to, on the Hub's own host.
    pub page: String,
    /// What the person is asked: the strongest of its changes.
    pub strength: Strength,
    /// The code of the error that ended a failed review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For a failed review: how many changes are known to be made before it
    /// stopped, and of how many (DB-26 (5)). Absent where the Hub or its
    /// database stopped in the middle and none is known to be made: there may
    /// be some.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_made: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_total: Option<u32>,
    /// For a review that is `begun`: the changes to follow with
    /// `GET /changes/{id}`, which say how it ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub change_ids: Vec<ChangeId>,
    /// For a review that is `done`: what the Hub warned of when it made the
    /// change, for example that a quota is not in force yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Whether `path` is an address the dashboard may be sent back to: simple
/// enough that no host, scheme, query or fragment can hide in it.
pub fn is_simple_return(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= MAX_RETURN_BYTES
        && !path.starts_with("//")
        && !path.contains("//")
        && !path.split('/').any(|part| part == "..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_simple_path_is_a_return() {
        for ok in ["/", "/spaces/report-1", "/a/b.c_d~e"] {
            assert!(is_simple_return(ok), "{ok}");
        }
        for bad in [
            "",
            "spaces",
            "//evil.example",
            "/a//b",
            "/../x",
            "/a/..",
            "/a?b=1",
            "/a#b",
            "/a b",
            "/a\\b",
            "/a%2f",
            "https://evil.example/",
            "/é",
        ] {
            assert!(!is_simple_return(bad), "{bad}");
        }
        assert!(!is_simple_return(&format!(
            "/{}",
            "a".repeat(MAX_RETURN_BYTES)
        )));
    }

    #[test]
    fn a_rollback_has_the_shape_of_the_activate_route() {
        let plain = serde_json::json!({ "kind": "rollback", "version": 3 });
        let read = serde_json::from_value::<ReviewChange>(plain.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::Rollback {
                version: 3,
                keep_settings: false
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), plain);
        let kept = serde_json::json!({ "kind": "rollback", "version": 2, "keep_settings": true });
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<ReviewChange>(kept.clone()).unwrap())
                .unwrap(),
            kept
        );
        assert!(
            serde_json::from_value::<ReviewChange>(serde_json::json!({ "kind": "rollback" }))
                .is_err()
        );
        let odd = serde_json::json!({ "kind": "rollback", "version": 1, "x": 1 });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
        assert!(!read.is_administration());
    }

    #[test]
    fn a_schedule_change_has_the_shape_of_the_schedule_route() {
        let set = serde_json::json!({
            "kind": "schedule_set", "schedule": "0 7 * * *", "timezone": "Europe/Warsaw",
            "missed": "run_once"
        });
        let read = serde_json::from_value::<ReviewChange>(set.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::ScheduleSet {
                schedule: "0 7 * * *".to_owned(),
                timezone: Some("Europe/Warsaw".to_owned()),
                missed: Some(Missed::RunOnce),
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), set);
        let plain = serde_json::json!({ "kind": "schedule_set", "schedule": "0 7 * * *" });
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<ReviewChange>(plain.clone()).unwrap())
                .unwrap(),
            plain
        );
        let clear = serde_json::json!({ "kind": "schedule_clear" });
        assert_eq!(
            serde_json::from_value::<ReviewChange>(clear).unwrap(),
            ReviewChange::ScheduleClear {}
        );
        let odd = serde_json::json!({ "kind": "schedule_set", "schedule": "* * * * *", "x": 1 });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
        let odd = serde_json::json!({ "kind": "schedule_clear", "variant": "a" });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
    }

    #[test]
    fn a_source_and_a_mail_change_have_the_shape_of_their_routes() {
        let set = serde_json::json!({
            "kind": "source_set", "integration": "github", "repository": "acme/site",
            "ref": "main", "path": "docs", "follow": true
        });
        let read = serde_json::from_value::<ReviewChange>(set.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::SourceSet {
                integration: "github".to_owned(),
                repository: "acme/site".to_owned(),
                git_ref: "main".to_owned(),
                path: Some("docs".to_owned()),
                follow: true,
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), set);
        let plain = serde_json::json!({
            "kind": "source_set", "integration": "g", "repository": "a/b", "ref": "main"
        });
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<ReviewChange>(plain.clone()).unwrap())
                .unwrap(),
            plain
        );
        for kind in [
            "source_clear",
            "source_unfollow",
            "notify_clear",
            "cache_clear",
        ] {
            let body = serde_json::json!({ "kind": kind });
            let read = serde_json::from_value::<ReviewChange>(body.clone()).unwrap();
            assert_eq!(serde_json::to_value(&read).unwrap(), body);
            let odd = serde_json::json!({ "kind": kind, "x": 1 });
            assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
        }
        let mail = serde_json::json!({
            "kind": "mail_set", "on_success": ["viewers"], "on_failure": ["owner", "a@example.com"]
        });
        let read = serde_json::from_value::<ReviewChange>(mail.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), mail);
        // A list that is absent is empty, as the route's body has it.
        let empty =
            serde_json::from_value::<ReviewChange>(serde_json::json!({ "kind": "mail_set" }))
                .unwrap();
        assert_eq!(
            empty,
            ReviewChange::MailSet {
                on_success: Vec::new(),
                on_failure: Vec::new()
            }
        );
        let odd = serde_json::json!({ "kind": "mail_set", "variant": "a" });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
    }

    #[test]
    fn a_change_of_an_account_or_a_group_has_the_shape_of_its_route() {
        let create = serde_json::json!({
            "kind": "user_create", "name": "dana", "email": "dana@example.com", "role": "publisher"
        });
        let read = serde_json::from_value::<ReviewChange>(create.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::UserCreate {
                name: "dana".to_owned(),
                email: Some("dana@example.com".to_owned()),
                role: "publisher".to_owned(),
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), create);
        assert!(read.is_administration());
        // A password cannot be chosen by the administrator.
        let odd = serde_json::json!({ "kind": "user_create", "name": "d", "role": "viewer",
                                      "password": "x" });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
        for kind in [
            "user_disable",
            "user_enable",
            "user_reset_password",
            "group_delete",
        ] {
            let body = serde_json::json!({ "kind": kind, "name": "dana" });
            let read = serde_json::from_value::<ReviewChange>(body.clone()).unwrap();
            assert_eq!(serde_json::to_value(&read).unwrap(), body);
            assert!(read.is_administration());
            let odd = serde_json::json!({ "kind": kind, "name": "dana", "x": 1 });
            assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
        }
        let role = serde_json::json!({ "kind": "user_role", "name": "dana", "role": "admin" });
        let read = serde_json::from_value::<ReviewChange>(role.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), role);
        let members = serde_json::json!({
            "kind": "group_members", "name": "staff", "add": ["a"], "remove": ["b"]
        });
        let read = serde_json::from_value::<ReviewChange>(members.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), members);
        let none = serde_json::from_value::<ReviewChange>(
            serde_json::json!({ "kind": "group_members", "name": "staff" }),
        )
        .unwrap();
        assert_eq!(
            none,
            ReviewChange::GroupMembers {
                name: "staff".to_owned(),
                add: Vec::new(),
                remove: Vec::new()
            }
        );
        let group = serde_json::json!({ "kind": "group_create", "name": "staff" });
        assert_eq!(
            serde_json::from_value::<ReviewChange>(group).unwrap(),
            ReviewChange::GroupCreate {
                name: "staff".to_owned(),
                members: Vec::new()
            }
        );
        assert!(!ReviewChange::ScheduleClear {}.is_administration());
        // The space is optional in a review's body, and absent from the
        // answer of one that has none.
        let body: PrepareReview = serde_json::from_value(serde_json::json!({
            "changes": [{ "kind": "group_delete", "name": "staff" }], "return_to": "/"
        }))
        .unwrap();
        assert_eq!(body.space, None);
        assert!(
            !serde_json::to_value(&body)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("space")
        );
    }

    #[test]
    fn a_change_of_a_role_has_the_shape_of_its_route() {
        let role = serde_json::json!({
            "kind": "space", "name": "deployer", "description": "Deploys.",
            "permissions": ["space.open", "space.deploy"]
        });
        let create = serde_json::json!({ "kind": "role_create", "role": role });
        let read = serde_json::from_value::<ReviewChange>(create.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::RoleCreate {
                role: serde_json::from_value::<CreateRole>(role).unwrap()
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), create);
        assert!(read.is_administration());

        let update = serde_json::json!({
            "kind": "role_update", "role_kind": "server", "name": "auditor", "revision": 3,
            "update": { "permissions": ["server.events.read"], "every_space": null }
        });
        let read = serde_json::from_value::<ReviewChange>(update.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::RoleUpdate {
                role_kind: RoleKind::Server,
                name: "auditor".to_owned(),
                revision: 3,
                update: UpdateRole {
                    permissions: Some(vec!["server.events.read".to_owned()]),
                    // `null` clears it: not the same as absent.
                    every_space: Some(None),
                    ..UpdateRole::default()
                },
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), update);
        assert!(read.is_administration());

        for replace_with in [None, Some("viewer")] {
            let mut body = serde_json::json!({
                "kind": "role_delete", "role_kind": "space", "name": "deployer"
            });
            if let Some(other) = replace_with {
                body["replace_with"] = serde_json::json!(other);
            }
            let read = serde_json::from_value::<ReviewChange>(body.clone()).unwrap();
            assert_eq!(
                read,
                ReviewChange::RoleDelete {
                    role_kind: RoleKind::Space,
                    name: "deployer".to_owned(),
                    replace_with: replace_with.map(str::to_owned),
                }
            );
            assert_eq!(serde_json::to_value(&read).unwrap(), body);
            assert!(read.is_administration());
        }

        for (body, role) in [
            (
                serde_json::json!({ "role": "publisher" }),
                Some("publisher"),
            ),
            (serde_json::json!({ "role": null }), None),
            (serde_json::json!({}), None),
        ] {
            let mut body = body;
            body["kind"] = serde_json::json!("group_role");
            body["name"] = serde_json::json!("team");
            let read = serde_json::from_value::<ReviewChange>(body).unwrap();
            assert_eq!(
                read,
                ReviewChange::GroupRole {
                    name: "team".to_owned(),
                    role: role.map(str::to_owned),
                }
            );
            assert!(read.is_administration());
        }

        for odd in [
            serde_json::json!({ "kind": "group_role", "name": "team", "x": 1 }),
            serde_json::json!({ "kind": "role_delete", "role_kind": "space", "name": "a", "x": 1 }),
            serde_json::json!({ "kind": "role_delete", "role_kind": "other", "name": "a" }),
            // The revision the person saw is not left out.
            serde_json::json!({ "kind": "role_update", "role_kind": "space", "name": "a",
                                "update": {} }),
            serde_json::json!({ "kind": "role_update", "role_kind": "space", "name": "a",
                                "revision": 1, "update": { "x": 1 } }),
            serde_json::json!({ "kind": "role_create",
                                "role": { "kind": "space", "name": "a", "permissions": [], "x": 1 } }),
        ] {
            assert!(
                serde_json::from_value::<ReviewChange>(odd.clone()).is_err(),
                "{odd}"
            );
        }
        assert_eq!(serde_json::to_value(ObjectKind::Role).unwrap(), "role");
    }

    #[test]
    fn a_change_of_a_galaxy_has_the_shape_of_its_route() {
        let member = serde_json::json!({
            "kind": "galaxy_member", "galaxy": "analytics", "principal_kind": "group",
            "principal": "team", "role": "publisher"
        });
        let read = serde_json::from_value::<ReviewChange>(member.clone()).unwrap();
        assert_eq!(
            read,
            ReviewChange::GalaxyMember {
                galaxy: "analytics".to_owned(),
                principal_kind: PrincipalKind::Group,
                principal: "team".to_owned(),
                role: Some("publisher".to_owned()),
            }
        );
        assert_eq!(serde_json::to_value(&read).unwrap(), member);
        assert!(read.is_administration());
        let mut out = member.clone();
        out.as_object_mut().unwrap().remove("role");
        let read = serde_json::from_value::<ReviewChange>(out.clone()).unwrap();
        assert!(matches!(
            read,
            ReviewChange::GalaxyMember { role: None, .. }
        ));
        assert_eq!(serde_json::to_value(&read).unwrap(), out);

        let bounds = serde_json::json!({
            "kind": "galaxy_bounds", "galaxy": "analytics", "bounds": { "max_spaces": 5 }
        });
        let read = serde_json::from_value::<ReviewChange>(bounds.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), bounds);
        assert!(read.is_administration());

        for (to, want) in [
            (
                serde_json::json!({ "galaxy": "analytics" }),
                SpaceMoveTo::Galaxy("analytics".to_owned()),
            ),
            (
                serde_json::json!({ "account": "dana" }),
                SpaceMoveTo::Account("dana".to_owned()),
            ),
            (serde_json::json!("me"), SpaceMoveTo::Me),
        ] {
            let body = serde_json::json!({ "kind": "space_move", "to": to });
            let read = serde_json::from_value::<ReviewChange>(body.clone()).unwrap();
            assert_eq!(read, ReviewChange::SpaceMove { to: want });
            assert_eq!(serde_json::to_value(&read).unwrap(), body);
            // It is a change of a space, which its review names.
            assert!(!read.is_administration());
        }

        for odd in [
            serde_json::json!({ "kind": "galaxy_member", "galaxy": "a", "principal_kind": "user" }),
            serde_json::json!({ "kind": "galaxy_member", "galaxy": "a", "principal_kind": "user",
                                "principal": "b", "x": 1 }),
            serde_json::json!({ "kind": "galaxy_bounds", "galaxy": "a", "bounds": { "x": 1 } }),
            serde_json::json!({ "kind": "space_move", "to": "you" }),
            serde_json::json!({ "kind": "space_move", "to": { "galaxy": "a", "account": "b" } }),
        ] {
            assert!(
                serde_json::from_value::<ReviewChange>(odd.clone()).is_err(),
                "{odd}"
            );
        }
        assert_eq!(serde_json::to_value(ObjectKind::Galaxy).unwrap(), "galaxy");
    }

    #[test]
    fn a_change_of_a_volume_has_the_shape_of_its_route() {
        let read = |body: serde_json::Value| serde_json::from_value::<ReviewChange>(body);
        let made = read(serde_json::json!({
            "kind": "volume_create", "galaxy": "analytics",
            "volume": { "name": "shared", "kind": "process", "quota": 5 }
        }))
        .unwrap();
        assert!(made.is_administration());
        let mount = serde_json::json!({
            "kind": "volume_mount", "galaxy": "analytics", "volume": "shared",
            "mount": { "path": "/mnt/shared", "read_only": true }
        });
        let mounted = read(mount.clone()).unwrap();
        assert!(!mounted.is_administration(), "it is of a space");
        assert_eq!(serde_json::to_value(&mounted).unwrap(), mount);
        for none in [
            serde_json::json!({ "kind": "volume_mount", "galaxy": "a", "volume": "v" }),
            serde_json::json!({ "kind": "volume_mount", "galaxy": "a", "volume": "v",
                "mount": null }),
        ] {
            let read = read(none).unwrap();
            assert!(matches!(
                read,
                ReviewChange::VolumeMount { mount: None, .. }
            ));
        }
        for refused in [
            // A forgotten `read_only` lets no space write.
            serde_json::json!({ "kind": "volume_mount", "galaxy": "a", "volume": "v",
                "mount": { "path": "/mnt/v" } }),
            serde_json::json!({ "kind": "volume_update", "galaxy": "a", "volume": "v",
                "update": { "size": 1 } }),
            serde_json::json!({ "kind": "volume_delete", "galaxy": "a" }),
        ] {
            assert!(read(refused.clone()).is_err(), "{refused}");
        }
        assert_eq!(serde_json::to_value(ObjectKind::Volume).unwrap(), "volume");
    }

    #[test]
    fn an_access_change_ends_rules_of_the_galaxy_by_name() {
        let plain = serde_json::json!({ "kind": "access", "visibility": "private", "rules": [] });
        let read = serde_json::from_value::<ReviewChange>(plain.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), plain);
        let mut ending = plain;
        ending["end_bound"] =
            serde_json::json!([{ "principal_kind": "user", "principal": "dana" }]);
        ending["revision"] = 7.into();
        let read = serde_json::from_value::<ReviewChange>(ending.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), ending);
    }

    #[test]
    fn the_old_words_of_a_role_read_as_before() {
        for word in ["viewer", "publisher", "admin", "log-auditors"] {
            let body = serde_json::json!({ "kind": "user_role", "name": "x", "role": word });
            let read = serde_json::from_value::<ReviewChange>(body.clone()).unwrap();
            assert_eq!(
                read,
                ReviewChange::UserRole {
                    name: "x".to_owned(),
                    role: word.to_owned(),
                }
            );
            assert_eq!(serde_json::to_value(&read).unwrap(), body);
        }
    }

    #[test]
    fn a_secret_s_value_is_not_printed() {
        let change = ReviewChange::SecretSet {
            name: "KEY".to_owned(),
            value: "hunter2".to_owned(),
            force: false,
        };
        assert!(!format!("{change:?}").contains("hunter2"));
        let body = serde_json::json!({
            "kind": "secret_set", "name": "KEY", "value": "v"
        });
        assert_eq!(
            serde_json::from_value::<ReviewChange>(body).unwrap(),
            ReviewChange::SecretSet {
                name: "KEY".to_owned(),
                value: "v".to_owned(),
                force: false
            }
        );
        let odd = serde_json::json!({ "kind": "secret_set", "name": "K", "value": "v", "x": 1 });
        assert!(serde_json::from_value::<ReviewChange>(odd).is_err());
    }
}
