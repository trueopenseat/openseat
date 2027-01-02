//! Row types, shared by every implementation.

use crate::repo::StoreError;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::backends::BackendState;
use openseat_types::api::deployments::DeploymentTrigger;
pub use openseat_types::api::galaxies::{QuotaMethod, VolumeState};
use openseat_types::api::hooks::{HookKind, NotifyCap, NotifyOn, NotifySuspended};
use openseat_types::api::hub_socket::AttachedAs;
pub use openseat_types::api::images::ImageState;
use openseat_types::api::integrations::{ConnectionState, Endpoints, IntegrationKind, Template};
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::api::sources::FollowStop;
use openseat_types::api::tokens::TokenForm;
use openseat_types::event::Event;
use openseat_types::galaxies::{
    GalaxyBounds, GalaxyName, GalaxySettings, MAX_GALAXY_VOLUMES, MAX_SPACE_MOUNTS, OwnerKind,
};
use openseat_types::id::{
    AddressId, BundleId, ChangeId, ConnectionId, DeliveryId, DeploymentId, EnvironmentId,
    ForeignBundleId, GalaxyId, GalaxyMemberId, GrantId, GroupId, HookId, InstanceId, IntegrationId,
    InvalidId, MailId, OutputId, RebuildId, RoleId, RunId, SessionId, SpaceId, SpaceName, TokenId,
    UserId, VersionId, VolumeId,
};
use openseat_types::params::ParamDecls;
use openseat_types::permissions::{Kind as PermKind, Perm, PermSet, RoleKind};
use openseat_types::plan::{EnvironmentPlan, VersionPlan};
pub use openseat_types::podman::StoredUid;
use openseat_types::project::Visibility;
use openseat_types::settings::SpaceSettings;
use openseat_types::{ErrorCode, Fault};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;
use uuid::Uuid;

/// Milliseconds since the Unix epoch, UTC. The Hub writes every timestamp;
/// the database never does.
pub type Millis = i64;

/// Defines an enum stored as text.
macro_rules! text_enum {
    ($(#[$doc:meta])* $name:ident { $( $variant:ident => $text:literal ),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $( $variant, )* }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $( $name::$variant => $text, )* }
            }

            pub fn parse(text: &str) -> Option<Self> {
                match text { $( $text => Some($name::$variant), )* _ => None }
            }
        }
    };
}

/// Defines a role stored as text: the words of this release, a role made by
/// an administrator (its key is a canonical UUID), and `Unknown` for any
/// other text, which a newer release may have written. `Unknown` is read,
/// shown and kept, and never written.
macro_rules! role_enum {
    ($(#[$doc:meta])* $name:ident, $kind:literal { $( $variant:ident => $text:literal ),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $variant, )*
            /// A role an administrator made.
            Custom(RoleId),
            /// A role key this release does not know. It gives no access.
            Unknown,
        }

        impl $name {
            /// The key as text, for display and event details only:
            /// `unknown` for `Unknown`. A write uses [`Self::key`].
            pub fn as_str(&self) -> Cow<'static, str> {
                self.key().unwrap_or(Cow::Borrowed("unknown"))
            }

            /// The text a write stores: the word, the UUID's text, or `None`
            /// for `Unknown`, which keeps the stored value.
            pub fn key(&self) -> Option<Cow<'static, str>> {
                match self {
                    $( $name::$variant => Some(Cow::Borrowed($text)), )*
                    $name::Custom(id) => Some(Cow::Owned(id.to_string())),
                    $name::Unknown => None,
                }
            }

            /// One of the words, or a canonical UUID; never `Unknown`.
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $( $text => Some($name::$variant), )*
                    other => other.parse::<RoleId>().ok().map($name::Custom),
                }
            }

            /// The role of a stored text. Never fails: any other text is
            /// `Unknown`, and is noted once. The match is exact: no trimming
            /// and no folding of case.
            pub fn from_stored(text: &str) -> Self {
                match Self::parse(text) {
                    Some(role) => role,
                    None => {
                        note_unknown_role($kind, text);
                        $name::Unknown
                    }
                }
            }
        }
    };
}

/// Why a write that holds an `Unknown` role is refused.
pub(crate) const UNKNOWN_NOT_WRITTEN: &str = "a role this release does not know is never written";

/// The role keys noted so far, at most [`NOTED_LIMIT`].
static NOTED_ROLE_KEYS: std::sync::Mutex<Vec<(&'static str, String)>> =
    std::sync::Mutex::new(Vec::new());
const NOTED_LIMIT: usize = 1024;

/// Notes a role key this release does not know. `kind` is `"server"` or
/// `"space"`. True the first time this process sees the pair, and then it
/// logs it. At most 1024 pairs are remembered; after that, nothing more is
/// logged.
pub fn note_unknown_role(kind: &'static str, key: &str) -> bool {
    let key: String = key.chars().take(64).collect();
    let Ok(mut noted) = NOTED_ROLE_KEYS.lock() else {
        return false;
    };
    if noted.iter().any(|(k, text)| *k == kind && *text == key) {
        return false;
    }
    if noted.len() >= NOTED_LIMIT {
        return false;
    }
    tracing::warn!(
        "role.unknown_key: the {kind} role {key:?} is not one this release knows. It gives no \
         access on this member until the member runs the release that made it."
    );
    noted.push((kind, key));
    true
}

/// The most roles of one kind the Hub holds (§11 of the design of roles).
pub const MAX_ROLES_PER_KIND: usize = 64;

/// The permission names noted so far, at most [`NOTED_LIMIT`].
static NOTED_PERMISSIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// The role kinds noted so far, at most [`NOTED_LIMIT`].
static NOTED_ROLE_KINDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Notes a text in `seen`: true the first time, when it is also remembered.
fn first_time(seen: &std::sync::Mutex<Vec<String>>, text: &str) -> Option<String> {
    let text: String = text.chars().take(64).collect();
    let Ok(mut noted) = seen.lock() else {
        return None;
    };
    if noted.contains(&text) || noted.len() >= NOTED_LIMIT {
        return None;
    }
    noted.push(text.clone());
    Some(text)
}

/// Notes a permission name this release does not know. True the first time
/// this process sees it, and then it logs it. At most 1024 names are
/// remembered; after that, nothing more is logged.
pub fn note_unknown_permission(name: &str) -> bool {
    let Some(name) = first_time(&NOTED_PERMISSIONS, name) else {
        return false;
    };
    tracing::warn!(
        "role.unknown_permission: {name:?} is not a permission this release knows. It is left out \
         of the role on this member."
    );
    true
}

/// Notes a `kind` text that is not `server`, `space` or `galaxy`. True the
/// first time this process sees it, and then it logs it.
pub fn note_unknown_role_kind(kind: &str) -> bool {
    let Some(kind) = first_time(&NOTED_ROLE_KINDS, kind) else {
        return false;
    };
    tracing::warn!(
        "role.unknown_kind: a role of the kind {kind:?} is not one this release knows. It is not \
         read."
    );
    true
}

/// The spaces with an unknown owner noted so far, at most [`NOTED_LIMIT`].
static NOTED_OWNERS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Notes a space whose owner, or an owner recorded for it, is not one this
/// release knows. True the first time this process sees the space, and then
/// it logs it.
pub fn note_unknown_owner(space: SpaceId) -> bool {
    let Some(space) = first_time(&NOTED_OWNERS, &space.to_string()) else {
        return false;
    };
    tracing::warn!(
        "space.unknown_owner: the space {space} has an owner this release does not know. This \
         member neither runs nor changes it."
    );
    true
}

/// Why a rule that is bound to a galaxy is refused in a list of rules.
pub(crate) const BOUND_NOT_WRITTEN: &str = "a rule is bound to a galaxy only when a space is made \
     in one or moves into one";
/// Why a write of a space's own row that gives the space to or takes it from
/// a galaxy is refused.
pub(crate) const MOVED_BY_A_MOVE: &str =
    "a space changes between an account and a galaxy only when it is moved";
/// Why an owner that this release does not know is refused.
const UNKNOWN_OWNER_NOT_WRITTEN: &str = "this release does not store an owner it does not know";

/// The text of a role's kind, as the database holds it.
pub fn role_kind_text(kind: RoleKind) -> &'static str {
    match kind {
        RoleKind::Server => "server",
        RoleKind::Space => "space",
        RoleKind::Galaxy => "galaxy",
    }
}

/// The kind a text names, if it names one that this release reads.
pub fn parse_role_kind(text: &str) -> Option<RoleKind> {
    match text {
        "server" => Some(RoleKind::Server),
        "space" => Some(RoleKind::Space),
        "galaxy" => Some(RoleKind::Galaxy),
        _ => None,
    }
}

/// What a role holds: every permission of its kind (`*`, stored as that
/// one character), or a set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RolePerms {
    All,
    Set(PermSet),
}

impl RolePerms {
    /// The permissions, for a role of `kind`: `All` is every permission of
    /// the kind.
    pub fn set(self, kind: RoleKind) -> PermSet {
        match self {
            RolePerms::All => PermSet::kind(match kind {
                RoleKind::Server => PermKind::Server,
                RoleKind::Space => PermKind::Space,
                RoleKind::Galaxy => PermKind::Galaxy,
            }),
            RolePerms::Set(set) => set,
        }
    }

    /// Reads the stored text of a role of `kind`. A name this release does
    /// not know, or of another kind than the role's, is left out and noted.
    pub fn from_stored(text: &str, kind: RoleKind) -> RolePerms {
        if text == "*" {
            return RolePerms::All;
        }
        let own = match kind {
            RoleKind::Server => PermKind::Server,
            RoleKind::Space => PermKind::Space,
            RoleKind::Galaxy => PermKind::Galaxy,
        };
        let mut set = PermSet::EMPTY;
        for name in text.split(' ').filter(|name| !name.is_empty()) {
            match name.parse::<Perm>() {
                Ok(perm) if perm.kind() == own => set = set.with(perm),
                Ok(_) | Err(_) => {
                    note_unknown_permission(name);
                }
            }
        }
        RolePerms::Set(set)
    }

    /// The text an update stores: the names of `self`, and every name of
    /// `stored` that this release does not know (a newer release wrote
    /// it), sorted and separated by one space.
    pub fn to_stored_keeping(self, stored: &str) -> String {
        let mut names: Vec<String> = match self {
            RolePerms::All => return "*".to_owned(),
            RolePerms::Set(set) => set.names().into_iter().map(str::to_owned).collect(),
        };
        for name in stored
            .split(' ')
            .filter(|name| !name.is_empty() && *name != "*")
        {
            if name.parse::<Perm>().is_err() {
                names.push(name.to_owned());
            }
        }
        names.sort();
        names.dedup();
        names.join(" ")
    }

    /// The text stored: `*`, or the sorted names separated by one space.
    pub fn to_stored(self) -> String {
        match self {
            RolePerms::All => "*".to_owned(),
            RolePerms::Set(set) => set.names().join(" "),
        }
    }
}

/// A role as the database holds it (§11 of the design of roles).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleRow {
    pub kind: RoleKind,
    /// What other tables store.
    pub key: String,
    /// What people see. Unique within the kind.
    pub name: String,
    pub description: String,
    pub permissions: RolePerms,
    /// For a server role: `*`, or a space role's key. `None` for a space
    /// role.
    pub reach: Option<String>,
    /// For a server role: the space role's key it gives in every space.
    pub every_space: Option<String>,
    /// For a galaxy role: the space role's key it gives in every space of
    /// the galaxy.
    pub space_role: Option<String>,
    pub locked: bool,
    pub seeded: bool,
    /// Moves by one with every change of the role.
    pub revision: i64,
    pub created_at: Millis,
    pub updated_at: Millis,
}

/// What a delete of a role did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedRole {
    /// The access revision after the delete.
    pub access_revision: i64,
    /// The tokens that named the role and had not expired, by id. They
    /// are removed.
    pub revoked: Vec<Token>,
}

/// The two texts of which the scopes of a token that names the role hold
/// one: the whole entry, or the entry up to its space. The opening quote is
/// part of each, so that no other key or kind matches.
pub(crate) fn role_entry_patterns(kind: RoleKind, key: &str) -> (String, String) {
    let entry = format!("\"{}-role:{key}", role_kind_text(kind));
    (format!("{entry}\""), format!("{entry}:"))
}

/// The keys of the roles of one kind that the entries of a token name.
pub(crate) fn roles_named(scopes: &[String], kind: RoleKind) -> Vec<String> {
    let prefix = format!("{}-role:", role_kind_text(kind));
    scopes
        .iter()
        .filter_map(|entry| entry.strip_prefix(&prefix))
        .map(|rest| rest.split_once(':').map_or(rest, |(key, _)| key))
        .map(str::to_owned)
        .collect()
}

/// What holds a role, and which roles name it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleUse {
    /// Accounts whose `users.role` is the key (a server role).
    pub users: u64,
    /// Groups whose `groups.server_role` is the key (a server role).
    pub groups: u64,
    /// Access rules whose `role` is the key (a space role).
    pub rules: u64,
    /// The distinct spaces of those rules.
    pub spaces: u64,
    /// Members of galaxies, users and groups, whose role is the key (a
    /// galaxy role).
    pub members: u64,
    /// The distinct galaxies of those members.
    pub galaxies: u64,
    /// The roles whose `reach`, `every_space` or `space_role` is this key,
    /// by kind and key.
    pub named_by: Vec<(RoleKind, String)>,
}

/// The refusals of a role's shape, which need no database: the same for
/// both stores, and for an insert and an update.
pub(crate) fn refuse_role_shape(role: &RoleRow) -> Result<(), crate::repo::StoreError> {
    use crate::repo::StoreError::Invalid;
    if role.kind == RoleKind::Galaxy && (role.reach.is_some() || role.every_space.is_some()) {
        return Err(Invalid(
            "a galaxy role has no reach and no every-space role",
        ));
    }
    if role.kind != RoleKind::Galaxy && role.space_role.is_some() {
        return Err(Invalid("only a galaxy role has a space role"));
    }
    if role.kind == RoleKind::Space && (role.reach.is_some() || role.every_space.is_some()) {
        return Err(Invalid("a space role has no reach and no every-space role"));
    }
    if role.kind == RoleKind::Server && role.reach.is_none() {
        return Err(Invalid("a server role has a reach"));
    }
    match role.permissions {
        // `*` is what a locked role holds, and only the migration makes one.
        RolePerms::All => return Err(Invalid("only a locked role holds every permission")),
        RolePerms::Set(set) => {
            let own = match role.kind {
                RoleKind::Server => PermKind::Server,
                RoleKind::Space => PermKind::Space,
                RoleKind::Galaxy => PermKind::Galaxy,
            };
            if set.iter().any(|perm| perm.kind() != own) {
                return Err(Invalid("a role holds only permissions of its own kind"));
            }
        }
    }
    Ok(())
}

/// What a write of a role answers: the role's new revision, and the
/// access revision after the write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written {
    pub revision: i64,
    pub access_revision: i64,
}

/// What [`crate::repo::RoleRepo::write_group`] writes, in one transaction.
#[derive(Clone, Copy, Debug)]
pub struct GroupWrite<'a> {
    /// The group as it is to be. Its `revision` is the stored one that the
    /// write compares; with `create`, the new group's. Its `updated_at` is
    /// the moment of the write.
    pub group: &'a Group,
    /// The group does not exist yet and is made.
    pub create: bool,
    /// `Some`: the group's name and source are written, and these are its
    /// members and nobody else. `None`: all of them are left.
    pub members: Option<&'a [UserId]>,
    /// `Some`: the server role the group is given (a key and the revision
    /// read of the role), or none. `None`: the role is left.
    pub role: Option<Option<(&'a str, i64)>>,
}

/// What [`crate::repo::RoleRepo::write_group`] answers: the group's new
/// revision, and the access revision if the write moved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupWritten {
    pub revision: i64,
    pub access_revision: Option<i64>,
}

role_enum! {
    /// What an account may do on the server.
    ServerRole, "server" { Admin => "admin", Publisher => "publisher", Viewer => "viewer" }
}

text_enum! {
    /// What a space runs.
    SpaceKind { Service => "service", Job => "job" }
}

/// An account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub id: UserId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub name: String,
    pub email: Option<String>,
    pub role: ServerRole,
    /// The Argon2id hash of the local password. `None` for an account
    /// that signs in only through a provider.
    pub password_hash: Option<String>,
    pub must_change_password: bool,
    pub otp_expires_at: Option<Millis>,
    pub disabled: bool,
    /// The user switched off all mail from the Hub.
    pub mail_off: bool,
    /// Whether `email` is known to be the person's: the provider said so
    /// (`email_verified`), or an administrator set it.
    pub email_verified: bool,
}

/// What owns a space (galaxies, GX-5): every use of the owner decides what
/// holds when it is no account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    User(UserId),
    Galaxy(GalaxyId),
    /// A kind this release does not know. No account is it, nothing runs
    /// for it.
    Unknown,
}

impl Owner {
    pub fn kind(&self) -> OwnerKind {
        match self {
            Owner::User(_) => OwnerKind::User,
            Owner::Galaxy(_) => OwnerKind::Galaxy,
            Owner::Unknown => OwnerKind::Unknown,
        }
    }

    /// The account, for a personal space. Every caller says what it does
    /// with `None`.
    pub fn user(&self) -> Option<UserId> {
        match self {
            Owner::User(id) => Some(*id),
            Owner::Galaxy(_) | Owner::Unknown => None,
        }
    }

    /// The galaxy, for a galaxy's space.
    pub fn galaxy(&self) -> Option<GalaxyId> {
        match self {
            Owner::Galaxy(id) => Some(*id),
            Owner::User(_) | Owner::Unknown => None,
        }
    }

    /// Whether this account is the owner as a person. False for every
    /// account when a galaxy owns.
    pub fn is_user(&self, user: UserId) -> bool {
        self.user() == Some(user)
    }

    /// The owner a space's row holds: its account or its galaxy. Both or
    /// neither is an owner this release does not know.
    pub(crate) fn from_columns(owner: Option<&str>, galaxy: Option<&str>) -> Option<Owner> {
        match (owner, galaxy) {
            (Some(id), None) => id.parse().ok().map(Owner::User),
            (None, Some(id)) => id.parse().ok().map(Owner::Galaxy),
            _ => Some(Owner::Unknown),
        }
    }

    /// The owner a grant's or a notification's row holds: a kind and an id.
    /// `None` when the id is not one.
    pub(crate) fn from_kind(kind: &str, id: &str) -> Option<Owner> {
        match kind {
            "user" => id.parse().ok().map(Owner::User),
            "galaxy" => id.parse().ok().map(Owner::Galaxy),
            _ => Some(Owner::Unknown),
        }
    }

    /// Refuses a write of a row this owner has when this release does not
    /// know it, and so not all that the row holds (galaxies, DL-4).
    pub(crate) fn refuse_unknown(&self) -> Result<(), StoreError> {
        match self {
            Owner::User(_) | Owner::Galaxy(_) => Ok(()),
            Owner::Unknown => Err(StoreError::SpaceElsewhere),
        }
    }

    /// The columns `owner_id` and `galaxy_id` of a space's row: one of the
    /// two is set. An owner this release does not know is not stored.
    pub(crate) fn columns(&self) -> Result<(Option<String>, Option<String>), StoreError> {
        match self {
            Owner::User(id) => Ok((Some(id.to_string()), None)),
            Owner::Galaxy(id) => Ok((None, Some(id.to_string()))),
            Owner::Unknown => Err(StoreError::Invalid(UNKNOWN_OWNER_NOT_WRITTEN)),
        }
    }

    /// The columns `owner_kind` and `owner_id` of a grant or a notification.
    pub(crate) fn recorded(&self) -> Result<(&'static str, String), StoreError> {
        match self {
            Owner::User(id) => Ok(("user", id.to_string())),
            Owner::Galaxy(id) => Ok(("galaxy", id.to_string())),
            Owner::Unknown => Err(StoreError::Invalid(UNKNOWN_OWNER_NOT_WRITTEN)),
        }
    }

    /// Refuses a write of a space's own row that would give the space `to`
    /// another owner where one of the two is a galaxy: what ends with such a
    /// move ends only in [`crate::repo::GalaxyRepo::move_space`].
    pub(crate) fn refuse_move(&self, to: &Owner) -> Result<(), StoreError> {
        if self == to || (self.user().is_some() && to.user().is_some()) {
            Ok(())
        } else {
            Err(StoreError::Invalid(MOVED_BY_A_MOVE))
        }
    }
}

/// A galaxy: a team, a project or a department that owns spaces (§11 of the
/// design of galaxies).
#[derive(Clone, Debug, PartialEq)]
pub struct Galaxy {
    pub id: GalaxyId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// Unique among galaxies. The names of its spaces begin with it.
    pub name: GalaxyName,
    pub title: String,
    pub description: String,
    pub settings: GalaxySettings,
    pub bounds: GalaxyBounds,
    /// Moves with every change of who controls the galaxy (GX-62).
    pub control_revision: i64,
}

/// A member of a galaxy: a user or a group with a galaxy role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalaxyMember {
    pub id: GalaxyMemberId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub galaxy_id: GalaxyId,
    pub principal: Principal,
    /// The key of a galaxy role.
    pub role: String,
    /// The member is a user who holds the role `owner`.
    pub direct_owner: bool,
}

/// A volume of a galaxy, as its row in `galaxy_volumes` (§5 of the design).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    pub id: VolumeId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub galaxy_id: GalaxyId,
    /// Unique in the galaxy.
    pub name: String,
    /// The kind of backend that keeps it: `process`, `systemd` or `podman`.
    pub kind: String,
    /// The name of the backend, for the kind `podman`. `None` otherwise.
    pub backend: Option<String>,
    pub quota_bytes: i64,
    /// How the quota is kept.
    pub method: QuotaMethod,
    pub shared_writers: bool,
    pub state: VolumeState,
    pub group_id: Option<i64>,
    pub project_id: Option<i64>,
    pub used_bytes: Option<i64>,
    pub unshared_files: Option<i64>,
    pub measured_at: Option<Millis>,
    /// Until this moment a volume that is `deleting` can be restored.
    pub delete_after: Option<Millis>,
}

/// One step of a volume that the Hub takes by itself (§5 of the design). The
/// steps that a person asks for are methods of
/// [`crate::repo::VolumeRepo`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeStep {
    /// From `creating` to `ready`: the backend made the tree, with this
    /// group and this project.
    Made {
        group_id: Option<u32>,
        project_id: Option<u32>,
    },
    /// From `creating` to `removing`: the backend could not make the tree, or
    /// the node that asked for it is gone. Only then is what there is of the
    /// tree removed: a creation that reports later is refused. Such a row has
    /// no `delete_after`, which one that a person deleted has.
    Abandoned,
    /// Between `ready` and `over_quota`: what a scan found. A volume of a
    /// measured quota is over it when it holds more, and when what it holds
    /// cannot be measured (`used_bytes` is `None`). A hard one stays `ready`.
    /// A stored measure of after `replaces` stays, and the state is by that.
    Measured {
        used_bytes: Option<u64>,
        unshared_files: Option<u64>,
        /// The moment of which this is known.
        at: Millis,
        /// The time of the newest stored measure that this one replaces.
        replaces: Millis,
    },
    /// From `deleting` to `removing`, once the hold is over.
    Remove,
    /// From `removing` to no row: the tree is gone.
    Removed,
}

/// The text of a volume's state; `None` for one this release does not know.
pub fn volume_state_text(state: VolumeState) -> Option<&'static str> {
    match state {
        VolumeState::Creating => Some("creating"),
        VolumeState::Ready => Some("ready"),
        VolumeState::OverQuota => Some("over_quota"),
        VolumeState::Deleting => Some("deleting"),
        VolumeState::Removing => Some("removing"),
        VolumeState::Unknown => None,
    }
}

/// The state of a volume, from its text. A text of a newer release is
/// [`VolumeState::Unknown`], and no write changes such a volume.
pub(crate) fn volume_state(text: &str) -> Option<VolumeState> {
    let all = [
        VolumeState::Creating,
        VolumeState::Ready,
        VolumeState::OverQuota,
        VolumeState::Deleting,
        VolumeState::Removing,
    ];
    let found = all
        .into_iter()
        .find(|s| volume_state_text(*s) == Some(text));
    Some(found.unwrap_or(VolumeState::Unknown))
}

/// The text of a quota's method; `None` for one this release does not know.
pub(crate) fn quota_method_text(method: QuotaMethod) -> Option<&'static str> {
    match method {
        QuotaMethod::Hard => Some("hard"),
        QuotaMethod::Measured => Some("measured"),
        QuotaMethod::Unknown => None,
    }
}

/// The method of a quota, from its text, as [`volume_state`] reads a state.
pub(crate) fn quota_method(text: &str) -> Option<QuotaMethod> {
    Some(match text {
        "hard" => QuotaMethod::Hard,
        "measured" => QuotaMethod::Measured,
        _ => QuotaMethod::Unknown,
    })
}

/// Why a mount is refused in a space that is not of the volume's galaxy.
pub const VOLUME_OF_ANOTHER_GALAXY: &str =
    "a volume is mounted only in the spaces of the galaxy that has it";
/// Why a mount is refused in a space on another backend, and another backend
/// to a space with mounts (GX-24).
pub const VOLUME_ON_ANOTHER_BACKEND: &str = "a volume is mounted only in a space on the backend that keeps it: one of the same kind, and \
     for `podman` the same one";
/// Why a mount is refused in a space that has no backend yet.
pub const VOLUME_BEFORE_A_BACKEND: &str =
    "a volume is mounted only in a space that has a backend, which its first deployment gives it";
const VOLUME_AS_ASKED: &str = "a new volume is `creating`, of the kind `process`, `systemd` or `podman` (with the name of \
     its backend, which the others do not have), with a quota above 0 and a method, and nothing \
     is known of its tree";
const VOLUME_WITHOUT_IDS: &str = "a volume of the kind `systemd` or `podman` is made with a group, and one of `systemd` with a \
     hard quota with a project too";
const VOLUME_OF_ANOTHER_GROUP: &str = "a volume is made with the group that was allocated for it";
const VOLUME_WITHOUT_ALLOCATION: &str =
    "only a volume of the kind `podman` gets its group from the store";

/// A number of the database's, which holds none above `i64::MAX`.
fn stored_number(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// A quota as it is stored.
fn stored_quota(bytes: u64) -> Result<i64, StoreError> {
    match i64::try_from(bytes) {
        Ok(bytes) if bytes > 0 => Ok(bytes),
        _ => Err(StoreError::Invalid(
            "the quota of a volume is above 0 and below 8 EiB",
        )),
    }
}

/// What the volumes have now, read under the guard of all volumes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VolumeSums {
    /// How many volumes the galaxy has, of any state.
    pub count: i64,
    /// The quotas of the galaxy's volumes together.
    pub galaxy: i64,
    /// The quotas of all volumes together.
    pub all: i64,
}

impl VolumeSums {
    /// Refuses one more volume with `quota` (GX-49, GX-67, GX-68).
    pub(crate) fn refuse_more(
        &self,
        galaxy: &Galaxy,
        quota: i64,
        room: Option<u64>,
    ) -> Result<(), StoreError> {
        let max = galaxy.bounds.max_volumes.min(MAX_GALAXY_VOLUMES);
        if self.count >= i64::from(max) {
            return Err(StoreError::AtLimit {
                bound: "max_volumes",
                max: u64::from(max),
            });
        }
        self.refuse_growth(galaxy, quota, room)
    }

    /// Refuses `more` bytes of quotas in the galaxy and on the disk. The sum
    /// of all quotas stays a number the database can hold.
    pub(crate) fn refuse_growth(
        &self,
        galaxy: &Galaxy,
        more: i64,
        room: Option<u64>,
    ) -> Result<(), StoreError> {
        let with = |held: i64| i128::from(held) + i128::from(more);
        let max = galaxy.bounds.volume_quota;
        if with(self.galaxy) > i128::from(max) {
            return Err(StoreError::AtLimit {
                bound: "volume_quota",
                max,
            });
        }
        let room = stored_number(room.unwrap_or(u64::MAX));
        if with(self.all) > i128::from(room) {
            return Err(StoreError::NoRoom);
        }
        Ok(())
    }
}

impl Volume {
    /// Refuses a new row that is not that of a volume to be made.
    pub(crate) fn refuse_not_new(&self) -> Result<(), StoreError> {
        let placed = match self.kind.as_str() {
            "process" | "systemd" => self.backend.is_none(),
            "podman" => self.backend.is_some(),
            _ => false,
        };
        let bare = self.group_id.is_none()
            && self.project_id.is_none()
            && self.used_bytes.is_none()
            && self.unshared_files.is_none()
            && self.measured_at.is_none()
            && self.delete_after.is_none();
        if placed
            && bare
            && self.state == VolumeState::Creating
            && self.method != QuotaMethod::Unknown
            && self.quota_bytes > 0
        {
            Ok(())
        } else {
            Err(StoreError::Invalid(VOLUME_AS_ASKED))
        }
    }

    /// The row after a change at `now`.
    fn changed(mut self, now: Millis) -> Volume {
        self.updated_at = now;
        self.revision += 1;
        self
    }

    /// Whether spaces can use it.
    fn in_use_state(&self) -> bool {
        matches!(self.state, VolumeState::Ready | VolumeState::OverQuota)
    }

    /// The row after a step from the state `from`, or `None` when the step
    /// removes it. [`StoreError::Conflict`] for a step that the figure of §5
    /// does not have.
    pub(crate) fn stepped(
        mut self,
        from: VolumeState,
        step: VolumeStep,
        now: Millis,
    ) -> Result<Option<Volume>, StoreError> {
        if self.state != from {
            return Err(StoreError::Conflict);
        }
        match (from, step) {
            (
                VolumeState::Creating,
                VolumeStep::Made {
                    group_id,
                    project_id,
                },
            ) => {
                let group = group_id.map(i64::from);
                if self.group_id.is_some() && group.is_some() && self.group_id != group {
                    return Err(StoreError::Invalid(VOLUME_OF_ANOTHER_GROUP));
                }
                self.group_id = self.group_id.or(group);
                self.project_id = project_id.map(i64::from);
                self.refuse_missing_ids()?;
                self.state = VolumeState::Ready;
                Ok(Some(self.changed(now)))
            }
            (VolumeState::Creating, VolumeStep::Abandoned) => {
                self.state = VolumeState::Removing;
                Ok(Some(self.changed(now)))
            }
            (VolumeState::Removing, VolumeStep::Removed) => Ok(None),
            (
                VolumeState::Ready | VolumeState::OverQuota,
                VolumeStep::Measured {
                    used_bytes,
                    unshared_files,
                    at,
                    replaces,
                },
            ) => {
                if self.measured_at.is_none_or(|stored| stored <= replaces) {
                    self.used_bytes = used_bytes.map(stored_number);
                    self.unshared_files = unshared_files.map(stored_number);
                    self.measured_at = Some(at);
                }
                let over = self.used_bytes.is_none_or(|used| used > self.quota_bytes);
                self.state = if self.method != QuotaMethod::Hard && over {
                    VolumeState::OverQuota
                } else {
                    VolumeState::Ready
                };
                // A scan that finds the state as it was does not change what
                // a person read.
                Ok(Some(if self.state == from {
                    self
                } else {
                    self.changed(now)
                }))
            }
            (VolumeState::Deleting, VolumeStep::Remove) if !self.held(now) => {
                self.state = VolumeState::Removing;
                Ok(Some(self.changed(now)))
            }
            _ => Err(StoreError::Conflict),
        }
    }

    /// Refuses a volume that was made without what its kind shares it and
    /// keeps its quota by (§5 of the design).
    fn refuse_missing_ids(&self) -> Result<(), StoreError> {
        let shared = self.group_id.is_some();
        let kept = self.project_id.is_some() || self.method != QuotaMethod::Hard;
        let whole = match self.kind.as_str() {
            "systemd" => shared && kept,
            // A hard quota without a project: that of the store that holds
            // the tree.
            "podman" => shared,
            _ => true,
        };
        if whole {
            Ok(())
        } else {
            Err(StoreError::Invalid(VOLUME_WITHOUT_IDS))
        }
    }

    /// Whether a deleted volume can still be restored at `now`.
    fn held(&self, now: Millis) -> bool {
        self.delete_after.is_some_and(|until| until > now)
    }

    /// The row with another quota, and by how many bytes that is more.
    pub(crate) fn resized(
        mut self,
        revision: i64,
        quota: u64,
        now: Millis,
    ) -> Result<(Volume, i64), StoreError> {
        let quota = stored_quota(quota)?;
        let more = quota - self.quota_bytes;
        let lowered_while_over = more < 0 && self.state == VolumeState::OverQuota;
        if self.revision != revision || !self.in_use_state() || lowered_while_over {
            return Err(StoreError::Conflict);
        }
        self.quota_bytes = quota;
        Ok((self.changed(now), more))
    }

    /// The row with `shared_writers` on or off. `writers` are the spaces
    /// that mount it to write, and `former`, read after them, who may still
    /// have it by a mount that ended.
    pub(crate) fn shared(
        mut self,
        revision: i64,
        on: bool,
        writers: &[SpaceId],
        former: &[FormerUser],
        now: Millis,
    ) -> Result<Volume, StoreError> {
        let several = match writers {
            [] => false,
            [one] => former.iter().any(|row| row.wrote && row.space_id != *one),
            _ => true,
        };
        if self.revision != revision || !self.in_use_state() || (!on && several) {
            return Err(StoreError::Conflict);
        }
        self.shared_writers = on;
        Ok(self.changed(now))
    }

    /// The row of a volume that is deleted and held until `delete_after`.
    pub(crate) fn deleted(
        mut self,
        revision: i64,
        mounted: bool,
        delete_after: Millis,
        now: Millis,
    ) -> Result<Volume, StoreError> {
        if self.revision != revision || !self.in_use_state() {
            return Err(StoreError::Conflict);
        }
        if mounted {
            return Err(StoreError::InUse);
        }
        self.state = VolumeState::Deleting;
        self.delete_after = Some(delete_after);
        Ok(self.changed(now))
    }

    /// The row of a volume that is restored within its hold.
    pub(crate) fn restored(mut self, revision: i64, now: Millis) -> Result<Volume, StoreError> {
        if self.revision != revision || self.state != VolumeState::Deleting || !self.held(now) {
            return Err(StoreError::Conflict);
        }
        self.state = VolumeState::Ready;
        self.delete_after = None;
        Ok(self.changed(now))
    }

    /// The group it has already, or `None` when one is to be allocated.
    pub(crate) fn allocated_group(&self) -> Result<Option<u32>, StoreError> {
        if self.kind != "podman" {
            return Err(StoreError::Invalid(VOLUME_WITHOUT_ALLOCATION));
        }
        match self.group_id {
            Some(group) => Ok(u32::try_from(group).ok()),
            None if self.state == VolumeState::Creating => Ok(None),
            None => Err(StoreError::Conflict),
        }
    }

    /// Refuses a space on the backend `name` of `kind`, or on none.
    pub fn refuse_backend(&self, name: Option<&str>, kind: Option<&str>) -> Result<(), StoreError> {
        let Some(name) = name else {
            return Err(StoreError::Invalid(VOLUME_BEFORE_A_BACKEND));
        };
        if kind == Some(self.kind.as_str()) && self.backend.as_deref().is_none_or(|b| b == name) {
            Ok(())
        } else {
            Err(StoreError::Invalid(VOLUME_ON_ANOTHER_BACKEND))
        }
    }
}

/// The lowest number of `first` to `last` that is not in `taken`, which is
/// in ascending order.
pub(crate) fn lowest_free(first: u32, last: u32, taken: &[i64]) -> Option<u32> {
    let mut free = i64::from(first);
    for held in taken {
        if *held == free {
            free += 1;
        }
    }
    u32::try_from(free).ok().filter(|free| *free <= last)
}

/// The mount of a volume in a space: a row of `volume_mounts`. A volume is
/// mounted once in a space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeMountRow {
    pub volume_id: VolumeId,
    pub space_id: SpaceId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// Unique in the space.
    pub path: String,
    pub read_only: bool,
}

/// Whether the mounts of a space let it write to the volume.
pub(crate) fn writes_now(of_space: &[VolumeMountRow], volume: VolumeId) -> bool {
    of_space
        .iter()
        .any(|mount| mount.volume_id == volume && !mount.read_only)
}

/// The time of a deletion whose caller gives none.
pub(crate) fn clock_now() -> Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| Millis::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

/// How a mount ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountEnd {
    Unmounted,
    /// The space may only read from now on.
    ReadOnly,
    /// The space left the galaxy.
    Left,
    /// The space was deleted.
    Deleted,
    /// One of a newer release.
    Unknown,
}

pub(crate) fn mount_end_text(end: MountEnd) -> Option<&'static str> {
    match end {
        MountEnd::Unmounted => Some("unmounted"),
        MountEnd::ReadOnly => Some("read_only"),
        MountEnd::Left => Some("left"),
        MountEnd::Deleted => Some("deleted"),
        MountEnd::Unknown => None,
    }
}

pub(crate) fn mount_end(text: &str) -> Option<MountEnd> {
    Some(match text {
        "unmounted" => MountEnd::Unmounted,
        "read_only" => MountEnd::ReadOnly,
        "left" => MountEnd::Left,
        "deleted" => MountEnd::Deleted,
        _ => MountEnd::Unknown,
    })
}

/// A space whose units may still have a volume by a mount that ended, or may
/// still write to it by one that only reads now: a row of
/// `volume_former_users`. The space may be of another owner by now, or gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormerUser {
    pub volume_id: VolumeId,
    pub space_id: SpaceId,
    /// Whether the mount that ended let the space write.
    pub wrote: bool,
    /// The last `wanted` number of the space whose units may have the mount.
    pub wanted: i64,
    pub ended_at: Millis,
    pub why: MountEnd,
}

/// The spaces of these mounts that write.
pub(crate) fn writers_of(mounts: &[VolumeMountRow]) -> Vec<SpaceId> {
    let writes = mounts.iter().filter(|mount| !mount.read_only);
    writes.map(|mount| mount.space_id).collect()
}

/// What a mount is decided on, read under the locks of the space and of the
/// volume.
pub(crate) struct MountFacts<'a> {
    pub space: &'a Space,
    /// The kind of the space's backend.
    pub kind: Option<&'a str>,
    /// Whether a deployment, a change or a move of the space's backend is
    /// under way.
    pub busy: bool,
    pub volume: &'a Volume,
    pub of_space: &'a [VolumeMountRow],
    pub of_volume: &'a [VolumeMountRow],
    /// Who may still have the volume by a mount that ended, read after the
    /// mounts: a mount that ends between the two reads is in one of them.
    pub former: &'a [FormerUser],
}

impl MountFacts<'_> {
    /// Refuses a mount (GX-24). False when the space has it already.
    pub(crate) fn refuse(
        &self,
        mount: &VolumeMountRow,
        space_revision: i64,
    ) -> Result<bool, StoreError> {
        if self.space.revision != space_revision {
            return Err(StoreError::Conflict);
        }
        if self.busy {
            return Err(StoreError::InProgress);
        }
        if self.space.owner != Owner::Galaxy(self.volume.galaxy_id) {
            return Err(StoreError::Invalid(VOLUME_OF_ANOTHER_GALAXY));
        }
        self.volume
            .refuse_backend(self.space.backend.as_deref(), self.kind)?;
        let (stored, others): (Vec<_>, Vec<_>) = self
            .of_space
            .iter()
            .partition(|row| row.volume_id == mount.volume_id);
        let stored = stored.first();
        if stored.is_some_and(|row| row.path == mount.path && row.read_only == mount.read_only) {
            return Ok(false);
        }
        let writes_already = stored.is_some_and(|row| !row.read_only);
        let new_writer = !mount.read_only && !writes_already;
        match self.volume.state {
            VolumeState::Ready => {}
            VolumeState::OverQuota if !new_writer => {}
            _ => return Err(StoreError::Conflict),
        }
        let former_writer = |row: &FormerUser| row.wrote && row.space_id != mount.space_id;
        if new_writer
            && !self.volume.shared_writers
            && (self.of_volume.iter().any(|m| !m.read_only)
                || self.former.iter().any(former_writer))
        {
            return Err(StoreError::WriterTaken);
        }
        if others.len() >= MAX_SPACE_MOUNTS {
            return Err(StoreError::TooMany);
        }
        if others.iter().any(|row| row.path == mount.path) {
            return Err(StoreError::NameTaken);
        }
        Ok(true)
    }
}

/// The offer of a space to another account. A space has one at most.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceOffer {
    pub space_id: SpaceId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub to_user: UserId,
    pub by_user: UserId,
    /// From this moment on it is not accepted, and may be replaced.
    pub expires_at: Millis,
}

/// Why an offer ended without being accepted, as its event says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferEnd {
    /// By who may offer spaces of the galaxy.
    Withdrawn,
    /// By the account it was made to.
    Declined,
    /// Past its time, when another one took its place.
    Expired,
    /// Its maker may no longer offer the space, when another one took its
    /// place.
    MakerMayNot,
    /// Its maker was removed from the members of the galaxy.
    MakerRemoved,
    /// The account that made it, or the one it was made to, was deleted.
    AccountDeleted,
}

impl OfferEnd {
    pub const fn as_str(self) -> &'static str {
        match self {
            OfferEnd::Withdrawn => "withdrawn",
            OfferEnd::Declined => "declined",
            OfferEnd::Expired => "expired",
            OfferEnd::MakerMayNot => "maker_may_not",
            OfferEnd::MakerRemoved => "maker_removed",
            OfferEnd::AccountDeleted => "account_deleted",
        }
    }
}

impl SpaceOffer {
    /// The event of this offer of a space of the galaxy: `space.offered`,
    /// or `space.offer_ended` with why.
    pub fn event(&self, galaxy: Option<GalaxyId>, ended: Option<OfferEnd>, now: Millis) -> Event {
        let mut detail = serde_json::json!({
            "galaxy_id": galaxy.map(|id| id.to_string()),
            "to_user_id": self.to_user.to_string(),
            "by_user_id": self.by_user.to_string(),
        });
        let kind = match ended {
            Some(why) => {
                detail["reason"] = why.as_str().into();
                "space.offer_ended"
            }
            None => "space.offered",
        };
        Event::new(kind, now).space(self.space_id).detail(detail)
    }
}

impl Grant {
    /// Refuses a grant for a galaxy's space without the control revision
    /// that the viewer was shown, and one for an account's space with one
    /// (GX-62).
    pub(crate) fn refuse_misplaced_control(&self) -> Result<(), StoreError> {
        if matches!(self.owner, Owner::Galaxy(_)) == self.control_revision.is_some() {
            Ok(())
        } else {
            Err(StoreError::Invalid(
                "a grant has a control revision exactly when a galaxy owns its space",
            ))
        }
    }
}

/// How long an unfinished change of a space counts as under way for a move
/// of the space: one hour after it was last written. A change names no node,
/// so in a cluster one whose node was lost stays unfinished until every node
/// has stopped, and must not hold the space until then. A change that does
/// run longer compares the owner once its instances are ready and before it
/// writes, and ends as `conflict.revision` when the space has moved.
pub const CHANGE_RUNS_AT_MOST_MS: Millis = 60 * 60 * 1000;

/// How long the offer of a space lasts: seven days (GX-18).
pub const OFFER_LASTS_MS: Millis = 7 * 24 * 60 * 60 * 1000;

/// Where a space moves (GX-17, GX-18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveTo {
    /// A personal space into a galaxy. Its former owner gets a bound
    /// `collaborator` rule.
    Galaxy(GalaxyId),
    /// A galaxy's space to this account, by an offer that is live for it.
    /// The space's mounts and bound rules end.
    Offered(UserId),
}

/// Why a move of a galaxy's space into a galaxy is refused.
pub(crate) const IN_A_GALAXY: &str =
    "a galaxy owns the space already; it goes to another by an account";

/// The galaxy that owns a space to be made in it.
pub(crate) fn refuse_no_galaxy(space: &Space) -> Result<GalaxyId, StoreError> {
    match space.owner {
        Owner::Galaxy(id) => Ok(id),
        _ => Err(StoreError::Invalid(
            "a space is made in a galaxy only when that galaxy is its owner",
        )),
    }
}

/// The rule of the account that made a space in a galaxy or gave it one
/// (GX-16, GX-17).
pub fn creators_rule(space_id: SpaceId, creator: UserId, now: Millis) -> AccessRule {
    AccessRule {
        created_at: now,
        space_id,
        principal: Principal::User(creator),
        role: SpaceRole::Collaborator,
        galaxy_bound: true,
    }
}

/// Refuses one more space in a galaxy that has `held` (GX-49).
pub(crate) fn refuse_more_spaces(galaxy: &Galaxy, held: i64) -> Result<(), StoreError> {
    let max = u64::from(galaxy.bounds.max_spaces);
    if u64::try_from(held).unwrap_or(0) < max {
        return Ok(());
    }
    Err(StoreError::AtLimit {
        bound: "max_spaces",
        max,
    })
}

/// Refuses an acceptance by `account` without a live offer to it. An offer
/// to another account is not told from none.
pub(crate) fn refuse_offer(
    offer: Option<&SpaceOffer>,
    owner: &Owner,
    account: UserId,
    now: Millis,
) -> Result<(), StoreError> {
    match offer {
        Some(offer) if offer.to_user == account && matches!(owner, Owner::Galaxy(_)) => {
            if offer.expires_at > now {
                Ok(())
            } else {
                Err(StoreError::Expired)
            }
        }
        _ => Err(StoreError::NotFound),
    }
}

/// Refuses an offer of a space that no galaxy owns, and one beside a live
/// one. False for the offer that is stored already.
pub(crate) fn refuse_second_offer(
    owner: &Owner,
    stored: Option<&SpaceOffer>,
    offer: &SpaceOffer,
) -> Result<bool, StoreError> {
    if !matches!(owner, Owner::Galaxy(_)) {
        return Err(StoreError::Conflict);
    }
    match stored {
        Some(stored) if stored == offer => Ok(false),
        Some(stored) if stored.expires_at > offer.created_at => Err(StoreError::Conflict),
        _ => Ok(true),
    }
}

/// The events of a move of a space, written with it. `suspended` is written
/// only when the space has a notification, which the move suspends.
#[derive(Clone, Debug, PartialEq)]
pub struct MoveEvents {
    pub moved: Event,
    pub suspended: Event,
}

/// What a move of a space did.
#[derive(Clone, Debug, PartialEq)]
pub struct MovedSpace {
    /// The space as stored.
    pub space: Space,
    pub from: Owner,
    /// How many viewers' grants ended.
    pub ended_grants: u64,
    /// The volumes that were mounted in the space, by id.
    pub ended_mounts: Vec<VolumeId>,
    /// Whether the space has a notification, which is suspended now.
    pub suspended: bool,
}

/// A space.
#[derive(Clone, Debug, PartialEq)]
pub struct Space {
    pub id: SpaceId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub name: SpaceName,
    /// Empty while the space has no type (stage 3b): it was created
    /// without one and nothing has been deployed to it.
    pub content_type: String,
    /// While the space has no type, `Service`, and stored as the empty
    /// text; it means nothing then.
    pub kind: SpaceKind,
    pub title: Option<String>,
    /// The name and number another program knows the space by (stage 3b).
    /// The store gives the number when the space is inserted; the one
    /// given to [`crate::SpaceRepo::insert_space`] is ignored.
    pub external: Option<External>,
    pub owner: Owner,
    pub visibility: Visibility,
    /// The settings the space itself sets, before defaults.
    pub settings: SpaceSettings,
    pub active_version_id: Option<VersionId>,
    /// Raised by every change to the space's secrets.
    pub secrets_revision: i64,
    /// The node the space's instances run on.
    pub node_id: String,
    /// The backend the space runs on (stage 4). `None` until something is
    /// prepared for it. Not covered by `revision`: only
    /// [`crate::repo::BackendRepo`] writes it; `update_space` leaves it alone.
    pub backend: Option<String>,
}

impl Space {
    /// Whether the space has a type. One without is given its type by its
    /// first successful deployment.
    pub fn has_type(&self) -> bool {
        !self.content_type.is_empty()
    }
}

/// See [`Space::external`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct External {
    pub name: String,
    pub id: i64,
}

/// A foreign bundle a space holds: an archive in another program's format,
/// kept until a deployment converts it or it expires (stage 3b).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignBundle {
    pub id: ForeignBundleId,
    pub created_at: Millis,
    pub space_id: SpaceId,
    pub format: String,
    /// Bytes, as uploaded.
    pub size: i64,
    pub uploaded_by: UserId,
    pub expires_at: Millis,
}

/// What a database says of its installation before anything is migrated
/// (C48, C56).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationPeek {
    /// Whether it has any table: false for a new database.
    pub tables: bool,
    /// The installation's id, once the migration that makes it has run.
    pub id: Option<String>,
    /// The newest migration the database has; `None` without a record of
    /// migrations. A Hub outside the cluster reads it before it migrates
    /// anything (C94).
    pub schema: Option<i64>,
}

/// The right to do one named thing, held by one holder until it expires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub name: String,
    pub holder: String,
    /// Raised each time the lease passes to a holder. Work done under a
    /// lease carries this number, so that a late write of a former holder
    /// can be recognised.
    pub fencing: i64,
    pub expires_at: Millis,
}

/// Ids of rows that only the store names. They have the form of the ids of
/// `openseat_types::id`: UUIDv7 values in their canonical text.
macro_rules! row_id {
    ($( $(#[$doc:meta])* $name:ident; )*) => { $(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Uuid);

        impl $name {
            /// A new id. Ids sort by creation time.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.as_hyphenated().fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;
            fn from_str(s: &str) -> Result<Self, InvalidId> {
                // Only the canonical form, so that one id has one text.
                match Uuid::try_parse(s) {
                    Ok(u) if s.len() == 36 && !s.bytes().any(|b| b.is_ascii_uppercase()) => {
                        Ok(Self(u))
                    }
                    _ => Err(InvalidId(format!(
                        "`{s}` is not a valid {}", stringify!($name)
                    ))),
                }
            }
        }
    )* };
}

row_id! {
    IdentityId;
    ContentSessionId;
    AuthCodeId;
    DeviceCodeId;
}

role_enum! {
    /// What a principal may do in a space.
    SpaceRole, "space" { Owner => "owner", Collaborator => "collaborator", Viewer => "viewer" }
}

text_enum! {
    /// The state of a deployment.
    DeploymentState {
        Queued => "queued",
        Converting => "converting",
        Planning => "planning",
        Restoring => "restoring",
        Migrating => "migrating",
        Starting => "starting",
        Activating => "activating",
        Succeeded => "succeeded",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

impl DeploymentState {
    /// Whether the deployment is over. A deployment that is not over holds
    /// its space's deploy lock.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            DeploymentState::Succeeded | DeploymentState::Failed | DeploymentState::Cancelled
        )
    }
}

text_enum! {
    /// What a change does to a space.
    ChangeKind {
        Settings => "settings",
        Secrets => "secrets",
        Rollback => "rollback",
        Restart => "restart",
        Address => "address",
    }
}

text_enum! {
    /// The state of a change.
    ChangeState {
        Pending => "pending",
        Applying => "applying",
        Succeeded => "succeeded",
        Failed => "failed",
    }
}

impl ChangeState {
    pub const fn is_terminal(self) -> bool {
        matches!(self, ChangeState::Succeeded | ChangeState::Failed)
    }
}

/// The tool that restores an environment. Text this release does not know
/// is `Unknown`: a newer release may have written it. Like the role enums,
/// `Unknown` is read, listed and kept, and never written, built or deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EnvironmentKind {
    PythonUv,
    RRenv,
    RustCargo,
    PrebuiltBinary,
    ElixirMix,
    /// A kind this release does not know.
    Unknown,
}

impl EnvironmentKind {
    /// Every kind this release knows. A new kind is added here, and the
    /// listing of the environments that can be removed follows from it.
    pub const KNOWN: [EnvironmentKind; 5] = [
        EnvironmentKind::PythonUv,
        EnvironmentKind::RRenv,
        EnvironmentKind::RustCargo,
        EnvironmentKind::PrebuiltBinary,
        EnvironmentKind::ElixirMix,
    ];

    /// The known words, for a query that must leave out the rows of a kind
    /// a newer release wrote. It is bound, not written into the text.
    pub fn known_words() -> Vec<String> {
        Self::KNOWN
            .iter()
            .map(|kind| kind.as_str().to_owned())
            .collect()
    }

    /// The word, for display only: `unknown` for `Unknown`. A write uses
    /// [`Self::as_stored`].
    pub const fn as_str(self) -> &'static str {
        match self {
            EnvironmentKind::PythonUv => "python_uv",
            EnvironmentKind::RRenv => "r_renv",
            EnvironmentKind::RustCargo => "rust_cargo",
            EnvironmentKind::PrebuiltBinary => "prebuilt_binary",
            EnvironmentKind::ElixirMix => "elixir_mix",
            EnvironmentKind::Unknown => "unknown",
        }
    }

    /// The text a write stores: `None` for `Unknown`.
    pub const fn as_stored(self) -> Option<&'static str> {
        match self {
            EnvironmentKind::Unknown => None,
            known => Some(known.as_str()),
        }
    }

    /// One of the known words; never `Unknown`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "python_uv" => Some(EnvironmentKind::PythonUv),
            "r_renv" => Some(EnvironmentKind::RRenv),
            "rust_cargo" => Some(EnvironmentKind::RustCargo),
            "prebuilt_binary" => Some(EnvironmentKind::PrebuiltBinary),
            "elixir_mix" => Some(EnvironmentKind::ElixirMix),
            _ => None,
        }
    }

    /// The kind of a stored text. Never fails: any other text is `Unknown`,
    /// and is noted once. The match is exact.
    pub fn from_stored(text: &str) -> Self {
        Self::parse(text).unwrap_or_else(|| {
            note_unknown_environment_kind(text);
            EnvironmentKind::Unknown
        })
    }

    /// Whether this release can build, run and delete such an environment.
    pub const fn is_known(self) -> bool {
        !matches!(self, EnvironmentKind::Unknown)
    }
}

/// Why a write that holds an `Unknown` environment kind is refused.
pub(crate) const UNKNOWN_KIND_NOT_WRITTEN: &str =
    "an environment kind this release does not know is never written";

static NOTED_KINDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Notes a kind this release does not know, once per text; at most
/// [`NOTED_LIMIT`] texts are remembered.
fn note_unknown_environment_kind(text: &str) {
    let text: String = text.chars().take(64).collect();
    let Ok(mut noted) = NOTED_KINDS.lock() else {
        return;
    };
    if noted.contains(&text) || noted.len() >= NOTED_LIMIT {
        return;
    }
    tracing::warn!(
        "environment.unknown_kind: the environment kind {text:?} is not one this release knows. The environment is kept and is neither built, run nor deleted here."
    );
    noted.push(text);
}

text_enum! {
    /// The state of an environment.
    EnvironmentState {
        Building => "building",
        Ready => "ready",
        Failed => "failed",
        Deleting => "deleting",
    }
}

/// A group of accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub id: GroupId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub name: String,
    /// Where the group's members come from: [`LOCAL_SOURCE`], or the id of
    /// the one provider whose sign-ins set them.
    pub source: String,
}

/// The `source` of a group whose members an administrator sets.
pub const LOCAL_SOURCE: &str = "local";

/// Every column that holds a flag, as `(table, column)`. SQLite keeps a
/// flag in an `INTEGER` column holding 0 or 1; another database may keep
/// it as a boolean. The schema description reads these, and only these,
/// as flags.
pub const FLAG_COLUMNS: [(&str, &str); 24] = [
    ("access_rules", "galaxy_bound"),
    ("addresses", "is_primary"),
    ("deployments", "keep_settings"),
    ("device_codes", "fresh"),
    ("galaxy_members", "direct_owner"),
    ("galaxy_volumes", "shared_writers"),
    ("rebuilds", "allow_weaker"),
    ("rebuilds", "include_owner_integrations"),
    ("roles", "locked"),
    ("roles", "seeded"),
    ("runs", "params_given"),
    ("runs", "has_deadline"),
    ("saml_requests", "fresh"),
    ("schedules", "paused"),
    ("sources", "follow"),
    ("sources", "tried_given_up"),
    ("space_hub", "self_access"),
    ("tokens", "interactive"),
    ("users", "disabled"),
    ("users", "email_verified"),
    ("users", "mail_off"),
    ("users", "must_change_password"),
    ("volume_former_users", "wrote"),
    ("volume_mounts", "read_only"),
];

impl Group {
    /// Whether an administrator sets the members.
    pub fn is_local(&self) -> bool {
        self.source == LOCAL_SOURCE
    }
}

/// What identifies a configured provider besides its id, as recorded the
/// first time the provider was used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRecord {
    pub created_at: Millis,
    /// The fixed id of the configuration.
    pub provider_id: String,
    /// The issuer; for an `oauth2` provider, its token address.
    pub issuer: String,
}

text_enum! {
    /// The state of a device code.
    DeviceCodeState {
        Pending => "pending",
        Approved => "approved",
        Denied => "denied",
        Used => "used",
    }
}

/// One CLI sign-in through the browser. Only hashes of the two codes are
/// stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCode {
    pub id: DeviceCodeId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub device_code_hash: String,
    pub user_code_hash: String,
    /// What the requester said it is.
    pub label: String,
    /// The address the request came from.
    pub client_addr: IpAddr,
    /// What the address is counted as when starts are limited: the
    /// address, or the network of an IPv6 address. The caller decides.
    pub client_net: String,
    /// The wider network of the address, which caps the pending codes of
    /// many `client_net`s together and chooses whose code makes room: the
    /// /24 of an IPv4 address, the /48 of an IPv6 address. The caller
    /// decides.
    pub client_prefix: String,
    /// The scopes asked for; once approved, the scopes granted.
    pub scopes: Vec<String>,
    /// Who decided. Unset while pending.
    pub user_id: Option<UserId>,
    pub state: DeviceCodeState,
    pub last_polled_at: Option<Millis>,
    pub expires_at: Millis,
    /// When the code was approved or denied, in a browser by a person
    /// signed in.
    pub decided_at: Option<Millis>,
    /// The requester asked for a recent sign-in (`openseat login
    /// --fresh`): the approval proves the person again, as for the `admin`
    /// scope.
    pub fresh: bool,
    /// When the person who approved proved who they are, if that was
    /// within the 15 minutes before the approval: a password typed for the
    /// approval or a forced sign-in at the provider (the approval's time),
    /// or the approving session's own sign-in. The token takes it as its
    /// sign-in. `None` while pending, and for an approval by a session
    /// without a recent sign-in.
    pub signed_in_at: Option<Millis>,
}

/// The limits a new device code is stored within.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceStartLimit {
    /// Codes created at or after this time count for `max_from_net`.
    pub since: Millis,
    /// The most codes one `client_net` may have created since then.
    pub max_from_net: u64,
    /// The most codes one `client_net` may have pending at one time.
    pub max_pending_from_net: u64,
    /// The most codes one `client_prefix` may have pending at one time.
    pub max_pending_from_prefix: u64,
    /// The most codes of all clients that may be pending at one time. A
    /// start beyond it is not refused while `may_evict`: older pending
    /// codes make room.
    pub max_pending: u64,
    /// Whether a code may be expired to make room for this one. When it
    /// may not and every place is taken, the start is [`DeviceStart::Busy`].
    pub may_evict: bool,
}

/// What became of the attempt to store a new device code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceStart {
    Stored {
        /// How many pending codes of others were expired to make room.
        evicted: u64,
    },
    /// The code's `client_net` has created its share already, or it or
    /// its `client_prefix` has its share pending.
    TooManyFromNet,
    /// Every place for a pending code is taken, and none may be made now.
    /// Nothing was stored.
    Busy,
}

/// What a poll with a device code finds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevicePoll {
    /// No such code, or its token was handed out already.
    Unknown,
    /// The code's time is up.
    Expired,
    /// The poll came sooner after the one before than allowed. It still
    /// counts as a poll.
    TooSoon,
    /// Nobody has decided yet.
    Pending,
    Denied,
    /// Approved, and from this moment used: no later poll gets it again.
    Granted(Box<DeviceCode>),
}

/// A sign-in identity of an account at an external provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub id: IdentityId,
    pub created_at: Millis,
    pub user_id: UserId,
    pub provider: String,
    pub subject: String,
}

/// An API token. Only the hash of its value is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub id: TokenId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub user_id: UserId,
    pub hash: String,
    pub scopes: Vec<String>,
    pub expires_at: Millis,
    pub last_used_at: Option<Millis>,
    pub label: String,
    /// Issued by `openseat login`, to a person who signed in (stage 2b). It
    /// gives no right by itself. Releases before the cache of Rust builds
    /// stored it only where `signed_in_at` is set.
    pub interactive: bool,
    /// When that person proved who they are. Set for an interactive token
    /// only, and not for every one: a browser's session that came from a
    /// provider proves no time.
    pub signed_in_at: Option<Millis>,
    /// The form of its value (stage 3b): `hub`, or `connect` for Posit
    /// Connect's clients.
    pub form: TokenForm,
}

/// The count of failed sign-ins for one account name from one address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginAttempt {
    pub created_at: Millis,
    pub updated_at: Millis,
    /// 0 in a row that is not stored yet.
    pub revision: i64,
    /// The name as it was typed; it need not be the name of an account.
    pub user_name: String,
    pub client_addr: IpAddr,
    pub failures: i64,
    pub next_allowed_at: Millis,
}

/// How failed sign-ins are throttled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttemptPolicy {
    /// Attempts that are not delayed.
    pub free_failures: i64,
    /// The delay after the last free attempt. It doubles with each further
    /// attempt.
    pub first_delay: Millis,
    /// The longest delay.
    pub max_delay: Millis,
}

impl AttemptPolicy {
    /// How long the next attempt must wait once `failures` are counted.
    pub fn delay_after(&self, failures: i64) -> Millis {
        if failures < self.free_failures {
            return 0;
        }
        let doublings = u32::try_from(failures - self.free_failures).unwrap_or(u32::MAX);
        match 1i64.checked_shl(doublings) {
            Some(factor) if doublings < 20 => {
                self.first_delay.saturating_mul(factor).min(self.max_delay)
            }
            _ => self.max_delay,
        }
    }
}

/// The answer to a sign-in attempt that asks to be counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginReservation {
    /// The attempt is counted in the row and may go on.
    Allowed(LoginAttempt),
    /// A delay runs until the row's `next_allowed_at`. Nothing was counted.
    Refused(LoginAttempt),
}

/// The answer to an attempt counted under several names at once (stage
/// 3c): every count, or none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginReservations {
    /// Every count was taken; the rows as stored, in the order asked.
    Allowed(Vec<LoginAttempt>),
    /// A delay runs on at least one row: this one, the one whose delay
    /// ends last. Nothing was counted.
    Refused(LoginAttempt),
}

/// A sign-in session on the Hub host. Only the hash of its value is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub user_id: UserId,
    pub value_hash: String,
    /// When the session ends if it is not used: the earlier of the end of
    /// its inactivity period and of its longest life.
    pub expires_at: Millis,
    pub last_seen_at: Millis,
    /// When its person signed in: set when a sign-in creates the session,
    /// never changed by its renewal (stage 3b, C30). `None` for a session
    /// made before migration 13.
    pub signed_in_at: Option<Millis>,
    /// When the session ends whatever its use: the `SessionNotOnOrAfter`
    /// of the SAML assertion it was made from. `None` for any other.
    pub not_after: Option<Millis>,
}

/// A sign-in through a SAML provider that waits for its response (stage
/// 3c, §1.4). Only the hash of the browser's nonce is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SamlRequest {
    /// The `RelayState`: 22 base64url characters.
    pub key: String,
    pub provider_id: String,
    pub nonce_hash: String,
    /// The id of the `AuthnRequest`.
    pub request_id: String,
    /// The SAML library's record of the request.
    pub tracker: Vec<u8>,
    /// Where the browser goes after sign-in. The hub checked it.
    pub return_to: String,
    /// For an action that needs a recent sign-in.
    pub fresh: bool,
    /// The device code the sign-in approves, and the user approving it.
    pub reauth_device: Option<String>,
    pub reauth_user: Option<String>,
    /// The client's address, an IPv6 address by its /64.
    pub client_net: String,
    /// The client's wider network: a /24 of IPv4, a /48 of IPv6.
    pub client_prefix: String,
    pub created_at: Millis,
    pub expires_at: Millis,
}

/// The caps on waiting SAML sign-ins. When one is reached, a start makes
/// room by deleting a waiting sign-in instead of being refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamlCaps {
    /// Per `client_net`: the oldest of that address makes room.
    pub per_net: u32,
    /// Per `client_prefix`: the oldest of that network makes room.
    pub per_prefix: u32,
    /// In all: the oldest of the network with the most makes room.
    pub total: u32,
}

/// How the one transaction of a SAML sign-in ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamlFinish {
    /// The assertion was recorded and the session, if any, inserted.
    Done,
    /// The assertion was used before. Nothing changed.
    Replayed,
}

/// One address of a space: the one made from its name, an alias, or a
/// custom domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub id: AddressId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub space_id: SpaceId,
    pub kind: AddressKind,
    /// The label of the host name or the segment of the path; for a
    /// custom domain, the whole host name. Unique over all spaces.
    pub value: String,
    /// The address in `OPENSEAT_URL`. One address of a space is primary.
    pub is_primary: bool,
}

/// What became of an alias or a domain that was to be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressAdded {
    Added,
    /// The space has as many addresses of that kind as the limit allows.
    LimitReached,
}

/// A content session, made from a sign-in session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentSession {
    pub id: ContentSessionId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub session_id: SessionId,
    /// The one address the session is good at. Unset for a session of the
    /// content host in `host` mode, which is good at every address there.
    pub at: Option<SessionAddress>,
    pub value_hash: String,
    pub expires_at: Millis,
}

/// The address a content session is tied to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionAddress {
    pub space_id: SpaceId,
    pub address_id: AddressId,
}

/// The single-use code of a content-session flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthCode {
    pub id: AuthCodeId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub code_hash: String,
    pub state_hash: String,
    pub session_id: SessionId,
    pub space_id: SpaceId,
    /// The address the browser came in on and returns to.
    pub address_id: Option<AddressId>,
    pub expires_at: Millis,
    pub used_at: Option<Millis>,
}

/// The single-use code of the dashboard's exchange (design §4): good for
/// a minute, and only with the secret whose digest it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DashboardCode {
    pub id: AuthCodeId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub code_hash: String,
    /// The hash of the digest the browser sent as `challenge`.
    pub challenge_hash: String,
    pub session_id: SessionId,
    pub expires_at: Millis,
    pub used_at: Option<Millis>,
}

/// What binds a token of the `dashboard` form to a sign-in session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DashboardBinding {
    pub token_id: TokenId,
    pub session_id: SessionId,
    /// Set when a renewal replaced the token.
    pub replaced_at: Option<Millis>,
}

/// What [`crate::repo::DashboardRepo::issue_dashboard_token`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DashboardIssue {
    /// The token was stored; the one it replaced, if any, is replaced.
    Issued,
    /// The token to replace was already replaced, or is not there: nothing
    /// was stored.
    NotCurrent,
}

/// A review (design §5): changes the dashboard's token may not make,
/// prepared for the person of a session to read and agree to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pub id: String,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub session_id: SessionId,
    pub user_id: UserId,
    pub space_id: SpaceId,
    pub space_name: String,
    /// The revision the space had when the review was prepared.
    pub space_revision: i64,
    pub return_to: String,
    /// The changes as JSON, with each secret's value sealed.
    pub changes: String,
    /// The address of the client that prepared it, as text.
    pub from_addr: String,
    pub expires_at: Millis,
    pub used_at: Option<Millis>,
    /// `done`, or the code of the error that ended the review; none while
    /// it waits or is being made.
    pub outcome: Option<String>,
}

/// Who an access rule names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Principal {
    User(UserId),
    Group(GroupId),
}

impl Principal {
    /// Whether the principal with this galaxy role is an owner of the galaxy
    /// itself: a user who holds `owner` (GX-15). A group is never one.
    pub(crate) fn owns_directly(&self, role: &str) -> bool {
        matches!(self, Principal::User(_)) && role == GALAXY_OWNER
    }
}

/// The key of the galaxy role that owns a galaxy.
const GALAXY_OWNER: &str = "owner";

/// Refuses a galaxy whose first member is not its direct owner, and one
/// whose control revision is below 1: the owner's row begins at it, and a
/// member's revision 0 stands for "there is none".
pub(crate) fn refuse_first_owner(
    galaxy: &Galaxy,
    owner: &GalaxyMember,
) -> Result<(), crate::repo::StoreError> {
    if galaxy.control_revision < 1 {
        return Err(crate::repo::StoreError::Invalid(
            "the control revision of a galaxy begins at 1",
        ));
    }
    if owner.galaxy_id == galaxy.id && owner.principal.owns_directly(&owner.role) {
        Ok(())
    } else {
        Err(crate::repo::StoreError::Invalid(
            "the first member of a galaxy is a user who owns it",
        ))
    }
}

/// The role of one principal in one space. A space has at most one rule for
/// a principal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessRule {
    pub created_at: Millis,
    pub space_id: SpaceId,
    pub principal: Principal,
    pub role: SpaceRole,
    /// The rule counts only while its account is a member of the galaxy
    /// that owns the space. This release stores no such rule.
    pub galaxy_bound: bool,
}

/// An encrypted environment variable of a space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Secret {
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub space_id: SpaceId,
    pub name: String,
    /// The key the value is encrypted with.
    pub key_id: String,
    pub ciphertext: Vec<u8>,
}

/// A value the Hub made for a space, such as its `SECRET_KEY_BASE`: sealed
/// as a secret is, and not one of the space's secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedValue {
    pub space_id: SpaceId,
    pub name: String,
    pub created_at: Millis,
    /// The key the value is encrypted with.
    pub key_id: String,
    pub ciphertext: Vec<u8>,
}

/// One change to a space's secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretChange {
    Set {
        name: String,
        key_id: String,
        ciphertext: Vec<u8>,
    },
    Delete {
        name: String,
    },
}

/// An uploaded set of files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub id: BundleId,
    pub created_at: Millis,
    pub space_id: SpaceId,
    pub content_hash: String,
    /// Bytes.
    pub size: i64,
    pub file_count: i64,
}

/// A deployment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deployment {
    pub id: DeploymentId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub space_id: SpaceId,
    /// `None` while a foreign bundle is converted, and after a conversion
    /// that did not end.
    pub bundle_id: Option<BundleId>,
    /// The held archive the deployment converts (stage 3b).
    pub foreign_bundle_id: Option<ForeignBundleId>,
    /// Whether the space keeps its current settings (stage 3b).
    pub keep_settings: bool,
    pub user_id: UserId,
    pub state: DeploymentState,
    pub error_code: Option<ErrorCode>,
    pub fault: Option<Fault>,
    /// The version a successful deployment produced.
    pub version_id: Option<VersionId>,
    pub finished_at: Option<Millis>,
    /// The node that carries the deployment out.
    pub node_id: String,
    /// The run the deployment started, for a document. Written by
    /// `set_deployment_run` only.
    pub run_id: Option<RunId>,
    /// What a deployment from a source fetched, stored with the row when
    /// the deployment is created.
    pub source: Option<DeploymentSource>,
    /// What started it (stage 3a).
    pub trigger: DeploymentTrigger,
}

/// A change to a space that replaces its instances without a new bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub id: ChangeId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub space_id: SpaceId,
    pub user_id: UserId,
    pub kind: ChangeKind,
    pub state: ChangeState,
    pub error_code: Option<ErrorCode>,
    pub finished_at: Option<Millis>,
    /// What the change says besides an error: that the owner's approval
    /// was not recorded (DB-31 (4)). Kept with the row, so it is read after
    /// a restart and from another member.
    pub note: Option<String>,
}

/// A space whose active version is a program that its publisher uploaded and
/// a Hub checked, with what is said of that version.
#[derive(Clone, Debug, PartialEq)]
pub struct ServesUploaded {
    pub space_id: SpaceId,
    pub space: SpaceName,
    pub version_id: VersionId,
    pub number: i64,
    /// When the version was made.
    pub created_at: Millis,
    pub plan: VersionPlan,
}

/// The environment the active version of a space runs from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedTree {
    pub space: SpaceName,
    /// The version's backend. `None`: a database of before backends.
    pub backend: Option<String>,
    /// The name of its tree in `envs/` ([`EnvironmentClaim::served_name`]).
    pub tree: String,
}

/// Whether the plan brings an uploaded program that a Hub checked.
pub(crate) fn brings_checked_upload(plan: &VersionPlan) -> bool {
    matches!(
        plan.environment(),
        Some(EnvironmentPlan::PrebuiltBinary {
            checked: Some(_),
            ..
        })
    )
}

/// A version: a bundle with its stored plan, environment and settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    pub id: VersionId,
    pub created_at: Millis,
    pub space_id: SpaceId,
    pub bundle_id: BundleId,
    /// The store sets it at insert: one more than the space's highest.
    pub number: i64,
    pub plan: VersionPlan,
    pub plan_version: u32,
    /// The version of the content-type definition that made the plan.
    pub definition_version: String,
    pub environment_id: Option<EnvironmentId>,
    /// The version of its interpreter or toolchain, to be shown; nothing is
    /// chosen by it. Of Elixir it is the text of [`elixir_version_text`]. A
    /// node of a release before that text shows it as it is.
    pub interpreter_version: Option<String>,
    pub interpreter_path: Option<String>,
    /// The space settings the version was activated with.
    pub settings: SpaceSettings,
    /// The parameters the version declares (stage 3d). Empty without
    /// `[params]`.
    pub params: ParamDecls,
    /// The backend it was made on (stage 4). `None` for a version from
    /// before migration 17 until the Hub assigns it.
    pub backend: Option<String>,
    /// The image id it runs on (stage 4.3, C81). `None` on a backend
    /// without images.
    pub image_id: Option<String>,
    /// The first of the columns `plan`, `settings` and `params` that this
    /// release cannot read, for a version the next release wrote (C13,
    /// §7). The version is listed, but it is never run and never made
    /// active; its column holds a stand-in value. Not stored.
    pub not_understood: Option<&'static str>,
}

/// What comes before the version of Erlang/OTP in [`elixir_version_text`].
const ERLANG: &str = " (Erlang/OTP ";

/// The versions of Elixir and Erlang/OTP that a version was built with, as
/// [`Version::interpreter_version`] keeps them: `1.18.4 (Erlang/OTP 27.3.4)`.
/// [`read_elixir_version`] reads it.
pub fn elixir_version_text(elixir: &str, otp: &str) -> String {
    if otp.is_empty() {
        return elixir.to_owned();
    }
    format!("{elixir}{ERLANG}{otp})")
}

/// The versions of Elixir and Erlang/OTP of a text that
/// [`elixir_version_text`] wrote. Any other text, such as the bare version of
/// Elixir that was stored before, is given back whole, without the second.
pub fn read_elixir_version(text: &str) -> (&str, Option<&str>) {
    text.strip_suffix(')')
        .and_then(|text| text.split_once(ERLANG))
        .filter(|(elixir, otp)| !elixir.is_empty() && !otp.is_empty() && !otp.contains(['(', ')']))
        .map_or((text, None), |(elixir, otp)| (elixir, Some(otp)))
}

/// A restored environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    pub id: EnvironmentId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub key: String,
    pub kind: EnvironmentKind,
    /// The only space that may use the environment. `None`: it is shared.
    pub private_space_id: Option<SpaceId>,
    pub state: EnvironmentState,
    /// Bytes on disk, once known.
    pub size: Option<i64>,
    pub last_used_at: Millis,
    /// The backend it was built on (stage 4).
    pub backend: Option<String>,
    /// The image id it was built in (stage 4.3, C81). Its row in `images`
    /// is kept while this refers to it (C125(6)).
    pub image_id: Option<String>,
}

/// The claim row of an environment (stage 5, piece 5.2b2, C97): who
/// builds it, the number of the next tree's name, and the name of the
/// tree that is finished. An environment never claimed has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentClaim {
    pub environment_id: EnvironmentId,
    /// The latest number given; the next claim is one more.
    pub last_number: i64,
    /// The member that holds the claim now, and the number of that claim.
    pub held_by: Option<(NodeId, i64)>,
    /// The recorded name of the finished tree. `None`: the name is the
    /// key, as every environment built before this release has it.
    pub tree: Option<String>,
    /// The last tree a deployment that ran from it has succeeded with
    /// (C149). `None`: no tree was proved after this was recorded.
    pub proved: Option<String>,
}

impl EnvironmentClaim {
    /// The name of the tree the spaces that are not building the
    /// environment run from: the last proved tree, else the finished one,
    /// else the key (C149).
    pub fn served_name(&self, key: &str) -> String {
        self.proved.clone().unwrap_or_else(|| self.tree_name(key))
    }

    /// The name of the tree for the environment with this `key`: the
    /// recorded one, else the key.
    pub fn tree_name(&self, key: &str) -> String {
        self.tree.clone().unwrap_or_else(|| key.to_owned())
    }
}

/// How [`crate::repo::EnvironmentRepo::claim_environment`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvironmentClaimed {
    /// The caller holds the claim, with this number: the tree is named
    /// `<key>.<number>`.
    Yes(i64),
    /// A member holds it: its id and the number of its claim.
    Held(NodeId, i64),
}

/// How a claim on a build ends with a finished tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimEnd<'a> {
    /// The claim's number, and the member that holds it.
    pub number: i64,
    pub member: &'a NodeId,
    /// The name of the finished tree.
    pub tree: &'a str,
    /// The name of the tree it replaces, if any.
    pub replaced: Option<&'a str>,
    pub size: Option<i64>,
}

/// The tree a succeeded deployment ran from, recorded with its end (C149).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proves<'a> {
    pub environment: EnvironmentId,
    pub tree: &'a str,
}

impl Proves<'_> {
    /// Whether the end of a deployment that ran from this tree proves it,
    /// given the environment's current tree and its proved tree (C150(1)):
    /// when it is the current tree, or its claim number is greater than
    /// the proved one's. A proof never goes back, so a deployment that
    /// ends late, out of order, writes its end alone. A name with no
    /// claim number counts as 0.
    pub fn proves_now(&self, current: Option<&str>, proved: Option<&str>) -> bool {
        if proved == Some(self.tree) {
            return false;
        }
        current.is_none_or(|current| current == self.tree)
            || proved.is_none_or(|proved| claim_number_of(self.tree) > claim_number_of(proved))
    }
}

/// The claim number in a tree's name (`<key>.<number>`); 0 for the bare
/// key or a name that has none.
pub fn claim_number_of(name: &str) -> i64 {
    name.rsplit_once('.')
        .and_then(|(_, number)| number.parse::<i64>().ok())
        .unwrap_or(0)
}

/// A tree that a rebuild replaced (C97).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldTree {
    pub name: String,
    pub environment_id: EnvironmentId,
    pub became_old_at: Millis,
}

/// The claim of a writable cache (C97, C112(3)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheClaim {
    pub cache: String,
    pub claimed_by: NodeId,
    pub claimed_at: Millis,
}

/// One run of a job-kind space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: RunId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub space_id: SpaceId,
    /// The version the run uses: the one active when it was requested.
    pub version_id: VersionId,
    /// Kept with the run, which outlives its version.
    pub version_number: i64,
    pub trigger: RunTrigger,
    /// The run this one repeats.
    pub retry_of: Option<RunId>,
    /// Counted from 1.
    pub attempt: i64,
    pub requested_by: Option<UserId>,
    pub state: RunState,
    /// A retry may not start before this time.
    pub not_before: Option<Millis>,
    pub exit_code: Option<i32>,
    /// Why it did not succeed: a `run.*` code.
    pub reason: Option<ErrorCode>,
    pub message: Option<String>,
    pub started_at: Option<Millis>,
    pub finished_at: Option<Millis>,
    /// Names the run's unit and runtime directory. Set before the backend
    /// is asked to start the run.
    pub instance_id: Option<InstanceId>,
    /// The run's time limit in milliseconds, the space's `run_timeout`
    /// when it was started. Set with `started_at`; a later change of the
    /// setting does not change it.
    pub time_limit: Option<Millis>,
    pub node_id: String,
    /// The firing of the space's schedule the run was started for.
    /// Information only: the schedule's mark keeps a firing from starting
    /// twice.
    pub scheduled_for: Option<Millis>,
    /// The complete values of the version's parameters the run uses, given
    /// and defaulted, as JSON (stage 3d). `None` for a version that
    /// declares none, and for runs made before parameters existed.
    pub params: Option<serde_json::Map<String, serde_json::Value>>,
    /// Whether the request that made the run gave values. Such a run gets
    /// no owner's token unless its requester is the space's current owner
    /// (C27). A retry keeps it.
    pub params_given: bool,
    /// The variant the run renders (stage 3d); empty for the default
    /// rendering. A retry keeps it.
    pub variant: String,
    /// Whether the run was started with a deadline that its holder moves
    /// (stage 5, C79). A run without one is never tried again by the Hub
    /// itself when its holder is gone: it may still be running.
    pub has_deadline: bool,
    /// The hook the run came through (webhooks, C3), if any. A retry keeps
    /// it. Not a reference: the hook may be removed before the run's
    /// record is pruned.
    pub hook_id: Option<HookId>,
}

/// What a request for a run must pass, decided in the store over the
/// space's unfinished runs (stage 5, C84): the same answer whichever
/// member asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunGate {
    /// The space's `concurrency`. With `skip`, a request is refused while
    /// a run of the same variant is queued or running.
    pub concurrency: openseat_types::settings::Concurrency,
    /// The most runs of the space that may wait (`limits.run_queue`).
    pub queue: u32,
}

/// What the store answered a request for a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admitted {
    /// The run is stored, `queued`.
    Yes,
    /// A run of the same variant is not over, and the space skips.
    /// Nothing is stored.
    AlreadyActive(RunId, RunState),
    /// So many runs of the space wait already. Nothing is stored.
    QueueFull(usize),
}

impl RunGate {
    /// The answer for a run of `variant`, given the space's unfinished
    /// runs, each with its state and variant.
    pub fn admits(&self, unfinished: &[(RunId, RunState, String)], variant: &str) -> Admitted {
        if self.concurrency == openseat_types::settings::Concurrency::Skip
            && let Some((id, state, _)) = unfinished.iter().find(|(_, _, of)| of == variant)
        {
            return Admitted::AlreadyActive(*id, *state);
        }
        let waiting = unfinished
            .iter()
            .filter(|(_, state, _)| *state == RunState::Queued)
            .count();
        if waiting >= usize::try_from(self.queue).unwrap_or(usize::MAX) {
            return Admitted::QueueFull(waiting);
        }
        Admitted::Yes
    }
}

/// What the take of a waiting run must pass, decided in the store over
/// the space's running runs (stage 5, C84).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TakeGate {
    /// The space is kept on one member (`capacity.nodes = "one"`): the
    /// first take of a run makes the taker the holder, unless members
    /// have instances that name another (C75).
    pub one: bool,
    /// The most runs of the space that may be `running` once the run is
    /// taken (`limits.runs_per_space`); `None` for a run that no limit of
    /// its space holds, as the render of a deployment.
    pub per_space: Option<u32>,
    /// With `allow`, runs of one variant overlap. With `queue` or `skip`,
    /// the run is taken only while no run of its variant is `running`.
    pub concurrency: openseat_types::settings::Concurrency,
}

impl TakeGate {
    /// Whether one more run of `variant` may be `running`, given the
    /// variants of the space's running runs.
    pub fn admits(&self, going: &[String], variant: &str) -> bool {
        self.per_space
            .is_none_or(|most| going.len() < usize::try_from(most).unwrap_or(usize::MAX))
            && (self.concurrency == openseat_types::settings::Concurrency::Allow
                || !going.iter().any(|of| of == variant))
    }
}

/// What the store answered the take of a waiting run.
#[derive(Clone, Debug, PartialEq, Eq)]
// One value exists per call, and it is taken apart at once.
#[allow(clippy::large_enum_variant)]
pub enum Taken {
    /// The run is `running` and names the taker. The stored row.
    Yes(Run),
    /// The space's limits allow no further run now, or a migration may not
    /// run now (see `RunRepo::take_run`). Nothing is written.
    NoRoom,
    /// The run does not wait any more as the taker read it: it was
    /// taken, cancelled or changed. Nothing is written.
    NotQueued,
    /// The space is held by another member, which alone takes its runs
    /// (C102). Nothing is written.
    HeldBy(NodeId),
}

impl Taken {
    /// Whether the stored row shows the take of `run` by `node`: a take
    /// that was made, and whose answer may have been lost (C129(3)).
    pub fn was_made(stored: &Run, run: &Run, node: &NodeId) -> bool {
        stored.state == openseat_types::api::runs::RunState::Running
            && stored.node_id == node.as_str()
            && run.instance_id.is_some()
            && stored.instance_id == run.instance_id
    }
}

/// What the store answered the end of a run written as its holder.
#[derive(Clone, Debug, PartialEq)]
// One value exists per call, and it is taken apart at once.
#[allow(clippy::large_enum_variant)]
pub enum Ended {
    Yes(EndedRun),
    /// The run's row names another member. Nothing is written.
    NotMine,
}

/// What a space's schedule holds beside its settings. A space has one
/// for its default rendering and one for each variant with a schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleRow {
    pub space_id: SpaceId,
    /// The variant whose schedule this is (stage 3d); empty for the
    /// default's, which is in `[job]`.
    pub variant: String,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// The fields and the zone `mark` belongs to.
    pub key: String,
    /// The time of the last firing dealt with. A firing at or before it is
    /// never dealt with.
    pub mark: Millis,
    pub paused: bool,
    /// The last firing that started a run, and that run.
    pub last_fired_at: Option<Millis>,
    pub last_run_id: Option<RunId>,
    /// The first firing after `mark`, as the scheduler worked it out;
    /// `None` until it is worked out again after a change of the row,
    /// and [`NEVER`] for a schedule that does not fire or does not parse.
    pub next_at: Option<Millis>,
}

/// The `next_at` of a schedule that does not fire or does not parse: it
/// is never due.
pub const NEVER: Millis = Millis::MAX;

/// A firing of a schedule being dealt with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Firing {
    /// The variant whose schedule it is a firing of; empty for the
    /// default's. A run it starts renders that variant.
    pub variant: String,
    /// The fields and the zone of the schedule it is a firing of.
    pub key: String,
    /// When it is due.
    pub at: Millis,
    /// The schedule's first firing after it, or [`NEVER`].
    pub next_at: Millis,
}

text_enum! {
    /// Which list of a space's mail settings a mail comes from.
    MailKind { Success => "success", Failure => "failure", FollowFailed => "follow_failed" }
}

/// A space's mail settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceMail {
    pub space_id: SpaceId,
    /// The variant these settings are for (stage 3d); empty for the
    /// default rendering's.
    pub variant: String,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// Entries as text: `owner`, `collaborators`, `viewers` or an address.
    pub on_success: Vec<String>,
    pub on_failure: Vec<String>,
    /// Who set them last.
    pub set_by: Option<UserId>,
}

impl SpaceMail {
    pub fn list(&self, kind: MailKind) -> &[String] {
        match kind {
            MailKind::Success => &self.on_success,
            MailKind::Failure => &self.on_failure,
            // Goes to the source owner, not to a list.
            MailKind::FollowFailed => &[],
        }
    }
}

/// The most outbox rows one space may have waiting. The end of a run that
/// would go beyond it writes none.
pub const OUTBOX_PER_SPACE: i64 = 500;

/// What the update that records the end of a run writes besides the run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EndWrites {
    /// The list whose outbox rows are written, unless `retry` is stored.
    pub mail: Option<MailKind>,
    /// Asks for a notification row too (webhooks, C14): written unless
    /// `retry` is stored, when the space has a notification that is not
    /// suspended and that wants this end. The run's end must be one that
    /// mail would be sent about; the caller decides that, as it does for
    /// `mail`.
    pub notify: Option<NotifyFacts>,
    /// A run that tries this one again, inserted in the same transaction.
    /// When it cannot be stored, the rows of `mail` are written instead.
    pub retry: Option<Run>,
    /// The run's unit, when it may still be going: recorded in the same
    /// transaction, so that the end is never stored without it, nor the
    /// record without the end (EL5).
    pub unit: Option<StrayUnit>,
}

/// What the update that recorded the end of a run wrote.
#[derive(Clone, Debug, PartialEq)]
pub struct EndedRun {
    pub run: Run,
    /// The retry, when it was stored.
    pub retry: Option<Run>,
    /// Outbox rows not written because the space had
    /// [`OUTBOX_PER_SPACE`] waiting.
    pub unwritten: usize,
    /// The notification rows that were dropped to make room for this end's
    /// row (C29), each with the space it was of and the cap.
    pub notify_dropped: Vec<(SpaceId, NotifyCap)>,
}

/// One row of the outbox: one entry of a list, for one run; or, of the
/// kind `follow_failed`, the source owner, for one commit (stage 3a).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxRow {
    pub id: MailId,
    pub created_at: Millis,
    pub space_id: SpaceId,
    /// `None` for `follow_failed`.
    pub run_id: Option<RunId>,
    /// The variant the run rendered (stage 3d); empty for the default.
    pub variant: String,
    /// The deployment of a `follow_failed` mail, if one was made.
    pub deployment_id: Option<DeploymentId>,
    /// The commit of a `follow_failed` mail.
    pub commit: Option<String>,
    /// A role or an address, as in the list; for `follow_failed`, the
    /// source owner's id.
    pub entry: String,
    pub kind: MailKind,
    /// Attempts that failed for now.
    pub attempts: i64,
    pub next_attempt_at: Millis,
    /// What the mail tells of the run, kept in case its record is pruned.
    pub version_number: i64,
    pub result: RunState,
    pub reason: Option<ErrorCode>,
    pub started_at: Option<Millis>,
    pub finished_at: Option<Millis>,
    /// The addresses already dealt with for the run, in lower case.
    pub done: Vec<String>,
    /// Mails of the run given up so far.
    pub given_up: i64,
}

/// What became of the mails of one space, or of the Hub, in one hour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailCount {
    /// Mails sent that count against the limit: for a space, all but the
    /// owner's failure mails.
    pub sent: i64,
    pub dropped: i64,
    /// For a space: the owner's failure mails sent, which are exempt from
    /// the space's limit and bounded on their own.
    pub exempt: i64,
    /// For a space: the mails about commits that following gave up on,
    /// bounded on their own (stage 3a).
    pub follow: i64,
}

/// A run's unit the Hub stopped looking after while it may still be
/// running: it could not be stopped. It counts for its space until it is
/// known to be gone or `until` has passed, after which its own time limit
/// has surely ended it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrayUnit {
    pub run_id: RunId,
    pub space_id: SpaceId,
    pub instance_id: InstanceId,
    pub until: Millis,
}

/// One published output of a job-kind space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub id: OutputId,
    pub created_at: Millis,
    pub space_id: SpaceId,
    pub run_id: RunId,
    pub version_id: VersionId,
    pub version_number: i64,
    /// Bytes.
    pub size: i64,
    pub file_count: i64,
    /// The file a directory path serves, relative to the tree.
    pub index_file: String,
    /// When it stopped being current.
    pub superseded_at: Option<Millis>,
    /// The variant it was rendered for (stage 3d); empty for the default
    /// rendering. The run's.
    pub variant: String,
}

/// An integration: an OAuth 2.0 client of one external service (stage 2b).
/// Only `display_name`, the client secret and `scopes` ever change (B1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Integration {
    pub id: IntegrationId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub name: String,
    pub display_name: String,
    pub template: Template,
    pub kind: IntegrationKind,
    /// `gitlab`: the server's address.
    pub base_url: Option<String>,
    /// `oauth2`: the service's addresses.
    pub endpoints: Option<Endpoints>,
    pub client_id: String,
    /// The client secret, sealed and bound to this row's
    /// `client_secret_ciphertext`.
    pub client_secret_key_id: String,
    pub client_secret_ciphertext: Vec<u8>,
    pub scopes: Vec<String>,
}

/// A user's account at the service of an integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub id: ConnectionId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub user_id: UserId,
    pub integration_id: IntegrationId,
    /// The external account's unchanging id.
    pub account_id: String,
    /// Its name, for display.
    pub account_name: String,
    pub tokens: SealedTokens,
    pub granted_scopes: Vec<String>,
    pub state: ConnectionState,
    /// Increases whenever the tokens are replaced.
    pub generation: i64,
    pub connected_at: Millis,
}

/// A connection's tokens, sealed with one key, each bound to its row and
/// column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedTokens {
    pub key_id: String,
    pub access_ciphertext: Vec<u8>,
    pub refresh_ciphertext: Option<Vec<u8>>,
    /// When the access token ends, if the service said.
    pub access_expires_at: Option<Millis>,
}

/// The Git source of a space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub space_id: SpaceId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub integration_id: IntegrationId,
    pub repository: String,
    pub git_ref: String,
    pub path: String,
    pub set_by: UserId,
    pub set_at: Millis,
    /// Whether the space follows the source, with the account of `set_by`
    /// (stage 3a).
    pub follow: bool,
    /// The commit last tried, by following or by a person.
    pub tried_commit: Option<String>,
    /// How often it was tried.
    pub tries: i64,
    /// Following will not try it again.
    pub tried_given_up: bool,
    /// Why following stopped, while it is off because it stopped.
    pub stopped_reason: Option<FollowStop>,
    /// When a push hook asked for an early poll of the source, while that
    /// has not been done (webhooks, C7). Outside `revision` (C23): writing
    /// or clearing it never changes it, and `put_source` leaves it as it
    /// is.
    pub poll_requested_at: Option<Millis>,
    /// When the last early poll was made (C26). Outside `revision` as well.
    pub early_polled_at: Option<Millis>,
}

/// What a deployment from a source fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeploymentSource {
    pub repository: String,
    pub git_ref: String,
    pub commit: String,
}

/// An integration attached to a space (stage 2b, milestone 2b.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub space_id: SpaceId,
    pub integration_id: IntegrationId,
    pub attached_as: AttachedAs,
    pub attached_by: UserId,
    pub attached_at: Millis,
}

/// A viewer's consent for one space and one integration (B10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub id: GrantId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    pub user_id: UserId,
    pub space_id: SpaceId,
    pub integration_id: IntegrationId,
    /// The external account it was given for.
    pub account_id: String,
    /// The scopes the connection had when it was given.
    pub granted_scopes: Vec<String>,
    /// The space's owner when it was given.
    pub owner: Owner,
    /// The galaxy's control revision when it was given, for a galaxy's
    /// space (GX-62). `None` for an account's space.
    pub control_revision: Option<i64>,
    pub granted_at: Millis,
    pub last_used_at: Option<Millis>,
}

/// The parts of a space's state its owner put in place or approved (B13).
/// A part that is `None` was never approved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Approved {
    pub version_id: Option<VersionId>,
    /// A digest of the space's own settings.
    pub settings: Option<String>,
    pub secrets_revision: Option<i64>,
    pub by: Option<UserId>,
    /// When each part was last approved, so that the owner is shown every
    /// change made to a part since then, also one made before a later
    /// approval of another part.
    pub version_at: Option<Millis>,
    pub settings_at: Option<Millis>,
    pub secrets_at: Option<Millis>,
    /// The backend the owner approved (stage 4): `space_hub.approved_backend`.
    pub backend: Option<String>,
}

/// What a space's own row does not hold about its Hub socket.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpaceHub {
    pub self_access: bool,
    pub approved: Approved,
}

/// What the update that made a job's version active wrote beside the
/// space (stage 3d, piece 3d.2-A2).
#[derive(Clone, Debug, PartialEq)]
pub struct Activated {
    /// The space as stored.
    pub space: Space,
    /// The refresh runs stored, one for each variant that had no queued
    /// run of the version with its values (C18).
    pub refresh: Vec<Run>,
    /// Queued refresh runs of other versions, now cancelled (C31).
    pub cancelled: Vec<RunId>,
    /// Variants that left the settings: their output and mail settings
    /// are kept for [`VARIANT_KEPT_MS`].
    pub gone: Vec<String>,
    /// Variants that came back with the complete values recorded when they
    /// left: their output and mail settings are theirs again (C30).
    pub returned: Vec<String>,
    /// Variants that came back with other values: what was kept of them
    /// was deleted.
    pub purged: Vec<PurgedVariant>,
    /// Variants that left longest ago, beyond [`VARIANTS_GONE_KEPT`]: what
    /// was kept of them was deleted.
    pub too_many: Vec<PurgedVariant>,
}

/// A variant whose kept output and mail settings were deleted. The files
/// of `outputs` are the caller's to remove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurgedVariant {
    pub space_id: SpaceId,
    pub variant: String,
    pub outputs: Vec<OutputId>,
}

/// A variant that is no longer in its space's settings (C9, C30).
#[derive(Clone, Debug, PartialEq)]
pub struct GoneVariant {
    pub space_id: SpaceId,
    pub variant: String,
    /// Its complete values when it left, as JSON; `null` when they did not
    /// fit the version active then.
    pub params: serde_json::Value,
    pub gone_at: Millis,
}

/// How long a variant that left the settings keeps its output and mail
/// settings: seven days.
pub const VARIANT_KEPT_MS: Millis = 7 * 24 * 60 * 60 * 1000;

/// The most variants a space keeps the output and mail settings of after
/// they left its settings; beyond it, those that left longest ago are
/// deleted first, at the activation that removes one more.
pub const VARIANTS_GONE_KEPT: u32 = 32;

/// A backend the Hub has known (stage 4), with its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendRow {
    pub name: String,
    /// The kind it was first recorded with.
    pub kind: String,
    /// `open`, `closed` or `stopped`; never `missing`, which is shown
    /// only.
    pub state: BackendState,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// Who changed the state last; not a reference, so that the account
    /// can be deleted.
    pub changed_by: Option<UserId>,
}

/// A name a backend is configured with that the store records with
/// another kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindClash {
    pub name: String,
    /// The kind the store records.
    pub recorded: String,
    /// The kind the configuration names.
    pub configured: String,
}

/// What a start asks the store to record of the backends, in one
/// transaction (C59, C60): see `BackendRepo::record_backends_at_start`.
#[derive(Clone, Copy, Debug)]
pub struct BackendsAtStart<'a> {
    /// The configured backends, as (name, kind).
    pub configured: &'a [(String, String)],
    /// The default backend's name.
    pub default: &'a str,
    /// Whether spaces deployed before the upgrade may go to the default:
    /// true when it is of the kind earlier stages ran on. False refuses
    /// the start while such spaces wait.
    pub default_takes_spaces: bool,
    pub now: Millis,
}

/// What `BackendRepo::record_backends_at_start` did. Every outcome but
/// `Recorded` changed nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtStart {
    /// The backends are recorded. `assigned` is how many spaces of before
    /// the upgrade went to the default, when an assignment was made;
    /// `environments`, how many environments that still had no backend
    /// were given the default (C129(4)).
    Recorded {
        assigned: Option<u64>,
        environments: u64,
    },
    /// The default backend is recorded as `closed`.
    DefaultClosed,
    /// A configured name is recorded with another kind.
    Clash(KindClash),
    /// This many spaces deployed before the upgrade wait for
    /// `openseat-hub backend assign`.
    SpacesWait(u64),
}

/// What a backend established of its protections, the last time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtectionCheck {
    pub backend: String,
    pub kind: String,
    pub checked_at: Millis,
    pub hub_version: String,
    /// The version of what the kind drives, such as the helper's protocol.
    pub kind_version: String,
    /// The declarations, as JSON.
    pub result: String,
}

/// What the Hub found in one image id (stage 4.3, C81): the row of
/// The state of an image as the store keeps it (C125(6)): what its
/// self-test found. A state that is not known, which a client may read
/// from a newer Hub, has no value here and so is never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredImageState {
    Usable,
    Unusable,
}

impl StoredImageState {
    pub const fn as_str(self) -> &'static str {
        match self {
            StoredImageState::Usable => "usable",
            StoredImageState::Unusable => "unusable",
        }
    }

    pub fn parse(text: &str) -> Option<StoredImageState> {
        [StoredImageState::Usable, StoredImageState::Unusable]
            .into_iter()
            .find(|s| s.as_str() == text)
    }
}

impl From<StoredImageState> for ImageState {
    fn from(state: StoredImageState) -> ImageState {
        match state {
            StoredImageState::Usable => ImageState::Usable,
            StoredImageState::Unusable => ImageState::Unusable,
        }
    }
}

/// What refers to an image id (C141(4)): what `admin images` shows of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageUseCount {
    /// The stored versions on the id, retained ones included.
    pub versions: u64,
    /// The spaces whose active version is on the id.
    pub active_spaces: u64,
    /// The environment rows built on the id.
    pub environments: u64,
}

/// `images`: one row per backend and image id (C125(6)). The first record
/// of an id on a backend is kept: a later record of it changes only
/// `checked_at`, `state` and `reason`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRow {
    /// The backend it was found on; with the id, the row's key.
    pub backend: String,
    pub image_id: String,
    /// The configured name the id was first seen under.
    pub name: String,
    pub first_seen_at: Millis,
    pub checked_at: Millis,
    /// The platform of its environments, from the image's self-test.
    pub os: String,
    pub os_version: String,
    pub arch: String,
    /// JSON: the interpreters as configured when the id was first seen.
    pub interpreters: String,
    /// JSON: the tools as configured when the id was first seen.
    pub tools: String,
    pub r_platform: Option<String>,
    pub state: StoredImageState,
    /// Why it is `unusable`.
    pub reason: Option<String>,
}

/// A rebuild of spaces (stage 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildRow {
    pub id: RebuildId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// Not a reference, so that the account can be deleted.
    pub requested_by: Option<UserId>,
    pub state: RebuildState,
    pub to_backend: Option<String>,
    pub allow_weaker: bool,
    pub include_owner_integrations: bool,
}

/// One space of a rebuild.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebuildSpaceRow {
    pub rebuild_id: RebuildId,
    /// Not a reference: the row stays when the space is deleted.
    pub space_id: SpaceId,
    /// The space's name when the rebuild was made; when the space is
    /// deleted, its name as it was then.
    pub space_name: SpaceName,
    /// The order in which the spaces are rebuilt, from 0; unique within a
    /// rebuild.
    pub position: i64,
    pub state: RebuildSpaceState,
    /// A move's phase; checked by the caller, not by the store.
    pub phase: Option<String>,
    /// Not a reference: the deployment may be deleted with its space.
    pub deployment_id: Option<DeploymentId>,
    pub reason: Option<String>,
    /// Since when a move holds the space: set by the caller with the
    /// move's first phase and kept while it has one (C126(10)).
    pub held_since: Option<Millis>,
    /// The backend a move leaves: set by the caller with the move's first
    /// phase, so that a move a stopped Hub left knows its source
    /// (C131(2)).
    pub from_backend: Option<String>,
}

text_enum! {
    /// What a row of remains names (C126): a space's data on a backend, a
    /// private environment on its backend, or the Hub's own files of a
    /// deleted space (its logs, held archives, outputs and bundles).
    RemainKind { Data => "data", Environment => "environment", Files => "files" }
}

/// One thing a deletion or a move still has to remove (C126): a row of
/// remains. It is not a row of a rebuild, and no end of a move writes it.
/// A row is named by its space, backend, kind and key together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remain {
    /// Not a reference: the row outlives the space.
    pub space_id: SpaceId,
    /// The space's name when the row was written.
    pub space_name: String,
    /// `None` for the Hub's own files.
    pub backend: Option<String>,
    pub kind: RemainKind,
    /// The environment's key; `None` for the others.
    pub key: Option<String>,
    /// When the row was written.
    pub since: Millis,
    /// How often its removal was tried and failed.
    pub tries: i64,
    pub tried_at: Option<Millis>,
    pub last_error: Option<String>,
    /// The logs of a deleted space's deployments and runs, for its `files`
    /// row: written by the store in the step that deletes the space, from
    /// the rows it deletes (C131(9)). Empty for every other row.
    pub logs: RemainLogs,
}

/// The logs a `files` row of remains names, by the ids of the deployments
/// and runs that wrote them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemainLogs {
    pub deployments: Vec<DeploymentId>,
    pub runs: Vec<RunId>,
}

impl RemainLogs {
    /// As stored: empty when there are none, else a JSON object.
    pub fn to_text(&self) -> String {
        if self.deployments.is_empty() && self.runs.is_empty() {
            return String::new();
        }
        let ids = |ids: Vec<String>| serde_json::Value::from(ids);
        serde_json::json!({
            "deployments": ids(self.deployments.iter().map(ToString::to_string).collect()),
            "runs": ids(self.runs.iter().map(ToString::to_string).collect()),
        })
        .to_string()
    }

    /// From the stored text; what cannot be read is left out.
    pub fn from_text(text: &str) -> RemainLogs {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return RemainLogs::default();
        };
        let ids = |name: &str| -> Vec<String> {
            value[name]
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        RemainLogs {
            deployments: ids("deployments")
                .iter()
                .filter_map(|id| id.parse().ok())
                .collect(),
            runs: ids("runs")
                .iter()
                .filter_map(|id| id.parse().ok())
                .collect(),
        }
    }
}

impl Remain {
    /// A row not tried yet.
    pub fn new(
        space_id: SpaceId,
        space_name: &str,
        backend: Option<&str>,
        kind: RemainKind,
        key: Option<&str>,
        since: Millis,
    ) -> Remain {
        Remain {
            space_id,
            space_name: space_name.to_owned(),
            backend: backend.map(str::to_owned),
            kind,
            key: key.map(str::to_owned),
            since,
            tries: 0,
            tried_at: None,
            last_error: None,
            logs: RemainLogs::default(),
        }
    }

    /// Whether `other` names the same thing.
    pub fn same(&self, other: &Remain) -> bool {
        self.space_id == other.space_id
            && self.backend == other.backend
            && self.kind == other.kind
            && self.key == other.key
    }
}

/// The reason a running rebuild gives a space deleted before its turn
/// came or while it was deployed.
pub const REBUILD_SPACE_DELETED: &str = "the space was deleted";

/// What `check` reads of the backends' records from a database it does
/// not open as the Hub does (C125(5)): read-only, nothing migrated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendFacts {
    /// Every space, with the backend recorded for it.
    pub spaces: Vec<(SpaceId, Option<String>)>,
    /// Each backend's recorded state.
    pub states: Vec<(String, BackendState)>,
    /// Every container-side id held, in use or being released, by id.
    pub container_uids: Vec<StoredUid>,
    /// Whether the database has the table of container-side ids: one an
    /// older release left has none until the Hub migrates it.
    pub has_container_uids: bool,
    /// Why nothing was read, when the database could not be opened
    /// without leaving a file beside it (C132(4)).
    pub unread: Option<String>,
}

// ---------------------------------------------------------------------
// Members of a cluster (stage 5, milestone 5.2).

pub use openseat_types::id::NodeId;

/// The state of a member. `Gone` and `Left` are ended: such a member
/// writes nothing, and its row is removed a day later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberState {
    Joining,
    Active,
    Draining,
    Gone,
    Left,
}

impl MemberState {
    pub const ALL: [MemberState; 5] = [
        MemberState::Joining,
        MemberState::Active,
        MemberState::Draining,
        MemberState::Gone,
        MemberState::Left,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            MemberState::Joining => "joining",
            MemberState::Active => "active",
            MemberState::Draining => "draining",
            MemberState::Gone => "gone",
            MemberState::Left => "left",
        }
    }

    pub fn parse(text: &str) -> Option<MemberState> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// Whether the member is ended.
    pub const fn is_ended(self) -> bool {
        matches!(self, MemberState::Gone | MemberState::Left)
    }
}

/// Why a member is ended. `Silent` and `Succeeded` belong to `Gone`,
/// `Stopped` and `StoppedRunning` to `Left` (C111).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndedWhy {
    /// Its heartbeat went stale: ended by the janitor, a command or a
    /// joining node.
    Silent,
    /// A later process on the same host took over.
    Succeeded,
    /// An orderly stop with nothing left running.
    Stopped,
    /// An orderly stop while instances or runs go on.
    StoppedRunning,
}

impl EndedWhy {
    pub const ALL: [EndedWhy; 4] = [
        EndedWhy::Silent,
        EndedWhy::Succeeded,
        EndedWhy::Stopped,
        EndedWhy::StoppedRunning,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            EndedWhy::Silent => "silent",
            EndedWhy::Succeeded => "succeeded",
            EndedWhy::Stopped => "stopped",
            EndedWhy::StoppedRunning => "stopped_running",
        }
    }

    pub fn parse(text: &str) -> Option<EndedWhy> {
        Self::ALL.into_iter().find(|why| why.as_str() == text)
    }
}

/// A release, as a member's row names it. Releases are compared by the
/// serial alone (C105).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub text: String,
    pub serial: u32,
}

/// What lets a later process on the same host prove that this one has
/// ended (C93): the boot's identifier, and the device and inode numbers
/// of the lock file the process holds. The process number and its start
/// time are for a message only: they prove nothing.
///
/// `lock_dev`, `lock_ino` and `process_started` are stored as decimal
/// text, since they do not fit the databases' signed integers. They are
/// compared for equality only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMark {
    pub boot_id: String,
    pub lock_dev: u64,
    pub lock_ino: u64,
    pub pid: u32,
    pub process_started: u64,
}

impl HostMark {
    /// Whether the two marks prove one host since its last boot (C93): the
    /// boot is the same, and so is the lock file, which one process holds at
    /// a time. No mark without a boot proves anything. A host that was
    /// started again is not proven: a copy of its disk has the same lock
    /// file too, and another boot.
    pub fn is_same_host(&self, other: &HostMark) -> bool {
        !self.boot_id.is_empty()
            && self.boot_id == other.boot_id
            && self.lock_dev == other.lock_dev
            && self.lock_ino == other.lock_ino
    }
}

/// A member to be made by `join_member`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMember {
    pub id: NodeId,
    pub name: String,
    pub release: Release,
    pub platform: String,
    pub fingerprints: BTreeMap<String, String>,
    pub host: HostMark,
    /// A random value that is also in the member's file on the shared
    /// directory (C104).
    pub proof: String,
}

/// A row of `nodes`: one start of a node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: NodeId,
    pub name: String,
    pub release: Release,
    pub platform: String,
    pub fingerprints: BTreeMap<String, String>,
    pub host: HostMark,
    pub proof: String,
    /// The member that read this member's file and found it equal.
    pub seen_by: Option<NodeId>,
    pub state: MemberState,
    pub created_at: Millis,
    pub ended_at: Option<Millis>,
    pub ended_why: Option<EndedWhy>,
    /// The database's time of the member's last heartbeat: set when the
    /// member is ended, never else. Absent on SQLite unless a heartbeat
    /// was written there.
    pub last_beat_at: Option<Millis>,
    /// When what the member left in other tables was cleaned.
    pub cleaned_at: Option<Millis>,
    pub drain_deadline: Option<Millis>,
    /// When the member was drained, by the database's clock. Kept on a
    /// row that is declared gone: a node that rejoins after that comes back
    /// draining (stage 5, piece 5.2e1).
    pub drained_at: Option<Millis>,
}

/// A member's heartbeat row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Beat {
    pub node_id: NodeId,
    /// By the database's clock.
    pub beat_at: Millis,
    pub published: Option<String>,
}

impl Beat {
    /// Whether the member says that it may run instances which none of its
    /// places shows. One of a release that does not know this says nothing.
    pub fn may_run_unseen(&self) -> bool {
        let read = |text| serde_json::from_str::<serde_json::Value>(text).ok();
        let said = self.published.as_deref().and_then(read);
        said.is_some_and(|said| said["unseen"] == true)
    }
}

/// A lease as its holder holds it: what a write "under" the lease is
/// checked against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseHeld {
    pub name: String,
    pub holder: NodeId,
    pub fencing: i64,
}

/// How `join_member` judges the members it finds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinRule {
    /// A heartbeat older than this, by the database's clock, is stale.
    pub node_timeout: Duration,
    /// The row the caller has the proof of C93 for.
    pub succeeds: Option<NodeId>,
}

/// Why `join_member` made no member. Nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinRefused {
    /// A command holds the `hub` lease: its holder.
    CommandHolds(String),
    /// `succeeds` names a row that cannot be succeeded any more: the
    /// caller reads the rows of its name again.
    Changed,
    /// Another member of the name is not ended and its heartbeat is fresh.
    NameHeld(Box<Member>, Beat),
    /// A member that is not ended is of a release more than one behind
    /// this one: its serial.
    Behind { serial: u32 },
    /// A member that is not ended is of a release more than one ahead.
    Ahead { serial: u32 },
}

/// A deployment that a join ended in the database with the member that
/// drove it (C120(3)): the deployment, and the state it was in before.
/// The row says how it was ended: `succeeded` where its version is its
/// space's active version, else `failed` with `deploy.interrupted`. The
/// process that joined writes the rest of the end: the last record of the
/// deployment's log and the event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndedDeployment {
    pub id: DeploymentId,
    /// The state before the join ended it: the phase that was cut.
    pub was: DeploymentState,
}

/// The answer of `join_member`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Joined {
    /// The new member, `joining`.
    Member(Box<Member>),
    Refused(JoinRefused),
}

/// The answer of `activate_member`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberActivated {
    /// The member is `active` (or was already).
    Yes,
    /// The member is `active`, and the drain its node's earlier member was
    /// in is not carried: no other member is active, and a node that is
    /// the only one working is not drained (piece 5.2e1).
    DrainDropped,
    /// The member is `draining`, with this deadline: it was activated into
    /// the drain that its node's earlier member, declared gone, was in, or
    /// it was draining already (stage 5, piece 5.2e1).
    Draining(Option<Millis>),
    /// Another member is active and none has seen this member's file yet.
    NotSeen,
    /// Another member is active, and nobody has confirmed that the
    /// installation's spaces may run on several nodes (C98).
    Unconfirmed,
    /// The member is ended, or there is no such member.
    Ended,
}

/// The answer of a heartbeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Beaten {
    /// The member's state, and the database's time now.
    Is(MemberState, Millis),
    /// The member is ended: it was declared gone, or it left.
    Gone,
}

/// The answer of `hold_lease`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Leased {
    Held(LeaseHeld),
    /// Another member holds it.
    Other(NodeId),
    /// The caller is an ended member, or no member: it gets no lease.
    NotAMember,
}

/// What cleaning after a member changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoneReport {
    pub deployments_failed: u32,
    /// The deployments the cleaning failed with `deploy.interrupted`, in
    /// the order of their ids: the Hub writes what else an interrupted
    /// deployment gets (C118(4)).
    pub deployments: Vec<DeploymentId>,
    /// The places of instances that were removed with the member's
    /// entries (stage 5, piece 5.2c1).
    pub places: u32,
    /// The rows of users' own instances that were removed.
    pub bound: u32,
    /// The open rows of the member's pods (not its runs') that the
    /// cleaning gave to the cleaner (stage 6, piece 6.3-A, C34): the
    /// cleaner adopts these, and no other.
    pub given: Vec<InstanceId>,
}

/// A member that left as `stopped_running`, and the runs that were not
/// finished when a command looked: what the command says it leaves
/// running (C111).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftRunning {
    pub member: Member,
    pub runs: Vec<RunId>,
}

/// The names of the leases that are not a member's to hold: the `hub`
/// lease of commands, and the mark of a database that was left.
pub const RESERVED_LEASES: [&str; 2] = ["hub", "database-left"];

// ---------------------------------------------------------------------
// Placement: where the instances of a space run among the members
// (stage 5, piece 5.2c1).

pub use openseat_types::ports::{
    ClaimReason, Claimed, Dropped, PlaceLimits, Restamped, RunningPlaces, Unseen,
};

/// A claim of a place for one more instance, by the member `node`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceClaim {
    pub node: NodeId,
    pub space: SpaceId,
    pub version: VersionId,
    /// The `wanted` number the node built its spec from.
    pub wanted: i64,
    pub limits: PlaceLimits,
    pub reason: ClaimReason,
    /// The user whose own instance it is.
    pub user: Option<UserId>,
    /// For [`ClaimReason::Minimum`]: how long the claiming node has been
    /// told, by its poll and without a break, that the space is below its
    /// minimum, in milliseconds (C166). Other reasons ignore it.
    pub short_for_ms: u64,
}

/// One row of `placement_entries`: the instances `owner` has of
/// `version`, started for the number `wanted`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub space: SpaceId,
    pub owner: NodeId,
    pub version: VersionId,
    pub wanted: i64,
    pub count: u32,
}

/// One row of `space_placement`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementRow {
    pub space: SpaceId,
    /// Rises with every decision that changed something.
    pub revision: i64,
    pub wanted: i64,
    pub minimum: u32,
    pub holder: Option<NodeId>,
}

/// A space whose instances of the present number are fewer than its
/// minimum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BelowMinimum {
    pub space: SpaceId,
    /// The space's present `wanted` number.
    pub wanted: i64,
    /// How many instances are missing.
    pub missing: u32,
}

/// A hook of a space (webhooks, C3, C9): a run hook, whose secret is in an
/// address and stored as its SHA-256 only, or a push hook, whose secret is
/// stored sealed because an HMAC needs it. The store never sees a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceHook {
    pub id: HookId,
    pub space_id: SpaceId,
    pub kind: HookKind,
    pub label: String,
    pub created_at: Millis,
    /// Not a reference: the hook outlives the account (C4).
    pub created_by: UserId,
    /// A run hook's expiry.
    pub expires_at: Option<Millis>,
    /// A run hook's: the SHA-256 of its secret.
    pub secret_hash: Option<String>,
    /// A push hook's: the key that sealed its secret, and the sealed value,
    /// bound to this row.
    pub secret_key_id: Option<String>,
    pub secret_ciphertext: Option<Vec<u8>>,
    /// A run hook's fixed values.
    pub params: Option<serde_json::Map<String, serde_json::Value>>,
    pub variant: Option<String>,
    /// The start of the clock hour that `window_count` counts, and the
    /// calls counted in it (C6).
    pub window_hour: Millis,
    pub window_count: i64,
    pub last_called_at: Option<Millis>,
    pub last_outcome: Option<String>,
    /// Whether `hook.expiring` was recorded for it (C33).
    pub expiring_told: bool,
}

/// What the store answers to the making of a hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookMade {
    Made,
    /// The space has the most run hooks it may, or a push hook already
    /// (C18). Nothing was written.
    TooMany,
}

/// What rotating a hook writes (C22): the new secret, the creator, which
/// is the rotator when that is another person than the creator, and the
/// fixed values, which the caller checked again under that creator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRotation {
    pub created_by: UserId,
    pub secret_hash: Option<String>,
    pub secret_key_id: Option<String>,
    pub secret_ciphertext: Option<Vec<u8>>,
    pub expires_at: Option<Millis>,
}

/// What the hour's count of a run hook's calls answered (C6, Q105).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookCounted {
    /// The call was counted; `count` calls are in the hour now.
    Counted { count: i64 },
    /// The hour is at the limit. Nothing was written.
    AtLimit,
    /// The hook is gone.
    NoHook,
}

/// What the request for an early poll answered (C26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollMarked {
    /// The mark was empty and is set.
    Requested,
    /// A mark was there already; it stays as it was.
    Coalesced,
    /// The space has no source.
    NoSource,
}

/// What `delete_credentials_of_user` deleted (C21).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedCredentials {
    /// How many tokens, of every form.
    pub tokens: u64,
    /// The person's run hooks, with their rows as they were.
    pub hooks: Vec<SpaceHook>,
}

/// What the update that ends a deployment wrote besides its row.
#[derive(Clone, Debug, PartialEq)]
pub struct DeploymentEnd {
    /// The deployment as stored.
    pub deployment: Deployment,
    /// The notification rows that were dropped to make room for this end's
    /// row (C29), each with the space it was of and the cap.
    pub notify_dropped: Vec<(SpaceId, NotifyCap)>,
}

/// What the store cannot know and a notification's body needs (C13): who
/// the Hub is, and the space's name and address as the Hub made them. The
/// caller of the update that records an end gives it, together with the
/// caps; the store makes the body from the end it records, in the same
/// transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyFacts {
    /// `server.hub_host`.
    pub hub: String,
    pub space_name: String,
    /// The address the Hub made from the space's name, never an alias or a
    /// custom domain, as in mail.
    pub space_url: String,
    pub caps: NotifyCaps,
}

/// A space's notification (webhooks, C12): the address and the signing
/// secret sealed, each bound to this row and its column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceNotify {
    pub space_id: SpaceId,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: i64,
    /// Kept in the clear, to be shown.
    pub host: String,
    pub url_key_id: String,
    pub url_ciphertext: Vec<u8>,
    pub secret_key_id: String,
    pub secret_ciphertext: Vec<u8>,
    pub on: NotifyOn,
    /// Not a reference.
    pub set_by: Option<UserId>,
    /// The space's owner when the row was set; counts the owner's cap
    /// (C29).
    pub owner: Owner,
    /// Why it is suspended (C30), while it is.
    pub suspended: Option<NotifySuspended>,
    /// The space's wait: consecutive failures, when the next try is due,
    /// whether the last row was given up with no delivery since (C15,
    /// C29).
    pub failures: i64,
    pub next_attempt_at: Millis,
    pub dead: bool,
    /// Whether the receiver has answered `2xx` at least once.
    pub delivered_once: bool,
    pub last_outcome: Option<String>,
    pub last_outcome_at: Option<Millis>,
    /// Rows given up, and rows dropped to make room, since it was set.
    pub given_up: i64,
    pub dropped: i64,
    /// The clock hour for which `notify.failed` or `notify.dropped` was
    /// last recorded, and in its low bits which of the two were (see
    /// [`NotifyTold`]); written by `tell_notify` only.
    pub told_hour: Millis,
}

/// The events that are recorded once per space and clock hour (§4, §7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyTold {
    /// `notify.failed`: rows given up.
    Failed,
    /// `notify.dropped`: rows dropped to make room.
    Dropped,
}

impl NotifyTold {
    /// The bit of `space_notify.told_hour` that says the event was recorded
    /// in the hour. A clock hour is a multiple of 3,600,000, which is a
    /// multiple of 128, so the low seven bits of the column are free.
    pub const fn flag(self) -> i64 {
        match self {
            NotifyTold::Failed => 1,
            NotifyTold::Dropped => 2,
        }
    }
}

/// What `put_notify` writes beside the settings of the row it stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyWait {
    /// The receiver is the same: its wait and its counts stay.
    Keep,
    /// A new address, or a suspension lifted: the wait starts over, and the
    /// receiver is not yet proven. The counts of rows given up and dropped
    /// stay.
    Reset,
}

/// One notification waiting to be sent (C15). `id` is the delivery id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyRow {
    pub id: DeliveryId,
    pub created_at: Millis,
    pub space_id: SpaceId,
    pub event: String,
    pub payload: String,
    pub attempts: i64,
}

/// The caps of the notification outbox (C29). The Hub's own are
/// [`NotifyCaps::STANDARD`]; a test lowers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotifyCaps {
    /// Rows one space holds.
    pub space: i64,
    /// Rows a dead space holds: one whose last row was given up and that
    /// has delivered nothing since.
    pub dead_space: i64,
    /// Rows all the spaces of one owner hold together.
    pub owner: i64,
    /// Rows the Hub holds.
    pub hub: i64,
}

impl NotifyCaps {
    pub const STANDARD: NotifyCaps = NotifyCaps {
        space: 100,
        dead_space: 10,
        owner: 1_000,
        hub: 10_000,
    };
}

/// What writing an outbox row came to (C29).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotifyEnqueued {
    /// Whether the row was written: the space has a notification and it is
    /// not suspended.
    pub written: bool,
    /// The rows that were dropped to make room, oldest first, each with
    /// the space it was of and the cap that made it go.
    pub dropped: Vec<(SpaceId, NotifyCap)>,
}

/// Which spaces a look takes (C29): the two lanes of the sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyLane {
    /// The receiver answered `2xx` once and the space has no failure since.
    Proven,
    /// Every other space, one that never delivered included.
    Failing,
}

/// A space that has outbox rows and is due (C15, C16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueNotify {
    pub space_id: SpaceId,
    pub delivered_once: bool,
    pub failures: i64,
    pub next_attempt_at: Millis,
}

/// Which sealed value of a notification a re-sealing replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifySealed {
    /// The address (`url_*`).
    Address,
    /// The signing secret (`secret_*`).
    Secret,
}

// ---------------------------------------------------------------------
// Remote instances (stage 6, piece 6.1-B): the rows are defined in
// `openseat_types::remote`, which the backend crate shares.

pub use openseat_types::remote::{
    Inserted, MemberPod, RemoteChange, RemoteInstance, RemoteKind, RemoteState, RemoteSweep, Room,
};

#[cfg(test)]
mod role_tests {
    use super::*;

    const K1: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a61";

    #[test]
    fn an_unknown_role_key_is_noted_once_per_kind_and_key() {
        let key = format!("test-{}", openseat_types::id::UserId::new());
        assert!(note_unknown_role("server", &key));
        assert!(!note_unknown_role("server", &key));
        assert!(note_unknown_role("space", &key));
        assert_eq!(ServerRole::from_stored("viewer"), ServerRole::Viewer);
        for text in [
            "unknown",
            "Admin",
            " admin",
            "",
            &K1.to_uppercase(),
            "0193e9a27c417d3e9b8a4f2c1d0e5a61",
        ] {
            assert_eq!(
                ServerRole::from_stored(text),
                ServerRole::Unknown,
                "{text:?}"
            );
            assert_eq!(SpaceRole::from_stored(text), SpaceRole::Unknown, "{text:?}");
        }
        assert_eq!(ServerRole::parse("unknown"), None);
        assert_eq!(ServerRole::Unknown.key(), None);
        assert_eq!(ServerRole::Admin.key().as_deref(), Some("admin"));
        // A canonical UUID is a role an administrator made, and keeps its text.
        let custom = ServerRole::from_stored(K1);
        assert!(matches!(custom, ServerRole::Custom(_)));
        assert_eq!(custom.key().as_deref(), Some(K1));
        assert_eq!(SpaceRole::from_stored(K1).as_str(), K1);
        assert_eq!(SpaceRole::Unknown.as_str(), "unknown");
    }
}

#[cfg(test)]
mod environment_kind_tests {
    use super::EnvironmentKind;

    #[test]
    fn every_known_kind_is_in_the_list_the_listing_uses() {
        // An exhaustive match: a new variant does not compile until it is
        // placed here, and then it is looked for in `KNOWN`.
        for kind in [
            EnvironmentKind::PythonUv,
            EnvironmentKind::RRenv,
            EnvironmentKind::RustCargo,
            EnvironmentKind::PrebuiltBinary,
            EnvironmentKind::ElixirMix,
            EnvironmentKind::Unknown,
        ] {
            let known = match kind {
                EnvironmentKind::PythonUv
                | EnvironmentKind::RRenv
                | EnvironmentKind::RustCargo
                | EnvironmentKind::PrebuiltBinary
                | EnvironmentKind::ElixirMix => true,
                EnvironmentKind::Unknown => false,
            };
            assert_eq!(EnvironmentKind::KNOWN.contains(&kind), known, "{kind:?}");
            assert_eq!(kind.is_known(), known);
            assert_eq!(
                EnvironmentKind::known_words().contains(&kind.as_str().to_owned()),
                known,
                "{kind:?}"
            );
        }
    }
}

#[cfg(test)]
mod owner_tests {
    use super::*;

    #[test]
    fn only_a_user_is_an_account() {
        let (a, b) = (UserId::new(), UserId::new());
        let owner = Owner::User(a);
        assert_eq!(owner.kind(), OwnerKind::User);
        assert_eq!(owner.user(), Some(a));
        assert!(owner.is_user(a));
        assert!(!owner.is_user(b));
        // A galaxy whose id is an account's is still no account.
        let galaxy = Owner::Galaxy(GalaxyId::from_uuid(a.as_uuid()));
        assert_eq!(galaxy.kind(), OwnerKind::Galaxy);
        assert_eq!(Owner::Unknown.kind(), OwnerKind::Unknown);
        for owner in [galaxy, Owner::Unknown] {
            assert_eq!(owner.user(), None, "{owner:?}");
            assert!(!owner.is_user(a), "{owner:?}");
            assert!(!owner.is_user(b), "{owner:?}");
        }
    }

    #[test]
    fn the_versions_of_elixir_and_erlang_are_read_as_they_were_written() {
        use super::{elixir_version_text, read_elixir_version};
        for (elixir, otp) in [
            ("1.18.4", "27.3.4"),
            ("1.19.0-rc.1", "28"),
            ("main", "27.3.4.21"),
        ] {
            let text = elixir_version_text(elixir, otp);
            assert_eq!(text, format!("{elixir} (Erlang/OTP {otp})"));
            assert_eq!(read_elixir_version(&text), (elixir, Some(otp)));
        }
        assert_eq!(elixir_version_text("1.18.4", ""), "1.18.4");
        // A version stored before, and texts nobody here wrote.
        for text in [
            "1.18.4",
            "",
            "1.18.4 (Erlang/OTP )",
            " (Erlang/OTP 27)",
            "1.18.4 (Erlang/OTP 27",
            "1.18.4 (Erlang/OTP 27) (Erlang/OTP 28)",
            "1.18.4 (something else)",
        ] {
            assert_eq!(read_elixir_version(text), (text, None), "{text}");
        }
    }
}
