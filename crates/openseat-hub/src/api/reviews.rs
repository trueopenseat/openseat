//! Reviews (dashboard, piece D3a3; design `dashboard.md`, §5, DB-5).
//!
//! The dashboard's token may not change settings or secrets. It prepares a
//! review of the change instead (`POST /reviews`); the person reads it in
//! words the Hub wrote and agrees to it on a page of the Hub's own
//! ([`crate::web::review`]); the Hub then makes the changes **as the
//! person, by their session**, each as the handler of the ordinary route
//! would make it, on the condition that the space still has the revision
//! the review noted. Nothing here makes a session or a token "recently
//! signed in" (DB-5): a review reads the session and never writes it.
//!
//! The kinds of change that have words are those of the table in
//! `docs/reviews.md`: settings, secrets, access, addresses, integrations, the
//! owner's approval, the deletion of a space, and (dashboard piece D3c1) the
//! schedule of a job, set or cleared, and (dashboard piece D3c2) the Git
//! source of a space, set, cleared or no longer followed, and the space's mail
//! settings, and (webhooks piece W5a) the clearing of a space's notification,
//! and (galaxies, GX5) the members and the bounds of a galaxy and a space that
//! gets another owner.
//! Every other change has no words and so no review: the token gets
//! `auth.review_required` as before.

mod galaxies;
mod volumes;

use super::route_table::{check::refuse_turned_off, row_for};
use super::{ApiResult, Caller, Ctx, HostTransport, IfMatch, Json, created, invalid, ok};
use crate::safeguards::Asked;
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::Principal;
use openseat_auth::access as rules;
use openseat_auth::admin::UserChange;
use openseat_auth::proof::ReviewProof;
use openseat_store::model::Review as Row;
use openseat_store::model::{RoleRow, ServerRole as StoredRole};
use openseat_store::repo::{
    AccessRepo, BackendRepo, DeploymentRepo, GalaxyRepo, GroupRepo, IntegrationRepo, NotifyRepo,
    ReviewRepo, RoleRepo, SessionRepo, SpaceRepo, UserRepo,
};
use openseat_types::api::PrincipalKind;
use openseat_types::api::Timestamp;
use openseat_types::api::access::{AccessRule, PrincipalRef, PutAccess};
use openseat_types::api::addresses::{AddAddress, AddressKind};
use openseat_types::api::backends::BackendState;
use openseat_types::api::galaxies::{OwnerlessGalaxies, PutBounds, PutMount};
use openseat_types::api::hub_socket::{Approve, Attach, AttachedAs, StateChange};
use openseat_types::api::integrations::{
    CreateIntegration, IntegrationKind, Sensitive, Template, UpdateIntegration,
};
use openseat_types::api::mail::SetMailSettings;
use openseat_types::api::reviews::{
    MAX_CHANGES, MAX_WAITING, ObjectKind, PrepareReview, REVIEW_SECS, Review, ReviewChange,
    ReviewObject, ReviewState, Strength, is_simple_return,
};
use openseat_types::api::roles::{CreateRole, MAX_LISTED_TOKENS, UpdateRole};
use openseat_types::api::schedules::SetSchedule;
use openseat_types::api::secrets::PutSecret;
use openseat_types::api::sources::SetSource;
use openseat_types::api::spaces::UpdateSpace;
use openseat_types::api::{self as types, Route};
use openseat_types::id::{ChangeId, SpaceName};
use openseat_types::permissions::{CATALOGUE, Perm, RoleKind};
use openseat_types::project::Visibility;
use openseat_types::schedule::Missed;
use openseat_types::settings::{
    SettingsFor, SpaceSettings, check_schedule, check_schedule_budget_over,
};
use openseat_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The page of a review, on the Hub's own host.
pub fn page_path(id: &str) -> String {
    format!("/auth/review/{id}")
}

/// What the Hub keeps of one change: what it needs to words it again and to
/// make it. A secret's value is sealed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stored {
    Settings {
        #[serde(default)]
        settings: Option<SpaceSettings>,
        #[serde(default)]
        unset: Vec<String>,
        /// Each setting that changes, from what the space held.
        shown: Vec<Shown>,
        /// The space's access to its own state, switched in the same
        /// update (strong); the value it has now is `self_access_was`.
        #[serde(default)]
        self_access: Option<bool>,
        #[serde(default)]
        self_access_was: bool,
    },
    /// The space's access: who may open it, and the whole rule list, made
    /// on the revision the review noted. `shown` is what changes.
    Access {
        visibility: Visibility,
        rules: Vec<AccessRule>,
        /// Whose rule as a member of the galaxy ends.
        #[serde(default)]
        end_bound: Vec<PrincipalRef>,
        shown: Vec<String>,
        /// The id each principal the review names stood for when it was
        /// prepared: a name that stands for another id at the agreement
        /// refuses the review (DB-30 (3)).
        #[serde(default)]
        noted: Vec<Noted>,
    },
    AddressAdd {
        value: String,
        domain: bool,
    },
    AddressRemove {
        value: String,
    },
    AddressPrimary {
        value: String,
    },
    IntegrationAttach {
        integration: String,
        attached_as: AttachedAs,
        state: Option<String>,
        /// The integration's id and kind when the review was prepared.
        #[serde(default)]
        noted: Option<NotedIntegration>,
        /// For an attachment as the owner's, what changed in the space's
        /// state since the owner last approved it (DB-30 (2)).
        #[serde(default)]
        changed: Vec<StateChange>,
    },
    IntegrationDetach {
        integration: String,
        #[serde(default)]
        noted: Option<NotedIntegration>,
    },
    OwnerApprove {
        state: String,
        /// What changed in the space's state since the owner last
        /// approved it, as the Hub worked it out when the review was
        /// prepared.
        #[serde(default)]
        changed: Vec<StateChange>,
    },
    DeleteSpace,
    /// An earlier version made the active one again: the version asked for
    /// by number, its id and the number of the version that serves now (and
    /// its id), as noted when the review was prepared.
    Rollback {
        version: u32,
        version_id: String,
        #[serde(default)]
        was: Option<u32>,
        #[serde(default)]
        was_id: Option<String>,
        keep_settings: bool,
        /// The settings that change when the version's own come back
        /// (none when the space keeps its own), old to new. The schedule
        /// is not among them: it has its own words.
        #[serde(default)]
        shown: Vec<Shown>,
        /// What the schedule becomes, when the version's settings come back
        /// and it differs.
        #[serde(default)]
        schedule: Option<ScheduleMove>,
        /// The kind of the space.
        #[serde(default)]
        space: RollbackSpace,
        /// A document of that version has no kept output: it is rendered
        /// first, as a deployment would.
        #[serde(default)]
        renders: bool,
        /// The space follows its Git source now: following stops.
        #[serde(default)]
        following: bool,
        /// The names of the settings that come back and that the owner's
        /// approval covers (never values), and whether the rollback is the
        /// owner's own (S2B-13).
        #[serde(default)]
        approval: Vec<String>,
        #[serde(default)]
        by_owner: bool,
    },
    SecretSet {
        name: String,
        sealed: String,
        force: bool,
        /// Whether the space has a secret of this name now.
        replaces: bool,
    },
    SecretDelete {
        name: String,
        force: bool,
        exists: bool,
    },
    /// The space's schedule set, as the schedule route takes it: what was
    /// asked, and what it comes to (the canonical fields and zone) beside
    /// what the space has now.
    ScheduleSet {
        schedule: String,
        #[serde(default)]
        timezone: Option<String>,
        #[serde(default)]
        missed: Option<Missed>,
        now: ScheduleFacts,
        #[serde(default)]
        was: Option<ScheduleFacts>,
    },
    /// The space's schedule cleared; `was` is what it has now.
    ScheduleClear {
        was: ScheduleFacts,
    },
    /// The space's Git source set as the source route takes it; `was` is
    /// what it has now (`None`: no source). The integration is noted by
    /// id, as an attachment's is.
    SourceSet {
        integration: String,
        repository: String,
        git_ref: String,
        path: String,
        follow: bool,
        #[serde(default)]
        noted: Option<NotedIntegration>,
        #[serde(default)]
        was: Option<SourceFacts>,
    },
    /// The space's Git source removed; `was` is what it has now.
    SourceClear {
        was: SourceFacts,
    },
    /// Following of the space's Git source turned off; `was` is the source
    /// it has now, which is followed.
    SourceUnfollow {
        was: SourceFacts,
    },
    /// What the Rust builds of the space keep for later ones cleared.
    CacheClear {},
    /// The space's mail settings set: both lists as they would be stored,
    /// beside the lists it has now and the revision of those, which the
    /// route is given as its `If-Match`.
    MailSet {
        on_success: Vec<String>,
        on_failure: Vec<String>,
        was_success: Vec<String>,
        was_failure: Vec<String>,
        revision: i64,
    },
    /// The space's notification cleared: the space and the host it posts to
    /// (never the address), beside the notification's revision, which the
    /// agreement checks is still the one shown.
    NotifyClear {
        space: String,
        host: String,
        revision: i64,
        /// When the notification was set: a revision starts again at 1 when
        /// one is set after a clear, so it is the pair that names it.
        created_at: i64,
    },
    /// An account created. Its one-time password is made when the review is
    /// agreed to and shown once; nothing of it is kept.
    UserCreate {
        name: String,
        #[serde(default)]
        email: Option<String>,
        /// The role by its name, and the key the name stood for when the
        /// review was prepared. A review of an older release has no key: it
        /// is then not compared.
        role: String,
        #[serde(default)]
        role_key: String,
        /// The revision of that role: a role that was changed may hold more
        /// than the person knew. A review of an older release has none.
        #[serde(default)]
        role_revision: Option<i64>,
    },
    /// An account's role changed; the account is noted by id and revision.
    UserRole {
        name: String,
        id: String,
        revision: i64,
        was: String,
        role: String,
        #[serde(default)]
        role_key: String,
        #[serde(default)]
        role_revision: Option<i64>,
    },
    UserDisable {
        name: String,
        id: String,
        revision: i64,
    },
    UserEnable {
        name: String,
        id: String,
        revision: i64,
    },
    UserResetPassword {
        name: String,
        id: String,
        revision: i64,
    },
    GroupCreate {
        name: String,
        members: Vec<Who>,
    },
    /// A group's members: the list as it comes to be, beside the list it
    /// has now, and the group's id and revision. Members are noted by id.
    GroupMembers {
        name: String,
        id: String,
        revision: i64,
        was: Vec<Who>,
        members: Vec<Who>,
    },
    GroupDelete {
        name: String,
        id: String,
        revision: i64,
        members: Vec<Who>,
    },
    /// An integration registered: everything of the request but the client
    /// secret, which is sealed (and never shown).
    IntegrationCreate {
        facts: IntegrationFacts,
        sealed: String,
    },
    /// An integration changed, on the id and revision it had. Of the client
    /// secret only whether it is replaced is kept, with the new value sealed.
    IntegrationUpdate {
        name: String,
        id: String,
        revision: i64,
        /// The display name it has and the one it gets.
        #[serde(default)]
        display_name: Option<(String, String)>,
        #[serde(default)]
        sealed: Option<String>,
        /// The scopes it has and those it gets.
        #[serde(default)]
        scopes: Option<(Vec<String>, Vec<String>)>,
        /// How many users are connected now.
        connections: u64,
    },
    IntegrationDelete {
        name: String,
        id: String,
        revision: i64,
        template: Template,
        integration_kind: IntegrationKind,
        connections: u64,
        /// The names of the spaces attached to it or with a Git source
        /// through it, as noted: all of them, for the comparison.
        #[serde(default)]
        spaces: Vec<String>,
        /// Those of them that the person cannot open: the page counts them
        /// and does not name them.
        #[serde(default)]
        unnamed: Vec<String>,
    },
    /// A backend's state set, on the revision of its record; the number of
    /// spaces it has and of instances it runs are those of the preparation.
    BackendState {
        name: String,
        revision: i64,
        was: BackendState,
        state: BackendState,
        default: bool,
        configured: bool,
        spaces: u64,
        instances: u32,
    },
    /// A node drained (DB-38), on the member the review noted: its id, and
    /// how many other members were active and how many instances it
    /// published then.
    NodeDrain {
        name: String,
        id: String,
        #[serde(default)]
        deadline: Option<openseat_types::units::Duration>,
        others_active: u64,
        #[serde(default)]
        instances: Option<u32>,
    },
    /// A role made, as it would be: its permissions sorted, its reach said.
    RoleCreate {
        role: CreateRole,
        /// The space roles it names.
        #[serde(default)]
        names: Vec<NotedRole>,
    },
    /// A role changed, on the key and the revision it had: what was asked,
    /// beside the role as it is and as it comes to be, and whom it reaches.
    RoleUpdate {
        role_kind: RoleKind,
        key: String,
        revision: i64,
        update: UpdateRole,
        was: Shape,
        becomes: Shape,
        reaches: Reach,
        /// The space roles the changed role names.
        #[serde(default)]
        names: Vec<NotedRole>,
    },
    /// A role deleted, on the key and the revision it had, with the role
    /// that takes its place and what held it.
    RoleDelete {
        role_kind: RoleKind,
        name: String,
        key: String,
        revision: i64,
        #[serde(default)]
        replacement: Option<NotedRole>,
        reaches: Reach,
        /// The role as it is, beside the one that takes its place: what its
        /// holders gain and lose.
        #[serde(default)]
        change: Option<(Shape, Shape)>,
    },
    /// A group's server role set or taken away, on the group's id and
    /// revision.
    GroupRole {
        name: String,
        id: String,
        revision: i64,
        #[serde(default)]
        was: Option<String>,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        role_key: Option<String>,
        #[serde(default)]
        role_revision: Option<i64>,
        members: u64,
        /// The ids of the members, sorted: a sign-in at a provider changes
        /// them, and the group's revision does not move.
        #[serde(default)]
        member_ids: Option<Vec<String>>,
    },
    /// A member of a galaxy with the role it gets, or taken out without one.
    GalaxyMember {
        /// The galaxy, by name and id.
        galaxy: Who,
        principal_kind: PrincipalKind,
        principal: Who,
        /// The revision of the member, 0 for who is none.
        revision: i64,
        /// The galaxy role it has and the one it gets.
        #[serde(default)]
        was: Option<NotedRole>,
        #[serde(default)]
        role: Option<NotedRole>,
        /// The space roles those give.
        #[serde(default)]
        names: Vec<NotedRole>,
        /// For a group, the ids of its members, as for its server role.
        #[serde(default)]
        member_ids: Option<Vec<String>>,
        /// The rules that count for it as a member alone, and so end or
        /// start with this.
        #[serde(default)]
        bound: Vec<galaxies::BoundRule>,
        shown: Vec<String>,
    },
    /// The bounds of a galaxy, on its id and revision.
    GalaxyBounds {
        galaxy: Who,
        revision: i64,
        bounds: PutBounds,
        shown: Vec<String>,
    },
    /// The space of the review gets another owner, or is offered to one. The
    /// galaxy is the one it goes into or leaves.
    SpaceMove {
        to: galaxies::Destination,
        galaxy: Who,
        shown: Vec<String>,
    },
    /// A volume of a galaxy, which is there unless it is to be made.
    Volume {
        galaxy: Who,
        act: volumes::Act,
        #[serde(default)]
        of: Option<volumes::Of>,
        shown: Vec<String>,
    },
    /// The space of the review mounts a volume, or no longer does.
    VolumeMount {
        galaxy: Who,
        of: volumes::Of,
        #[serde(default)]
        mount: Option<PutMount>,
        shown: Vec<String>,
    },
}

/// A role a change gives or names, as the review noted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotedRole {
    pub name: String,
    pub key: String,
    /// `None` is not compared.
    #[serde(default)]
    pub revision: Option<i64>,
}

impl NotedRole {
    fn of(row: &RoleRow) -> Self {
        Self {
            name: row.name.clone(),
            key: row.key.clone(),
            revision: Some(row.revision),
        }
    }

    /// The stored role, where it is still the one noted.
    fn found(&self, row: Option<RoleRow>) -> Option<RoleRow> {
        row.filter(|row| {
            row.key == self.key && self.revision.is_none_or(|noted| noted == row.revision)
        })
    }
}

/// Whom a role reaches, as the review noted it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reach {
    pub users: u64,
    pub groups: u64,
    pub rules: u64,
    pub spaces: u64,
    /// How many tokens follow it, and at most a hundred of them.
    pub tokens: u64,
    pub followers: Vec<Follower>,
    /// For the space role `viewer`: the spaces open to all users or to
    /// everyone, which give it to whoever opens them (AC-13).
    #[serde(default)]
    pub open_spaces: Option<u64>,
    /// The server roles that name a space role as their reach or as what
    /// they give in every space, by name and key.
    #[serde(default)]
    pub named_by: Vec<(String, String)>,
    /// The members of galaxies that hold a galaxy role, and in how many
    /// galaxies.
    #[serde(default)]
    pub members: u64,
    #[serde(default)]
    pub galaxies: u64,
    /// The galaxy roles that give a space role in every space of the
    /// galaxy, by name and key.
    #[serde(default)]
    pub given_by: Vec<(String, String)>,
}

/// A token that follows a role: its id, for the comparison, and what the
/// words say of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Follower {
    pub id: String,
    pub label: String,
    pub user: String,
}

impl Reach {
    /// Whether the same accounts, groups and rules are counted, the same
    /// tokens follow and the same roles name it. A label or a name is only
    /// words.
    fn same_as(&self, other: &Reach) -> bool {
        let ids = |r: &Reach| -> Vec<String> { r.followers.iter().map(|f| f.id.clone()).collect() };
        let keys = |of: &[(String, String)]| -> std::collections::BTreeSet<String> {
            of.iter().map(|(_, k)| k.clone()).collect()
        };
        (
            self.users,
            self.groups,
            self.rules,
            self.spaces,
            self.tokens,
        ) == (
            other.users,
            other.groups,
            other.rules,
            other.spaces,
            other.tokens,
        ) && ids(self) == ids(other)
            && (self.members, self.galaxies) == (other.members, other.galaxies)
            && keys(&self.named_by) == keys(&other.named_by)
            && keys(&self.given_by) == keys(&other.given_by)
    }
}

/// A role's shape in words: names, not keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shape {
    pub name: String,
    pub description: String,
    pub permissions: Vec<String>,
    #[serde(default)]
    pub reach: Option<String>,
    #[serde(default)]
    pub every_space: Option<String>,
    #[serde(default)]
    pub space_role: Option<String>,
}

impl Shape {
    /// The role with the names its keys stand for now.
    fn of(app: &App, row: &RoleRow) -> Result<Shape, Error> {
        let roles = app.auth.roles()?;
        let name_of = |key: &String| match roles.space(key) {
            Some(entry) => entry.name.clone(),
            None => key.clone(),
        };
        Ok(Shape {
            name: row.name.clone(),
            description: row.description.clone(),
            permissions: row
                .permissions
                .set(row.kind)
                .names()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            reach: row.reach.as_ref().map(name_of),
            every_space: row.every_space.as_ref().map(name_of),
            space_role: row.space_role.as_ref().map(name_of),
        })
    }
}

/// What a review of a new integration shows of it: all of the request but
/// the client secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationFacts {
    pub name: String,
    pub display_name: Option<String>,
    pub template: Template,
    pub integration_kind: IntegrationKind,
    pub base_url: Option<String>,
    pub authorize_url: Option<String>,
    pub token_url: Option<String>,
    pub userinfo_url: Option<String>,
    pub revoke_url: Option<String>,
    pub account_id_field: Option<String>,
    pub account_name_field: Option<String>,
    pub client_id: String,
    pub scopes: Vec<String>,
}

impl IntegrationFacts {
    fn of(body: &CreateIntegration) -> Self {
        Self {
            name: body.name.clone(),
            display_name: body.display_name.clone(),
            template: body.template,
            integration_kind: body.kind,
            base_url: body.base_url.clone(),
            authorize_url: body.authorize_url.clone(),
            token_url: body.token_url.clone(),
            userinfo_url: body.userinfo_url.clone(),
            revoke_url: body.revoke_url.clone(),
            account_id_field: body.account_id_field.clone(),
            account_name_field: body.account_name_field.clone(),
            client_id: body.client_id.clone(),
            scopes: body.scopes.clone(),
        }
    }

    /// The request, with the client secret given.
    fn with_secret(&self, secret: &str) -> CreateIntegration {
        CreateIntegration {
            name: self.name.clone(),
            display_name: self.display_name.clone(),
            template: self.template,
            kind: self.integration_kind,
            base_url: self.base_url.clone(),
            authorize_url: self.authorize_url.clone(),
            token_url: self.token_url.clone(),
            userinfo_url: self.userinfo_url.clone(),
            revoke_url: self.revoke_url.clone(),
            account_id_field: self.account_id_field.clone(),
            account_name_field: self.account_name_field.clone(),
            client_id: self.client_id.clone(),
            client_secret: Sensitive::new(secret),
            scopes: self.scopes.clone(),
        }
    }
}

/// An account as a review names it: by name and by the id it had when the
/// review was prepared (an account made again under the name is another).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Who {
    pub name: String,
    pub id: String,
}

impl Who {
    #[cfg(test)]
    fn of(name: &str) -> Self {
        Who {
            name: name.to_owned(),
            id: format!("id-{name}"),
        }
    }

    fn text(&self) -> String {
        format!("{} (id {})", visible(&self.name), visible(&self.id))
    }
}

fn who_list(list: &[Who]) -> String {
    list.iter().map(Who::text).collect::<Vec<_>>().join(", ")
}

impl Stored {
    /// Whether it accepts an offer of a space: the person may not open the
    /// space yet.
    pub fn accepts_an_offer(&self) -> bool {
        let to = match self {
            Stored::SpaceMove { to, .. } => to,
            _ => return false,
        };
        matches!(to, galaxies::Destination::Me { .. })
    }

    /// The account, group, role or other object an administration change is
    /// of, by kind and name; `None` for a change of a space.
    pub fn object(&self) -> Option<ReviewObject> {
        let (kind, name) = match self {
            Stored::UserCreate { name, .. }
            | Stored::UserRole { name, .. }
            | Stored::UserDisable { name, .. }
            | Stored::UserEnable { name, .. }
            | Stored::UserResetPassword { name, .. } => (ObjectKind::User, name),
            Stored::GroupCreate { name, .. }
            | Stored::GroupMembers { name, .. }
            | Stored::GroupDelete { name, .. }
            | Stored::GroupRole { name, .. } => (ObjectKind::Group, name),
            Stored::RoleCreate { role, .. } => (ObjectKind::Role, &role.name),
            // The name the role has when the review is prepared, also where
            // the change renames it.
            Stored::RoleUpdate { was, .. } => (ObjectKind::Role, &was.name),
            Stored::RoleDelete { name, .. } => (ObjectKind::Role, name),
            Stored::IntegrationCreate { facts, .. } => (ObjectKind::Integration, &facts.name),
            Stored::IntegrationUpdate { name, .. } | Stored::IntegrationDelete { name, .. } => {
                (ObjectKind::Integration, name)
            }
            Stored::BackendState { name, .. } => (ObjectKind::Backend, name),
            Stored::NodeDrain { name, .. } => (ObjectKind::Node, name),
            Stored::GalaxyMember { galaxy, .. } | Stored::GalaxyBounds { galaxy, .. } => {
                (ObjectKind::Galaxy, &galaxy.name)
            }
            Stored::Volume {
                act: volumes::Act::Create(new),
                ..
            } => {
                return Some(ReviewObject {
                    kind: ObjectKind::Volume,
                    name: new.name.to_string(),
                });
            }
            Stored::Volume { of: Some(of), .. } => (ObjectKind::Volume, &of.volume.name),
            _ => return None,
        };
        Some(ReviewObject {
            kind,
            name: name.clone(),
        })
    }
}

/// A Git source as the Hub shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFacts {
    pub integration: String,
    pub repository: String,
    pub git_ref: String,
    pub path: String,
    pub follow: bool,
}

/// The source the space has, as the Hub shows it.
async fn source_facts(
    app: &App,
    space: &openseat_store::model::Space,
) -> Result<Option<SourceFacts>, super::ApiError> {
    let Some(source) = app.store.source(space.id).await? else {
        return Ok(None);
    };
    let integration = app
        .store
        .integration(source.integration_id)
        .await?
        .map(|i| i.name)
        .unwrap_or_default();
    Ok(Some(SourceFacts {
        integration,
        repository: source.repository,
        git_ref: source.git_ref,
        path: source.path,
        follow: source.follow,
    }))
}

/// A schedule as the Hub shows it: the fields and the zone in their
/// canonical form, and what happens to firings that were missed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleFacts {
    pub schedule: String,
    pub timezone: String,
    pub missed: Missed,
}

/// The schedule the settings' job holds, if it holds one.
fn schedule_facts(
    job: &openseat_types::settings::JobSettings,
) -> Result<Option<ScheduleFacts>, Error> {
    Ok(job.parsed_schedule()?.map(|schedule| ScheduleFacts {
        schedule: schedule.fields().to_owned(),
        timezone: schedule.zone_name().to_owned(),
        missed: job.missed.unwrap_or_default(),
    }))
}

/// The schedule a rollback changes: the one the space has now and the one the
/// version's settings hold, either of them none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleMove {
    pub was: Option<ScheduleFacts>,
    pub new: Option<ScheduleFacts>,
}

/// What a rollback does to a space, by its kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackSpace {
    /// A service: its instances are replaced.
    #[default]
    Service,
    /// A job: it runs the version's code from now on.
    Job,
    /// A document: a job that renders its page when it is deployed.
    Document,
}

/// A user or group a review names, with the id the name stood for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Noted {
    pub kind: PrincipalKind,
    pub name: String,
    pub id: String,
}

/// An integration a review names, with its id and kind.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NotedIntegration {
    pub id: String,
    pub kind: String,
}

/// One setting that changes: its key, and its old and new values as text
/// that shows odd characters.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Shown {
    pub key: String,
    pub old: String,
    pub new: String,
}

/// The longest value shown whole.
const SHOWN_MAX: usize = 200;

/// `text` with every character that is not plain printable ASCII written
/// out (`\u{202e}`), so that nothing can hide in a name or a value; long
/// text is cut, with its length.
pub fn visible(text: &str) -> String {
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if i >= SHOWN_MAX {
            out.push_str(&format!("… ({} characters)", text.chars().count()));
            return out;
        }
        if c == '\\' {
            out.push_str("\\\\");
        } else if c.is_ascii_graphic() || c == ' ' {
            out.push(c);
        } else {
            out.push_str(&format!("\\u{{{:04x}}}", c as u32));
        }
    }
    out
}

/// The error of a handler. Its detail says what was made all the same. It can
/// also hold notes of the host and names that the person may not see: filter
/// it before it is shown or logged.
fn error_of(error: super::ApiError) -> Error {
    let body = *error.0;
    let mut error = Error::new(body.code, body.message);
    error.detail = body.detail;
    error
}

fn bad(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::RequestInvalid, message)
}

/// What a handler answers a review where a name stands for another object than
/// the noted one, or the object is another than was shown. The review says
/// which.
pub(super) fn another_object() -> Error {
    Error::new(
        ErrorCode::ReviewObjectChanged,
        "a name of this review stands for another object than it did",
    )
}

fn review_required(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::AuthReviewRequired, message)
}

/// How strong the review of a setting is (design §5): the first strength
/// for what gives no lasting access, runs no code of someone's choosing and
/// reaches nothing beyond the Hub; the strong kind for the launch command,
/// its environment, the network, the identity the space is given and what
/// it passes on. Every other key is refused, by name: a schedule has its own
/// route, and a variant's settings have no words.
pub fn key_strength(key: &str) -> Result<Strength, Error> {
    if key.starts_with("capacity.")
        || key.starts_with("retention.")
        || matches!(
            key,
            "session.session_idle_timeout"
                | "session.session_confirm_timeout"
                | "session.max_sessions_per_user"
                | "resources.cpu"
                | "resources.memory"
                | "resources.pids"
                | "job.run_timeout"
                | "job.concurrency"
                | "job.retries"
        )
    {
        return Ok(Strength::Confirm);
    }
    if key.starts_with("launch.env.")
        || matches!(
            key,
            "launch.command"
                | "resources.network"
                | "session.identity"
                | "session.pass_authorization"
                | "compat.connect_identity"
        )
    {
        return Ok(Strength::Strong);
    }
    Err(review_required(format!(
        "The Hub has no review for a change of `{}`; make it with the `openseat` client or on \
         the Hub's own pages.",
        visible(key)
    )))
}

fn flatten(prefix: &str, value: &serde_json::Value, out: &mut BTreeMap<String, serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten(&path, inner, out);
            }
        }
        other => {
            out.insert(prefix.to_owned(), other.clone());
        }
    }
}

fn leaves(settings: &SpaceSettings) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    let value = serde_json::to_value(settings).unwrap_or_default();
    flatten("", &value, &mut out);
    out
}

fn shown_value(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => "the default".to_owned(),
        Some(serde_json::Value::String(text)) => visible(text),
        Some(other) => visible(&other.to_string()),
    }
}

/// One setting that changes, with the values as the space holds them.
struct Diff {
    key: String,
    old: Option<serde_json::Value>,
    new: Option<serde_json::Value>,
}

fn is_unset(value: Option<&serde_json::Value>) -> bool {
    matches!(value, None | Some(serde_json::Value::Null))
}

/// The settings that change when `update` is applied, if every one is of
/// the first strength; otherwise the refusal.
fn settings_diff(current: &SpaceSettings, update: &UpdateSpace) -> Result<Vec<Diff>, Error> {
    let next = update.apply(current)?;
    let (before, after) = (leaves(current), leaves(&next));
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut changes = Vec::new();
    for key in keys {
        let (old, new) = (before.get(key), after.get(key));
        if (is_unset(old) && is_unset(new)) || old == new {
            continue;
        }
        key_strength(key)?;
        changes.push(Diff {
            key: key.clone(),
            old: old.cloned(),
            new: new.cloned(),
        });
    }
    if changes.is_empty() {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            "The settings in this change are those the space has.",
        ));
    }
    Ok(changes)
}

/// What the settings a version was deployed with change in the space when they
/// replace its own: every key that differs, old to new, and the schedule when
/// it differs (a job only).
fn rollback_settings(
    space: &openseat_store::model::Space,
    target: &openseat_store::model::Version,
) -> Result<(Vec<Shown>, Option<ScheduleMove>), Error> {
    const SCHEDULE_KEYS: [&str; 3] = ["job.schedule", "job.timezone", "job.missed"];
    let (before, after) = (leaves(&space.settings), leaves(&target.settings));
    let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut shown = Vec::new();
    for key in keys {
        let (old, new) = (before.get(key), after.get(key));
        if SCHEDULE_KEYS.contains(&key.as_str()) || (is_unset(old) && is_unset(new)) || old == new {
            continue;
        }
        shown.push(Shown {
            key: key.clone(),
            old: shown_value(old),
            new: shown_value(new),
        });
    }
    let schedule = if space.kind == openseat_store::model::SpaceKind::Job {
        let (was, new) = (
            schedule_facts(&space.settings.job)?,
            schedule_facts(&target.settings.job)?,
        );
        (was != new).then_some(ScheduleMove { was, new })
    } else {
        None
    };
    Ok((shown, schedule))
}

fn put_path(tree: &mut serde_json::Value, key: &str, value: serde_json::Value) {
    let mut node = tree;
    let parts: Vec<&str> = key.split('.').collect();
    for (i, part) in parts.iter().enumerate() {
        let serde_json::Value::Object(map) = node else {
            return;
        };
        if i + 1 == parts.len() {
            map.insert((*part).to_owned(), value);
            return;
        }
        node = map
            .entry((*part).to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    }
}

/// What the settings changes of one review do, as one change: only the
/// keys that change, with their new values, and every one of them shown
/// (DB-26 (1)). A key the review does not show is not in what is stored,
/// so it cannot put a value back over another person's change. Two changes
/// of one key are refused (DB-26 (4)).
fn settings_stored(current: &SpaceSettings, updates: &[UpdateSpace]) -> Result<Stored, Error> {
    let mut diffs: Vec<Diff> = Vec::new();
    for update in updates {
        for diff in settings_diff(current, update)? {
            if diffs.iter().any(|seen| seen.key == diff.key) {
                return Err(bad(format!(
                    "two changes of this review name `{}`; a review changes a setting once",
                    visible(&diff.key)
                )));
            }
            diffs.push(diff);
        }
    }
    let mut tree = serde_json::Value::Object(serde_json::Map::new());
    let mut unset = Vec::new();
    for diff in &diffs {
        match &diff.new {
            Some(value) if !value.is_null() => put_path(&mut tree, &diff.key, value.clone()),
            _ => unset.push(diff.key.clone()),
        }
    }
    let settings = match &tree {
        serde_json::Value::Object(map) if map.is_empty() => None,
        _ => Some(serde_json::from_value::<SpaceSettings>(tree).map_err(|_| {
            bad("these settings cannot be shown exactly, so there is no review of them")
        })?),
    };
    let update = UpdateSpace {
        settings,
        unset,
        ..UpdateSpace::default()
    };
    // What is stored does what is shown, and nothing else.
    let again = settings_diff(current, &update)?;
    let flat = |list: &[Diff]| -> BTreeMap<String, Option<serde_json::Value>> {
        list.iter()
            .map(|d| (d.key.clone(), d.new.clone().filter(|v| !v.is_null())))
            .collect()
    };
    if flat(&again) != flat(&diffs) {
        return Err(bad(
            "these settings cannot be shown exactly, so there is no review of them",
        ));
    }
    Ok(Stored::Settings {
        settings: update.settings,
        unset: update.unset,
        self_access: None,
        self_access_was: false,
        shown: diffs
            .iter()
            .map(|d| Shown {
                key: d.key.clone(),
                old: shown_value(d.old.as_ref()),
                new: shown_value(d.new.as_ref()),
            })
            .collect(),
    })
}

/// A thing of one kind (`secret`, `address`, `integration`) is named once in
/// a review (DB-26 (4)).
fn refuse_twice(named: &mut Vec<String>, what: &str, name: &str) -> Result<(), Error> {
    let key = format!("{what} {name}");
    if named.contains(&key) {
        return Err(bad(format!(
            "two changes of this review name the {what} `{}`; a review changes a {what} once",
            visible(name)
        )));
    }
    named.push(key);
    Ok(())
}

fn check_secret_name(name: &str) -> Result<(), Error> {
    let mut chars = name.chars();
    let ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 200;
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::SettingsInvalid,
            "a secret's name is letters, digits and underscores, and does not begin with a digit",
        ))
    }
}

/// The strength of a review: the strongest of its changes.
pub fn strength_of(stored: &[Stored]) -> Strength {
    stored
        .iter()
        .map(|change| match change {
            Stored::Settings {
                shown, self_access, ..
            } => {
                if self_access.is_some()
                    || shown
                        .iter()
                        .any(|s| key_strength(&s.key) != Ok(Strength::Confirm))
                {
                    Strength::Strong
                } else {
                    Strength::Confirm
                }
            }
            // A secret reaches the instance as an environment variable: to
            // add or replace one is as strong as `launch.env` (DB-30 (1)).
            Stored::SecretSet { .. } => Strength::Strong,
            Stored::SecretDelete { .. } => Strength::Confirm,
            // A rollback runs code the space has already run (a kept
            // version): the first strength (design §7, "Versions"), unless
            // the settings that come back with it are strong.
            // `launch.env`, the command or the network among the settings that
            // come back is as strong as setting it (DB-30 (1)).
            Stored::Rollback { shown, .. } => {
                if shown
                    .iter()
                    .any(|s| key_strength(&s.key) != Ok(Strength::Confirm))
                {
                    Strength::Strong
                } else {
                    Strength::Confirm
                }
            }
            // A schedule starts runs of the code the space already has, at
            // times: the first strength (design §5).
            Stored::ScheduleSet { .. } | Stored::ScheduleClear { .. } => Strength::Confirm,
            // Setting a source chooses the code that later deployments run
            // (stage 2b's list, design §5): strong. Removing a source, or
            // turning following off, gives no access, runs no code and
            // reaches nothing: the first strength. Mail lists are at
            // Confirm in the design's table.
            Stored::SourceSet { .. } => Strength::Strong,
            Stored::SourceClear { .. }
            | Stored::SourceUnfollow { .. }
            | Stored::CacheClear {}
            | Stored::MailSet { .. }
            | Stored::NotifyClear { .. } => Strength::Confirm,
            // Every change of an account, a group or a role is strong (design
            // §5, C7): it decides who may do what on the Hub.
            _ => Strength::Strong,
        })
        .max()
        .unwrap_or(Strength::Confirm)
}

fn role_text(rule: &AccessRule, noted: &[Noted]) -> String {
    let id = noted
        .iter()
        .find(|n| n.kind == rule.principal_kind && n.name == rule.principal)
        .map(|n| format!(" (id {})", n.id))
        .unwrap_or_default();
    format!(
        "{} {}{id} as {}",
        match rule.principal_kind {
            PrincipalKind::User => "the user",
            PrincipalKind::Group => "the group",
        },
        visible(&rule.principal),
        rule.role
    )
}

fn wider(visibility: Visibility) -> u8 {
    match visibility {
        Visibility::Private => 0,
        Visibility::AllUsers => 1,
        Visibility::Public => 2,
    }
}

fn visibility_text(visibility: Visibility) -> String {
    serde_json::to_value(visibility)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The id a user or group name stands for now.
async fn principal_id(
    app: &App,
    kind: PrincipalKind,
    name: &str,
) -> Result<Option<String>, super::ApiError> {
    Ok(match kind {
        PrincipalKind::User => app
            .store
            .user_by_name(name)
            .await?
            .map(|u| u.id.to_string()),
        PrincipalKind::Group => app
            .store
            .group_by_name(name)
            .await?
            .map(|g| g.id.to_string()),
    })
}

/// The user or group of a rule, by the id a review noted.
fn rule_principal(kind: PrincipalKind, id: &str) -> Option<openseat_store::model::Principal> {
    use openseat_store::model::Principal as Of;
    match kind {
        PrincipalKind::User => id.parse().ok().map(Of::User),
        PrincipalKind::Group => id.parse().ok().map(Of::Group),
    }
}

/// The access change as words, from the access the space has: what the
/// review shows is what it makes (DB-26 (1)).
async fn access_stored(
    app: &App,
    caller: &Caller,
    space: &openseat_store::model::Space,
    rules: Vec<openseat_store::model::AccessRule>,
    visibility: Visibility,
    target: &[AccessRule],
    end_bound: &[PrincipalRef],
) -> Result<Stored, super::ApiError> {
    let mut roles = Vec::with_capacity(target.len());
    for rule in target {
        roles.push(super::access::space_named(app, &rule.role)?);
    }
    let current = super::access::access_out(app, space, rules).await?;
    for (i, rule) in target.iter().enumerate() {
        if target[..i].iter().any(|seen| {
            seen.principal_kind == rule.principal_kind && seen.principal == rule.principal
        }) {
            return Err(bad(format!(
                "two rules of this review name {}; a principal has one rule",
                visible(&rule.principal)
            ))
            .into());
        }
    }
    // Each principal the review names or removes, by the id its name
    // stands for now (DB-30 (3)).
    let mut noted: Vec<Noted> = Vec::new();
    for rule in target.iter().chain(current.rules.iter()) {
        if noted
            .iter()
            .any(|n| n.kind == rule.principal_kind && n.name == rule.principal)
        {
            continue;
        }
        let Some(id) = principal_id(app, rule.principal_kind, &rule.principal).await? else {
            return Err(bad(format!(
                "There is no {} {}; a rule names an existing user or group.",
                if rule.principal_kind == PrincipalKind::User {
                    "user"
                } else {
                    "group"
                },
                visible(&rule.principal)
            ))
            .into());
        };
        noted.push(Noted {
            kind: rule.principal_kind,
            name: rule.principal.clone(),
            id,
        });
    }
    let mut ending = Vec::with_capacity(end_bound.len());
    for (i, ended) in end_bound.iter().enumerate() {
        let named = |r: &&AccessRule| {
            r.principal_kind == ended.principal_kind && r.principal == ended.principal
        };
        let why = if end_bound[..i].contains(ended) {
            "is named twice in `end_bound`"
        } else if target.iter().any(|r| named(&r)) {
            "has a rule in this change, which takes the place of the one as a member of the \
             galaxy: name it once"
        } else {
            "has no rule as a member of the galaxy"
        };
        let bound = current.galaxy_bound.iter().find(named);
        let bound = bound.filter(|_| why.starts_with("has no"));
        let id = principal_id(app, ended.principal_kind, &ended.principal).await?;
        let found = id
            .as_deref()
            .and_then(|id| rule_principal(ended.principal_kind, id));
        let (Some(bound), Some(id), Some(principal)) = (bound, id, found) else {
            return Err(bad(format!("{} {why}", visible(&ended.principal))).into());
        };
        noted.push(Noted {
            kind: ended.principal_kind,
            name: ended.principal.clone(),
            id,
        });
        ending.push((bound, principal));
    }
    let mut shown = Vec::new();
    if current.visibility != visibility {
        shown.push(format!(
            "The space is opened to {} instead of {}.",
            visibility_text(visibility),
            visibility_text(current.visibility)
        ));
    }
    for rule in target {
        let was = current
            .rules
            .iter()
            .find(|r| r.principal_kind == rule.principal_kind && r.principal == rule.principal);
        match was {
            None => shown.push(format!("{} is given the role.", role_text(rule, &noted))),
            Some(was) if was.role != rule.role => {
                shown.push(format!(
                    "{} replaces the role it had.",
                    role_text(rule, &noted)
                ));
            }
            Some(_) => {}
        }
        if current
            .galaxy_bound
            .iter()
            .any(|r| r.principal_kind == rule.principal_kind && r.principal == rule.principal)
        {
            shown.push(format!(
                "The rule that {} has as a member of the galaxy ends: the one given here counts \
                 outside the galaxy too.",
                visible(&rule.principal)
            ));
        }
    }
    for was in &current.rules {
        if !target
            .iter()
            .any(|r| r.principal_kind == was.principal_kind && r.principal == was.principal)
        {
            shown.push(format!("{} loses its role.", role_text(was, &noted)));
        }
    }
    for (rule, _) in &ending {
        shown.push(format!(
            "The rule that {} has as a member of the galaxy ends.",
            role_text(rule, &noted)
        ));
    }
    if shown.is_empty() {
        return Err(bad("the access in this change is the access the space has").into());
    }
    let more = wider(visibility) > wider(current.visibility)
        || target.iter().any(|rule| !current.rules.contains(rule));
    if more {
        shown.extend(volumes::shown_to_more(app, caller, space, visibility).await?);
    }
    // What setting it would refuse the person is refused now: a rule given,
    // changed or taken away that holds more than they do (AC-18).
    let mut wanted = Vec::with_capacity(target.len());
    for (rule, role) in target.iter().zip(roles) {
        let found = noted
            .iter()
            .find(|n| n.kind == rule.principal_kind && n.name == rule.principal)
            .and_then(|n| rule_principal(n.kind, &n.id));
        let Some(principal) = found else {
            return Err(bad(format!(
                "a rule of this review names {}, which has no id",
                visible(&rule.principal)
            ))
            .into());
        };
        wanted.push((principal, role));
    }
    let ending: Vec<_> = ending.into_iter().map(|(_, principal)| principal).collect();
    app.auth
        .check_access(
            &caller.p.as_the_person(),
            space.id,
            visibility,
            &wanted,
            &ending,
        )
        .await?;
    Ok(Stored::Access {
        visibility,
        rules: target.to_vec(),
        end_bound: end_bound.to_vec(),
        shown,
        noted,
    })
}

/// A schedule set, as words and as what is stored, checked as the route
/// checks it (`PUT /spaces/{name}/schedule`), short of the write: a review is
/// refused when it is prepared if the route would refuse it (G-2).
fn schedule_set_stored(
    app: &App,
    space: &openseat_store::model::Space,
    asked: SetSchedule,
) -> Result<Stored, super::ApiError> {
    super::spaces::refuse_without_type(space)?;
    if space.kind != openseat_store::model::SpaceKind::Job {
        return Err(Error::new(
            ErrorCode::ScheduleNotJob,
            format!(
                "space `{}` is a service; only scripts and documents can have a schedule",
                visible(space.name.as_str())
            ),
        )
        .into());
    }
    let mut settings = space.settings.clone();
    settings.job.schedule = Some(asked.schedule.clone());
    settings.job.timezone = asked.timezone.clone();
    settings.job.missed = asked.missed;
    let limits = app.config.operator_limits();
    check_schedule(SettingsFor::Job, &settings.job, &limits)?;
    check_schedule_budget_over(&settings, &space.settings, &limits)?;
    let now = schedule_facts(&settings.job)?.ok_or_else(|| bad("this schedule is empty"))?;
    let was = schedule_facts(&space.settings.job)?;
    if was.as_ref() == Some(&now) {
        return Err(bad("the schedule in this change is the schedule the space has").into());
    }
    Ok(Stored::ScheduleSet {
        schedule: asked.schedule,
        timezone: asked.timezone,
        missed: asked.missed,
        now,
        was,
    })
}

/// A schedule cleared: refused, as the route refuses it, when the space has
/// none.
fn schedule_clear_stored(space: &openseat_store::model::Space) -> Result<Stored, super::ApiError> {
    let job = &space.settings.job;
    let Some(raw) = job.schedule.as_deref() else {
        return Err(Error::new(
            ErrorCode::ScheduleNotSet,
            format!(
                "space `{}` has no schedule to clear",
                visible(space.name.as_str())
            ),
        )
        .into());
    };
    // A stored schedule that no longer parses is cleared all the same, as
    // the route clears it; the words then show what is stored, as it is.
    let was = match schedule_facts(job) {
        Ok(Some(facts)) => facts,
        _ => ScheduleFacts {
            schedule: raw.to_owned(),
            timezone: job.timezone.clone().unwrap_or_default(),
            missed: job.missed.unwrap_or_default(),
        },
    };
    Ok(Stored::ScheduleClear { was })
}

/// A source set, as words and as what is stored, checked as the route
/// checks it (`PUT /spaces/{name}/source`), short of the sign-in in person,
/// which the strong review's proof stands for, and of the write.
async fn source_set_stored(
    app: &App,
    caller: &Caller,
    space: &openseat_store::model::Space,
    asked: SetSource,
) -> Result<Stored, super::ApiError> {
    let integration = super::sources::check_set(app, caller, space, &asked, None).await?;
    let was = source_facts(app, space).await?;
    let now = SourceFacts {
        integration: integration.name.clone(),
        repository: asked.repository.clone(),
        git_ref: asked.git_ref.clone(),
        path: asked.path.clone(),
        follow: asked.follow,
    };
    if was.as_ref() == Some(&now) {
        return Err(bad("the source in this change is the source the space has").into());
    }
    Ok(Stored::SourceSet {
        integration: integration.name.clone(),
        repository: asked.repository,
        git_ref: asked.git_ref,
        path: asked.path,
        follow: asked.follow,
        noted: Some(noted_integration(&integration)),
        was,
    })
}

fn source_not_set(space: &openseat_store::model::Space) -> super::ApiError {
    Error::new(
        ErrorCode::SourceNotSet,
        format!("space `{}` has no Git source", visible(space.name.as_str())),
    )
    .into()
}

/// What a change of a review needs, as its route does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChangeNeed {
    /// This permission in the space of the review.
    Space(Perm),
    /// The owner in person: the route's own check decides at the agreement.
    /// The permission is asked when the review is prepared, before anything
    /// the owner alone may read is looked at.
    Owner(Perm),
    /// This permission on the Hub.
    Server(Perm),
    /// What the row of this route needs, in the galaxy the change names or by
    /// the offer: it is asked as the route asks it.
    Route(&'static Route),
}

impl ChangeNeed {
    /// The permission asked in the space of the review.
    fn in_space(self) -> Option<Perm> {
        match self {
            ChangeNeed::Space(perm) | ChangeNeed::Owner(perm) => Some(perm),
            ChangeNeed::Server(_) | ChangeNeed::Route(_) => None,
        }
    }
}

/// What a change needs, matched without a wildcard: a new kind says here what
/// it needs.
fn need_of(change: &ReviewChange) -> ChangeNeed {
    match change {
        ReviewChange::Settings { .. } => ChangeNeed::Space(Perm::SpaceSettingsEdit),
        ReviewChange::SecretSet { .. } | ReviewChange::SecretDelete { .. } => {
            ChangeNeed::Space(Perm::SpaceSecretsEdit)
        }
        ReviewChange::ScheduleSet { .. } | ReviewChange::ScheduleClear {} => {
            ChangeNeed::Space(Perm::SpaceScheduleEdit)
        }
        ReviewChange::Rollback { .. }
        | ReviewChange::SourceSet { .. }
        | ReviewChange::SourceClear {}
        | ReviewChange::SourceUnfollow {}
        | ReviewChange::CacheClear {} => ChangeNeed::Space(Perm::SpaceDeploy),
        ReviewChange::Access { .. } => ChangeNeed::Space(Perm::SpaceAccessManage),
        ReviewChange::AddressAdd { .. }
        | ReviewChange::AddressRemove { .. }
        | ReviewChange::AddressPrimary { .. } => ChangeNeed::Space(Perm::SpaceAddressesManage),
        ReviewChange::MailSet { .. } | ReviewChange::NotifyClear {} => {
            ChangeNeed::Space(Perm::SpaceNotificationsManage)
        }
        ReviewChange::DeleteSpace {} => ChangeNeed::Space(Perm::SpaceDelete),
        // Both show what the owner alone reads.
        ReviewChange::SelfAccess { .. } | ReviewChange::OwnerApprove { .. } => {
            ChangeNeed::Owner(Perm::SpaceAccessManage)
        }
        ReviewChange::IntegrationAttach { .. } | ReviewChange::IntegrationDetach { .. } => {
            ChangeNeed::Owner(Perm::SpaceDeploy)
        }
        ReviewChange::UserCreate { .. }
        | ReviewChange::UserRole { .. }
        | ReviewChange::UserDisable { .. }
        | ReviewChange::UserEnable { .. }
        | ReviewChange::UserResetPassword { .. } => ChangeNeed::Server(Perm::ServerUsersManage),
        ReviewChange::GroupCreate { .. }
        | ReviewChange::GroupMembers { .. }
        | ReviewChange::GroupDelete { .. }
        | ReviewChange::GroupRole { .. } => ChangeNeed::Server(Perm::ServerGroupsManage),
        ReviewChange::IntegrationCreate { .. }
        | ReviewChange::IntegrationUpdate { .. }
        | ReviewChange::IntegrationDelete { .. } => {
            ChangeNeed::Server(Perm::ServerIntegrationsManage)
        }
        ReviewChange::BackendState { .. } => ChangeNeed::Server(Perm::ServerBackendsManage),
        ReviewChange::NodeDrain { .. } => ChangeNeed::Server(Perm::ServerNodesManage),
        ReviewChange::RoleCreate { .. }
        | ReviewChange::RoleUpdate { .. }
        | ReviewChange::RoleDelete { .. } => ChangeNeed::Server(Perm::ServerRolesManage),
        ReviewChange::GalaxyMember { role, .. } => {
            ChangeNeed::Route(galaxies::member_route(role.is_some()))
        }
        ReviewChange::GalaxyBounds { .. } => ChangeNeed::Route(&types::galaxies::PUT_BOUNDS),
        ReviewChange::SpaceMove { to } => ChangeNeed::Route(galaxies::asked_route(to)),
        ReviewChange::VolumeCreate { .. } => ChangeNeed::Route(&types::galaxies::CREATE_VOLUME),
        ReviewChange::VolumeUpdate { .. } => ChangeNeed::Route(&types::galaxies::UPDATE_VOLUME),
        ReviewChange::VolumeDelete { .. } => ChangeNeed::Route(&types::galaxies::DELETE_VOLUME),
        ReviewChange::VolumeRestore { .. } => ChangeNeed::Route(&types::galaxies::RESTORE_VOLUME),
        ReviewChange::VolumeMount { mount, .. } => {
            ChangeNeed::Route(volumes::mount_route(mount.is_some()))
        }
    }
}

/// The same for a change as it is stored, for the agreement. One stored
/// update may hold settings and the space's access to its own state: it needs
/// what each of them needs.
fn needs_of_stored(change: &Stored) -> Vec<ChangeNeed> {
    let one = match change {
        Stored::Settings {
            settings,
            unset,
            self_access,
            ..
        } => {
            let mut needs = Vec::new();
            if settings.is_some() || !unset.is_empty() || self_access.is_none() {
                needs.push(ChangeNeed::Space(Perm::SpaceSettingsEdit));
            }
            if self_access.is_some() {
                needs.push(ChangeNeed::Owner(Perm::SpaceAccessManage));
            }
            return needs;
        }
        Stored::SecretSet { .. } | Stored::SecretDelete { .. } => {
            ChangeNeed::Space(Perm::SpaceSecretsEdit)
        }
        Stored::ScheduleSet { .. } | Stored::ScheduleClear { .. } => {
            ChangeNeed::Space(Perm::SpaceScheduleEdit)
        }
        Stored::Rollback { .. }
        | Stored::SourceSet { .. }
        | Stored::SourceClear { .. }
        | Stored::SourceUnfollow { .. }
        | Stored::CacheClear {} => ChangeNeed::Space(Perm::SpaceDeploy),
        Stored::Access { .. } => ChangeNeed::Space(Perm::SpaceAccessManage),
        Stored::AddressAdd { .. }
        | Stored::AddressRemove { .. }
        | Stored::AddressPrimary { .. } => ChangeNeed::Space(Perm::SpaceAddressesManage),
        Stored::MailSet { .. } | Stored::NotifyClear { .. } => {
            ChangeNeed::Space(Perm::SpaceNotificationsManage)
        }
        Stored::DeleteSpace => ChangeNeed::Space(Perm::SpaceDelete),
        Stored::OwnerApprove { .. } => ChangeNeed::Owner(Perm::SpaceAccessManage),
        Stored::IntegrationAttach { .. } | Stored::IntegrationDetach { .. } => {
            ChangeNeed::Owner(Perm::SpaceDeploy)
        }
        Stored::UserCreate { .. }
        | Stored::UserRole { .. }
        | Stored::UserDisable { .. }
        | Stored::UserEnable { .. }
        | Stored::UserResetPassword { .. } => ChangeNeed::Server(Perm::ServerUsersManage),
        Stored::GroupCreate { .. }
        | Stored::GroupMembers { .. }
        | Stored::GroupDelete { .. }
        | Stored::GroupRole { .. } => ChangeNeed::Server(Perm::ServerGroupsManage),
        Stored::IntegrationCreate { .. }
        | Stored::IntegrationUpdate { .. }
        | Stored::IntegrationDelete { .. } => ChangeNeed::Server(Perm::ServerIntegrationsManage),
        Stored::BackendState { .. } => ChangeNeed::Server(Perm::ServerBackendsManage),
        Stored::NodeDrain { .. } => ChangeNeed::Server(Perm::ServerNodesManage),
        Stored::RoleCreate { .. } | Stored::RoleUpdate { .. } | Stored::RoleDelete { .. } => {
            ChangeNeed::Server(Perm::ServerRolesManage)
        }
        Stored::GalaxyMember { role, .. } => {
            ChangeNeed::Route(galaxies::member_route(role.is_some()))
        }
        Stored::GalaxyBounds { .. } => ChangeNeed::Route(&types::galaxies::PUT_BOUNDS),
        Stored::SpaceMove { to, .. } => ChangeNeed::Route(galaxies::move_route(to)),
        Stored::Volume { act, .. } => ChangeNeed::Route(volumes::act_route(act)),
        Stored::VolumeMount { mount, .. } => {
            ChangeNeed::Route(volumes::mount_route(mount.is_some()))
        }
    };
    vec![one]
}

/// Every permission the changes need in the space.
fn needed_in_space(changes: &[Stored]) -> impl Iterator<Item = Perm> + '_ {
    changes
        .iter()
        .flat_map(needs_of_stored)
        .filter_map(ChangeNeed::in_space)
}

/// `auth.forbidden` with the permission's name when the person does not hold
/// it. The scope of the dashboard's token is not looked at: it covers the
/// preparation of a review, and the person agrees to the change.
fn require_server(subject: &rules::Subject, perm: Perm) -> Result<(), Error> {
    if rules::server_permissions(subject).contains(perm) {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::AuthForbidden,
        format!("You need the permission `{perm}` to do this. Ask an administrator."),
    ))
}

/// A notification cleared: refused, as the route refuses it, when the space
/// has none. The review names the host, which is all the API shows.
async fn notify_clear_stored(
    app: &App,
    space: &openseat_store::model::Space,
) -> Result<Stored, super::ApiError> {
    let shown = app.deployer.notify_settings(space.id).await?;
    let created_at = app
        .store
        .notify(space.id)
        .await?
        .map_or(0, |stored| stored.created_at);
    Ok(Stored::NotifyClear {
        space: space.name.to_string(),
        host: shown.host,
        revision: shown.revision,
        created_at,
    })
}

/// A source removed, or no longer followed: refused, as the route refuses
/// it, when the space has none; and refused when there is nothing to turn
/// off.
async fn source_end_stored(
    app: &App,
    space: &openseat_store::model::Space,
    unfollow: bool,
) -> Result<Stored, super::ApiError> {
    let Some(was) = source_facts(app, space).await? else {
        return Err(source_not_set(space));
    };
    if !unfollow {
        return Ok(Stored::SourceClear { was });
    }
    if !was.follow {
        return Err(
            bad("the space does not follow its source, so there is nothing to turn off").into(),
        );
    }
    Ok(Stored::SourceUnfollow { was })
}

/// The mail settings set, checked as the route checks them (a Hub that
/// sends mail, a script or a document with a type, valid lists), beside
/// what the space has now.
async fn mail_set_stored(
    app: &App,
    space: &openseat_store::model::Space,
    asked: &SetMailSettings,
) -> Result<Stored, super::ApiError> {
    super::spaces::refuse_without_type(space)?;
    let (_, on_success, on_failure) = app
        .deployer
        .checked_mail_settings(space.id, "", asked)
        .await?;
    let was = app.deployer.mail_settings(space.id).await?;
    if was.on_success == on_success && was.on_failure == on_failure {
        return Err(bad("the mail settings in this change are those the space has").into());
    }
    Ok(Stored::MailSet {
        on_success,
        on_failure,
        was_success: was.on_success,
        was_failure: was.on_failure,
        revision: was.revision,
    })
}

/// A source as one phrase.
fn source_text(facts: &SourceFacts) -> String {
    format!(
        "the repository {} at {}, directory {}, through the integration {}, {}",
        visible(&facts.repository),
        visible(&facts.git_ref),
        visible(&facts.path),
        visible(&facts.integration),
        if facts.follow {
            "followed"
        } else {
            "not followed"
        }
    )
}

/// A list of recipients as one phrase.
fn recipients_text(list: &[String]) -> String {
    if list.is_empty() {
        "nobody".to_owned()
    } else {
        list.iter()
            .map(|r| visible(r))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A schedule as one phrase: the fields, the zone, and what becomes of the
/// firings that were missed.
fn schedule_text(facts: &ScheduleFacts) -> String {
    format!(
        "`{}` in the time zone {}, missed firings {}",
        visible(&facts.schedule),
        visible(&facts.timezone),
        match facts.missed {
            Missed::Skip => "skipped",
            Missed::RunOnce => "made up once",
        }
    )
}

const SCHEDULE_LASTS: &str =
    "It lasts until the next deployment, which takes the schedule from the project file.";

/// The changes that a review began, when it ended so: its outcome is `begun`,
/// then their ids.
pub fn begun(outcome: &str) -> Option<Vec<ChangeId>> {
    let ids = outcome.strip_prefix(BEGUN)?;
    if !ids.is_empty() && !ids.starts_with(' ') {
        return None;
    }
    Some(ids.split(' ').filter_map(|id| id.parse().ok()).collect())
}

const BEGUN: &str = "begun";

/// What the Hub warned of when it made every change, when the review ended
/// so: its outcome is `done`, then the warnings.
pub fn made(outcome: &str) -> Option<Option<&str>> {
    let warned = outcome.strip_prefix("done")?;
    if warned.is_empty() {
        return Some(None);
    }
    warned.strip_prefix(' ').map(Some)
}

fn state_of(row: &Row, now: i64) -> ReviewState {
    match (&row.outcome, row.used_at) {
        (Some(outcome), _) if made(outcome).is_some() => ReviewState::Done,
        (Some(outcome), _) if begun(outcome).is_some() => ReviewState::Begun,
        (Some(_), _) => ReviewState::Failed,
        (None, Some(_)) => ReviewState::Running,
        (None, None) if row.expires_at <= now => ReviewState::Expired,
        (None, None) => ReviewState::Waiting,
    }
}

/// Whether nobody knows what a review that stopped made: its outcome has no
/// count, or one with a `+`.
pub fn is_unknown(row: &Row) -> bool {
    let outcome = row.outcome.as_deref().unwrap_or_default();
    let (code, counts) = outcome.split_once(' ').unwrap_or((outcome, ""));
    may_have_been_made(code) && (counts.is_empty() || counts.contains('+'))
}

/// The code and the counts of a review that stopped: its outcome is the
/// code, then `made/total`, or `made+/total` where there may be more. The
/// first count is of what is known to be made: none where that is nothing and
/// there may be more.
pub fn failure(row: &Row) -> Option<(String, Option<u32>, Option<u32>)> {
    let outcome = row
        .outcome
        .as_deref()
        .filter(|o| made(o).is_none() && begun(o).is_none())?;
    let (code, counts) = outcome.split_once(' ').unwrap_or((outcome, ""));
    let (made, total) = counts
        .split_once('/')
        .map(|(m, t)| {
            let known = (m != "0+").then(|| m.trim_end_matches('+').parse().ok());
            (known.flatten(), t.parse().ok())
        })
        .unwrap_or((None, None));
    Some((code.to_owned(), made, total))
}

pub fn to_api(row: &Row, now: i64) -> Result<Review, Error> {
    let stored = stored_of(row)?;
    // A review of an account or a group names no space: its row holds the
    // object's name, and in the place of the space's id what kind it is.
    // That stays when the changes are emptied.
    let object = stored.first().and_then(Stored::object);
    let object = object.or_else(|| {
        kind_in(row.space_id).map(|kind| ReviewObject {
            kind,
            name: row.space_name.clone(),
        })
    });
    let space = if object.is_some() || names_no_space(row) {
        None
    } else {
        Some(row.space_name.parse::<SpaceName>().map_err(|_| {
            Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                "a review names a space that cannot be",
            )
        })?)
    };
    Ok(Review {
        id: row.id.clone(),
        space,
        object,
        state: state_of(row, now),
        created_at: Timestamp::from_millis(row.created_at),
        expires_at: Timestamp::from_millis(row.expires_at),
        page: page_path(&row.id),
        error: failure(row).map(|(code, _, _)| code),
        changes_made: failure(row).and_then(|(_, made, _)| made),
        changes_total: failure(row).and_then(|(_, _, total)| total),
        change_ids: row.outcome.as_deref().and_then(begun).unwrap_or_default(),
        note: row
            .outcome
            .as_deref()
            .and_then(|outcome| made(outcome).flatten())
            .map(str::to_owned),
        strength: strength_of(&stored),
    })
}

/// `POST /reviews`.
pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    HostTransport(transport): HostTransport,
    Json(body): Json<PrepareReview>,
) -> ApiResult<Response> {
    // Only the dashboard's token prepares a review (design §5): a person
    // with a token of their own makes the change with it.
    let Some(dashboard) = caller.p.dashboard else {
        return Err(review_required("only the dashboard's token prepares a review").into());
    };
    if body.changes.is_empty() || body.changes.len() > MAX_CHANGES {
        return Err(invalid(format!(
            "a review holds from one to {MAX_CHANGES} changes"
        )));
    }
    if !is_simple_return(&body.return_to) {
        return Err(invalid(
            "`return_to` is a path of the dashboard's own address: `/`, then letters, digits \
             and `-._~/`, with no `..` and no `//`",
        ));
    }
    // A change of a galaxy is refused as its route refuses it, before
    // anything of the change is looked at.
    for change in &body.changes {
        if let ChangeNeed::Route(route) = need_of(change) {
            refuse_turned_off(&app.config.galaxies, row_for(route))?;
        }
    }
    // A change of an account or a group names no space and is a review of
    // its own (D4a).
    if body.changes.iter().any(ReviewChange::is_administration) {
        return create_admin(&app, &caller, dashboard.session, transport, body).await;
    }
    let Some(space_name) = body.space.as_ref() else {
        return Err(invalid("a review of a space names the space in `space`"));
    };
    // A space gets another owner by the check of the route that does it, which
    // may be of who does not open the space yet.
    if let Some(to) = body.changes.iter().find_map(|c| match c {
        ReviewChange::SpaceMove { to } => Some(to),
        _ => None,
    }) {
        if body.changes.len() != 1 {
            return Err(bad("the move of a space is the only change of its review").into());
        }
        let (stored, space) =
            galaxies::prepare_move(&app, &caller, space_name.as_str(), to).await?;
        let of = (space.id, space.name.to_string(), space.revision);
        let id = app.auth.new_review_id()?;
        let sent = (dashboard.session, transport, body.return_to.clone());
        return keep(&app, &caller, sent, id, of, &[stored]).await;
    }
    // A mount is asked by its route too, which needs a permission in the
    // galaxy and one in the space.
    if let Some((of, mount)) = body.changes.iter().find_map(|c| match c {
        ReviewChange::VolumeMount {
            galaxy,
            volume,
            mount,
        } => Some(((galaxy.as_str(), volume.as_str()), mount.as_ref())),
        _ => None,
    }) {
        if body.changes.len() != 1 {
            return Err(bad("the mount of a volume is the only change of its review").into());
        }
        let named = space_name.as_str();
        let (stored, space) = volumes::prepare_mount(&app, &caller, named, of, mount).await?;
        let of = (space.id, space.name.to_string(), space.revision);
        let id = app.auth.new_review_id()?;
        let sent = (dashboard.session, transport, body.return_to.clone());
        return keep(&app, &caller, sent, id, of, &[stored]).await;
    }
    // The person could make each change: the permission of each is asked
    // before anything of the space is looked at, first that of the first
    // change, so that a space the person cannot open answers as one that does
    // not exist.
    let mut asked: Vec<Perm> = Vec::new();
    let mut granted = None;
    for perm in body.changes.iter().filter_map(|c| need_of(c).in_space()) {
        if !asked.contains(&perm) {
            asked.push(perm);
            let found = caller.space_with(&app, space_name.as_str(), perm).await?;
            granted.get_or_insert(found);
        }
    }
    let Some(granted) = granted else {
        return Err(invalid("a review holds a change of the space it names"));
    };
    // Told now, not after the person has read and agreed.
    for change in &body.changes {
        match change {
            ReviewChange::OwnerApprove { .. } => {
                granted.owned_by_an_account("approve its state")?;
            }
            ReviewChange::IntegrationAttach { attached_as, .. }
                if *attached_as == AttachedAs::Owner =>
            {
                granted.owned_by_an_account("attach an integration as its owner")?;
            }
            _ => {}
        }
    }
    let space = granted.space;
    if body
        .changes
        .iter()
        .any(|c| matches!(c, ReviewChange::DeleteSpace {}))
        && body.changes.len() != 1
    {
        return Err(bad("the deletion of a space is the only change of its review").into());
    }
    if body
        .changes
        .iter()
        .any(|c| matches!(c, ReviewChange::Rollback { .. }))
        && body.changes.len() != 1
    {
        return Err(bad("a rollback is the only change of its review").into());
    }
    let id = app.auth.new_review_id()?;
    let existing: Vec<String> = app
        .store
        .list_secrets(space.id)
        .await?
        .into_iter()
        .map(|s| s.name)
        .collect();
    // The settings of all the changes are one change, shown first and made
    // first, as one update (DB-26 (2)); a thing is named once (DB-26 (4)).
    let mut updates = Vec::new();
    let mut self_access: Option<bool> = None;
    let mut access: Option<Stored> = None;
    let mut addresses = Vec::new();
    let mut integrations = Vec::new();
    let mut approvals = Vec::new();
    let mut secrets = Vec::new();
    let mut schedule: Option<Stored> = None;
    let mut source: Option<Stored> = None;
    let mut mail: Option<Stored> = None;
    let mut notify: Option<Stored> = None;
    let mut cache: Option<Stored> = None;
    let mut delete = false;
    let mut rollback: Option<Stored> = None;
    let mut named: Vec<String> = Vec::new();
    for change in &body.changes {
        match change {
            ReviewChange::Settings { settings, unset } => updates.push(UpdateSpace {
                settings: settings.clone(),
                unset: unset.clone(),
                ..UpdateSpace::default()
            }),
            ReviewChange::SelfAccess { enabled } => {
                if self_access.replace(*enabled).is_some() {
                    return Err(bad(
                        "two changes of this review switch the space's access to its own state",
                    )
                    .into());
                }
            }
            ReviewChange::Access {
                visibility,
                rules,
                end_bound,
                revision,
            } => {
                if access.is_some() {
                    return Err(bad("a review changes the access of a space once").into());
                }
                if revision.is_some_and(|seen| seen != space.revision) {
                    return Err(openseat_store::repo::StoreError::Conflict.into());
                }
                access = Some(
                    access_stored(
                        &app,
                        &caller,
                        &space,
                        granted.rules.clone(),
                        *visibility,
                        rules,
                        end_bound,
                    )
                    .await?,
                );
            }
            ReviewChange::AddressAdd { value, domain } => {
                refuse_twice(&mut named, "address", value)?;
                if !*domain {
                    refuse_name_of_a_galaxy(&app, value).await?;
                }
                addresses.push(Stored::AddressAdd {
                    value: value.clone(),
                    domain: *domain,
                });
            }
            ReviewChange::AddressRemove { value } => {
                refuse_twice(&mut named, "address", value)?;
                addresses.push(Stored::AddressRemove {
                    value: value.clone(),
                });
            }
            ReviewChange::AddressPrimary { value } => {
                refuse_twice(&mut named, "address", value)?;
                addresses.push(Stored::AddressPrimary {
                    value: value.clone(),
                });
            }
            ReviewChange::IntegrationAttach {
                integration,
                attached_as,
                state,
            } => {
                refuse_twice(&mut named, "integration", integration)?;
                let known = super::integrations::by_name(&app, integration).await?;
                // The owner's token is attached to the state the owner
                // saw, which is the current one (DB-30 (2)).
                let changed = if *attached_as == AttachedAs::Owner {
                    match state {
                        Some(state) => approval_state(&app, &space, state).await?,
                        None => {
                            return Err(bad(
                                "attaching an integration as the owner's carries `state`: \
                                 the `current_state` of `owner_approval` of the space",
                            )
                            .into());
                        }
                    }
                } else {
                    Vec::new()
                };
                integrations.push(Stored::IntegrationAttach {
                    integration: integration.clone(),
                    attached_as: *attached_as,
                    state: state.clone(),
                    noted: Some(noted_integration(&known)),
                    changed,
                });
            }
            ReviewChange::IntegrationDetach { integration } => {
                refuse_twice(&mut named, "integration", integration)?;
                let known = super::integrations::by_name(&app, integration).await?;
                integrations.push(Stored::IntegrationDetach {
                    integration: integration.clone(),
                    noted: Some(noted_integration(&known)),
                });
            }
            ReviewChange::OwnerApprove { state } => {
                refuse_twice(&mut named, "approval", "of the owner")?;
                let changed = approval_state(&app, &space, state).await?;
                approvals.push(Stored::OwnerApprove {
                    state: state.clone(),
                    changed,
                });
            }
            ReviewChange::DeleteSpace {} => delete = true,
            ReviewChange::Rollback {
                version,
                keep_settings,
            } => {
                // Refused now where the route would refuse it (a number
                // the space does not keep, a version of another backend or
                // one this release cannot read), and where it changes
                // nothing.
                let target = app
                    .deployer
                    .rollback_target(
                        space.id,
                        caller.user_id(),
                        *version,
                        *keep_settings,
                        &super::asked(&caller, &space),
                    )
                    .await?;
                if space.active_version_id == Some(target.id) {
                    return Err(bad(format!(
                        "version {version} is the version the space serves: there is nothing to \
                         roll back"
                    ))
                    .into());
                }
                let versions = app.store.list_versions(space.id).await?;
                let now = versions
                    .iter()
                    .find(|v| Some(v.id) == space.active_version_id);
                let (shown, schedule) = if *keep_settings {
                    (Vec::new(), None)
                } else {
                    rollback_settings(&space, &target)?
                };
                let approval = if *keep_settings {
                    Vec::new()
                } else {
                    // `[compat]` is not part of what the owner approves.
                    openseat_deploy::approval::changed_settings(&space.settings, &target.settings)
                        .into_iter()
                        .filter(|key| !key.starts_with("compat."))
                        .collect()
                };
                let job = target.plan.job();
                let renders = match job {
                    Some(job) if job.run_on_deploy => {
                        !app.deployer.has_kept_output(space.id, target.id).await?
                    }
                    _ => false,
                };
                let following = source_facts(&app, &space)
                    .await?
                    .is_some_and(|source| source.follow);
                rollback = Some(Stored::Rollback {
                    version: *version,
                    version_id: target.id.to_string(),
                    was: now.and_then(|v| u32::try_from(v.number).ok()),
                    was_id: now.map(|v| v.id.to_string()),
                    keep_settings: *keep_settings,
                    shown,
                    schedule,
                    space: match job {
                        None => RollbackSpace::Service,
                        Some(job) if job.run_on_deploy => RollbackSpace::Document,
                        Some(_) => RollbackSpace::Job,
                    },
                    renders,
                    following,
                    approval,
                    by_owner: space.owner.is_user(caller.user_id()),
                });
            }
            ReviewChange::ScheduleSet {
                schedule: fields,
                timezone,
                missed,
            } => {
                if schedule.is_some() {
                    return Err(bad("a review changes the schedule of a space once").into());
                }
                schedule = Some(schedule_set_stored(
                    &app,
                    &space,
                    SetSchedule {
                        schedule: fields.clone(),
                        timezone: timezone.clone(),
                        missed: *missed,
                    },
                )?);
            }
            ReviewChange::ScheduleClear {} => {
                if schedule.is_some() {
                    return Err(bad("a review changes the schedule of a space once").into());
                }
                schedule = Some(schedule_clear_stored(&space)?);
            }
            ReviewChange::SourceSet {
                integration,
                repository,
                git_ref,
                path,
                follow,
            } => {
                if source.is_some() {
                    return Err(bad("a review changes the source of a space once").into());
                }
                source = Some(
                    source_set_stored(
                        &app,
                        &caller,
                        &space,
                        SetSource {
                            integration: integration.clone(),
                            repository: repository.clone(),
                            git_ref: git_ref.clone(),
                            path: path.clone().unwrap_or_else(|| ".".to_owned()),
                            follow: *follow,
                        },
                    )
                    .await?,
                );
            }
            ReviewChange::SourceClear {} | ReviewChange::SourceUnfollow {} => {
                if source.is_some() {
                    return Err(bad("a review changes the source of a space once").into());
                }
                source = Some(
                    source_end_stored(
                        &app,
                        &space,
                        matches!(change, ReviewChange::SourceUnfollow {}),
                    )
                    .await?,
                );
            }
            ReviewChange::MailSet {
                on_success,
                on_failure,
            } => {
                if mail.is_some() {
                    return Err(bad("a review changes the mail settings of a space once").into());
                }
                mail = Some(
                    mail_set_stored(
                        &app,
                        &space,
                        &SetMailSettings {
                            on_success: on_success.clone(),
                            on_failure: on_failure.clone(),
                        },
                    )
                    .await?,
                );
            }
            ReviewChange::CacheClear {} => {
                if cache.is_some() {
                    return Err(bad("a review clears the cache of a space once").into());
                }
                cache = Some(Stored::CacheClear {});
            }
            ReviewChange::NotifyClear {} => {
                if notify.is_some() {
                    return Err(bad("a review clears the notification of a space once").into());
                }
                notify = Some(notify_clear_stored(&app, &space).await?);
            }
            // Handled by `create_admin`, before this loop.
            ReviewChange::UserCreate { .. }
            | ReviewChange::UserRole { .. }
            | ReviewChange::UserDisable { .. }
            | ReviewChange::UserEnable { .. }
            | ReviewChange::UserResetPassword { .. }
            | ReviewChange::GroupCreate { .. }
            | ReviewChange::GroupMembers { .. }
            | ReviewChange::GroupDelete { .. }
            | ReviewChange::IntegrationCreate { .. }
            | ReviewChange::IntegrationUpdate { .. }
            | ReviewChange::IntegrationDelete { .. }
            | ReviewChange::BackendState { .. }
            | ReviewChange::NodeDrain { .. }
            | ReviewChange::RoleCreate { .. }
            | ReviewChange::RoleUpdate { .. }
            | ReviewChange::RoleDelete { .. }
            | ReviewChange::GroupRole { .. }
            | ReviewChange::GalaxyMember { .. }
            | ReviewChange::GalaxyBounds { .. }
            | ReviewChange::VolumeCreate { .. }
            | ReviewChange::VolumeUpdate { .. }
            | ReviewChange::VolumeDelete { .. }
            | ReviewChange::VolumeRestore { .. }
            | ReviewChange::VolumeMount { .. }
            | ReviewChange::SpaceMove { .. } => {
                return Err(bad(
                    "a change of an account, a group, a role, an integration, a backend, a node \
                     or a galaxy is the only change of its review, and names no space",
                )
                .into());
            }
            ReviewChange::SecretSet { name, value, force } => {
                check_secret_name(name)?;
                refuse_twice(&mut named, "secret", name)?;
                app.refuse_unprotected(Some(&space), Asked::Secret)?;
                secrets.push(Stored::SecretSet {
                    name: name.clone(),
                    sealed: app.auth.seal_review_value(&id, value)?,
                    force: *force,
                    replaces: existing.contains(name),
                });
            }
            ReviewChange::SecretDelete { name, force } => {
                check_secret_name(name)?;
                refuse_twice(&mut named, "secret", name)?;
                secrets.push(Stored::SecretDelete {
                    name: name.clone(),
                    force: *force,
                    exists: existing.contains(name),
                });
            }
        }
    }
    // The settings and the access of a space each go with the revision the
    // review noted: they are not made by one review together.
    if access.is_some() && (!updates.is_empty() || self_access.is_some()) {
        return Err(bad(
            "the access of a space and its settings are two reviews: each is made on the \
             revision the space had when the review was prepared",
        )
        .into());
    }
    // A schedule is stored in the space's settings, so it is made on the
    // revision the review noted, and nothing before it in the review may
    // move that revision: it is one review with at most secrets.
    if schedule.is_some()
        && (!updates.is_empty()
            || self_access.is_some()
            || access.is_some()
            || !addresses.is_empty()
            || !integrations.is_empty()
            || !approvals.is_empty()
            || delete)
    {
        return Err(bad(
            "the schedule of a space is changed in a review of its own, or with secrets: any \
             other change is made on the revision the review noted, which a schedule moves",
        )
        .into());
    }
    // An integration attached as the owner's and a followed source cannot
    // be: the attachment is made before the source change in a review, so a
    // review that holds both would make the first and be refused at the
    // second, or the first would be refused by a source that follows. Refused
    // here, before anything is shown.
    let owner_attach = integrations.iter().any(|c| {
        matches!(
            c,
            Stored::IntegrationAttach {
                attached_as: AttachedAs::Owner,
                ..
            }
        )
    });
    if owner_attach && let Some(change) = &source {
        let following_now = match change {
            Stored::SourceSet { follow, .. } if *follow => true,
            Stored::SourceSet { was, .. } => was.as_ref().is_some_and(|w| w.follow),
            Stored::SourceClear { was } | Stored::SourceUnfollow { was } => was.follow,
            _ => false,
        };
        if following_now {
            return Err(super::sources::follow_owner_integration(&space.name));
        }
    }
    let mut stored = Vec::new();
    if !updates.is_empty() {
        let mut one = settings_stored(&space.settings, &updates)?;
        if let (
            Stored::Settings {
                self_access: slot,
                self_access_was,
                ..
            },
            Some(on),
        ) = (&mut one, self_access)
        {
            *slot = Some(on);
            *self_access_was = app.store.space_hub(space.id).await?.self_access;
        }
        stored.push(one);
    } else if let Some(on) = self_access {
        stored.push(Stored::Settings {
            settings: None,
            unset: Vec::new(),
            shown: Vec::new(),
            self_access: Some(on),
            self_access_was: app.store.space_hub(space.id).await?.self_access,
        });
    }
    stored.extend(access);
    stored.extend(schedule);
    stored.extend(addresses);
    stored.extend(integrations);
    stored.extend(approvals);
    stored.extend(source);
    stored.extend(mail);
    stored.extend(notify);
    stored.extend(cache);
    stored.extend(secrets);
    if delete {
        stored.push(Stored::DeleteSpace);
    }
    stored.extend(rollback);
    // What is stored needs no more than what was asked for did.
    for perm in needed_in_space(&stored) {
        if !asked.contains(&perm) {
            caller.space_with(&app, space_name.as_str(), perm).await?;
        }
    }
    let of = (space.id, space.name.to_string(), space.revision);
    let sent = (dashboard.session, transport, body.return_to.clone());
    keep(&app, &caller, sent, id, of, &stored).await
}

/// The begin of the ids in the rows of reviews that are of no space. No
/// space has such an id: a space's begins with the time.
const NO_SPACE: &str = "00000000-0000-0000-0000-0000000000";

/// The kinds of objects, each with its number in the row of a review of one.
/// The numbers are stored: none changes its meaning.
const KINDS: [(ObjectKind, u8); 8] = [
    (ObjectKind::User, 1),
    (ObjectKind::Group, 2),
    (ObjectKind::Integration, 3),
    (ObjectKind::Backend, 4),
    (ObjectKind::Node, 5),
    (ObjectKind::Role, 6),
    (ObjectKind::Galaxy, 7),
    (ObjectKind::Volume, 8),
];

/// What the row of a review of no space has for the space's id: the nil id
/// with the number of the kind of its object, which is there after the
/// changes were emptied. Older releases stored the nil id.
fn no_space(stored: &Stored) -> openseat_types::id::SpaceId {
    let of = stored.object().map(|object| object.kind);
    let number = KINDS.iter().find(|(kind, _)| Some(*kind) == of);
    let number = number.map_or(0, |(_, number)| *number);
    let id = format!("{NO_SPACE}{number:02x}");
    id.parse().expect("the nil id with a number is an id")
}

/// Whether the review is of an object of the Hub and not of a space.
pub fn names_no_space(row: &Row) -> bool {
    row.space_id.to_string().starts_with(NO_SPACE)
}

/// The kind of object that an id of [`no_space`] stands for; none for the nil
/// id, or for a number of a newer release.
fn kind_in(id: openseat_types::id::SpaceId) -> Option<ObjectKind> {
    let id = id.to_string();
    let number = u8::from_str_radix(id.strip_prefix(NO_SPACE)?, 16).ok()?;
    let found = KINDS.iter().find(|(_, of)| *of == number);
    found.map(|(kind, _)| *kind)
}

/// Keeps the review of a space, or of an object of the Hub ([`no_space`]),
/// and answers it. `sent` is the session, the connection and where the
/// browser goes back to.
async fn keep(
    app: &Arc<App>,
    caller: &Caller,
    sent: (
        openseat_types::id::SessionId,
        openseat_auth::pam::Transport,
        String,
    ),
    id: String,
    of: (openseat_types::id::SpaceId, String, i64),
    stored: &[Stored],
) -> ApiResult<Response> {
    let (session_id, transport, return_to) = sent;
    let (space_id, space_name, space_revision) = of;
    // A strong review is agreed to with a proof: an account that cannot
    // give one is told so now, with the command that makes the change
    // (W-9), not after the person has read the review.
    // This holds for an account that proves with its host password too,
    // where that password cannot be checked on this connection (DB-30 (5)).
    if strength_of(stored) == Strength::Strong {
        app.auth
            .check_can_prove_for_review(&caller.p.user, transport)
            .await?;
    }
    let now = app.now();
    let row = Row {
        id,
        created_at: now,
        updated_at: now,
        revision: 1,
        session_id,
        user_id: caller.user_id(),
        space_id,
        space_name,
        space_revision,
        return_to,
        changes: serde_json::to_string(stored).expect("changes serialise to JSON"),
        from_addr: caller.ctx.client.to_string(),
        expires_at: now + REVIEW_SECS * 1000,
        used_at: None,
        outcome: None,
    };
    if !app
        .store
        .insert_review(&row, MAX_WAITING as i64, now)
        .await?
    {
        return Err(Error::new(
            ErrorCode::ReviewTooMany,
            format!(
                "this session already has {MAX_WAITING} reviews waiting; agree to one or let one \
                 run out"
            ),
        )
        .into());
    }
    // A sealed value is emptied when the review runs out, not at the next
    // sweep (DB-26 (6)): this review's end is the time, and only the
    // reviews that have run out by then are emptied (DB-28 (3)).
    tokio::spawn(empty_when_over(
        app.clone(),
        std::time::Duration::from_secs(REVIEW_SECS as u64 + 1),
    ));
    Ok(created(&to_api(&row, now)?))
}

/// What the Hub refuses for a user's name that is not there (or is another
/// account's) when a review is prepared or made.
async fn user_named(app: &App, name: &str) -> Result<openseat_store::model::User, Error> {
    app.store.user_by_name(name).await?.ok_or_else(|| {
        Error::new(
            ErrorCode::RequestNotFound,
            format!("There is no user {}.", visible(name)),
        )
    })
}

async fn group_named(app: &App, name: &str) -> Result<openseat_store::model::Group, Error> {
    app.store.group_by_name(name).await?.ok_or_else(|| {
        Error::new(
            ErrorCode::RequestNotFound,
            format!("There is no group {}.", visible(name)),
        )
    })
}

/// The server role a change gives, as the store has it, with what the review
/// notes of it: any server role there is, by its name. A name no role has is
/// `role.not_found`.
async fn server_role(app: &App, name: &str) -> Result<(StoredRole, NotedRole), Error> {
    // The words of a refusal are those of the route.
    super::users::server_named(app, name).map_err(error_of)?;
    app.store
        .role_by_name(RoleKind::Server, name)
        .await?
        .and_then(|row| Some((StoredRole::parse(&row.key)?, NotedRole::of(&row))))
        .ok_or_else(|| {
            Error::new(
                ErrorCode::RoleNotFound,
                format!("There is no server role named `{}`.", visible(name)),
            )
        })
}

/// The space roles that a role names, as the store has them: a server role's
/// reach and what it gives in every space, and a galaxy role's space role.
async fn roles_named_by(app: &App, role: &RoleRow) -> Result<Vec<NotedRole>, Error> {
    let mut noted = Vec::new();
    let named = [&role.reach, &role.every_space, &role.space_role];
    for key in named.into_iter().flatten() {
        if let Some(row) = app.store.role(RoleKind::Space, key).await? {
            noted.push(NotedRole::of(&row));
        }
    }
    Ok(noted)
}

/// Whom a role reaches now.
async fn reach_of(app: &App, role: &RoleRow) -> Result<Reach, Error> {
    let held = app.store.role_use(role.kind, &role.key).await?;
    let (tokens, count) = app
        .store
        .tokens_of_role(role.kind, &role.key, app.now(), MAX_LISTED_TOKENS as u32)
        .await?;
    let followers = app
        .auth
        .role_followers(&tokens)
        .await
        .into_iter()
        .map(|f| Follower {
            id: f.id.to_string(),
            label: f.label,
            user: f.user,
        })
        .collect();
    let open_spaces = if role.kind == RoleKind::Space && role.key == "viewer" {
        let open = app
            .store
            .list_spaces()
            .await?
            .iter()
            .filter(|space| space.visibility != Visibility::Private)
            .count();
        Some(open as u64)
    } else {
        None
    };
    let (mut named_by, mut given_by) = (Vec::new(), Vec::new());
    for (kind, key) in held.named_by {
        if let Some(row) = app.store.role(kind, &key).await? {
            match kind {
                RoleKind::Galaxy => given_by.push((row.name, row.key)),
                _ => named_by.push((row.name, row.key)),
            }
        }
    }
    named_by.sort();
    given_by.sort();
    Ok(Reach {
        users: held.users,
        groups: held.groups,
        rules: held.rules,
        spaces: held.spaces,
        tokens: count,
        followers,
        open_spaces,
        named_by,
        members: held.members,
        galaxies: held.galaxies,
        given_by,
    })
}

/// The name of the server role a group holds now, if it holds one.
async fn role_of_group(
    app: &App,
    group: &openseat_store::model::Group,
) -> Result<Option<String>, Error> {
    let held = app.store.group_server_roles().await?;
    let Some((_, key)) = held.into_iter().find(|(id, _)| *id == group.id) else {
        return Ok(None);
    };
    Ok(app
        .store
        .role(RoleKind::Server, &key)
        .await?
        .map(|row| row.name))
}

/// Refuses an alias that begins with the name of a galaxy and `--`: the
/// address would be one of the galaxy's own spaces (galaxies, GX-77). The
/// store refuses it too, when the review is agreed to.
async fn refuse_name_of_a_galaxy(app: &App, value: &str) -> Result<(), Error> {
    if let Some((before, _)) = value.split_once("--")
        && app.store.galaxy_by_name(before).await?.is_some()
    {
        return Err(openseat_store::repo::StoreError::AddressTaken.into());
    }
    Ok(())
}

/// The members of a group by name, in order, each an existing user, with
/// none twice, each with the id it has now.
async fn checked_members(app: &App, names: &[String]) -> Result<Vec<Who>, Error> {
    let mut out: Vec<Who> = Vec::new();
    for name in names {
        let Some(user) = app.store.user_by_name(name).await? else {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "There is no user {}; a group's members are existing users.",
                    visible(name)
                ),
            ));
        };
        if !out.iter().any(|w| w.name == *name) {
            out.push(Who {
                name: name.clone(),
                id: user.id.to_string(),
            });
        }
    }
    Ok(out)
}

/// The members a group has now, by name and id, in the order of the names.
async fn member_names(app: &App, group: &openseat_store::model::Group) -> Result<Vec<Who>, Error> {
    let mut members: Vec<Who> = app
        .store
        .list_group_members(group.id)
        .await?
        .into_iter()
        .map(|u| Who {
            name: u.name,
            id: u.id.to_string(),
        })
        .collect();
    members.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(members)
}

/// The ids of the members a group has now, sorted.
async fn member_ids(app: &App, group: &openseat_store::model::Group) -> Result<Vec<String>, Error> {
    let mut ids: Vec<String> = member_names(app, group)
        .await?
        .into_iter()
        .map(|who| who.id)
        .collect();
    ids.sort();
    Ok(ids)
}

/// How many members a group has now, and a hash of their ids, sorted: enough
/// to see that they are others, and small for a group of any size.
async fn members_noted(
    app: &App,
    group: &openseat_store::model::Group,
) -> Result<(u64, String), Error> {
    use sha2::Digest as _;
    let ids = member_ids(app, group).await?;
    let hash = sha2::Sha256::digest(ids.join("\n").as_bytes());
    let hash = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((ids.len() as u64, hash))
}

/// Prepares the review of one change to an account, a group, a role, an
/// integration, a backend or a node (D4a, D4b, roles AC7). The person must
/// hold the permission of the change's route and have signed in afresh within
/// 15 minutes (as for the reads of administrators, design C7); the change is
/// refused now where the route would refuse it, or where it would change
/// nothing.
async fn create_admin(
    app: &Arc<App>,
    caller: &Caller,
    session: openseat_types::id::SessionId,
    transport: openseat_auth::pam::Transport,
    body: PrepareReview,
) -> ApiResult<Response> {
    if body.space.is_some() {
        return Err(bad(
            "a review of an account, a group, a role, an integration, a backend, a node or a \
             galaxy names no space: it is a review of its own",
        )
        .into());
    }
    if body.changes.len() != 1 {
        return Err(bad(
            "a review of an account, a group, a role, an integration, a backend, a node or a \
             galaxy holds that one change",
        )
        .into());
    }
    let sent = (session, transport, body.return_to.clone());
    match need_of(&body.changes[0]) {
        ChangeNeed::Server(perm) => require_server(&caller.p.subject(), perm)?,
        // An account that holds more by its server roles than its own access
        // is asked for a fresh sign-in, for every change of a galaxy except
        // accepting an offer (`galaxies::person_for`).
        ChangeNeed::Route(_) => {
            let change = &body.changes[0];
            let (stored, name, revision) = if volumes::asked_route(change).is_some() {
                volumes::prepare(app, caller, change).await?
            } else {
                galaxies::prepare(app, caller, change).await?
            };
            let id = app.auth.new_review_id()?;
            let of = (no_space(&stored), name, revision);
            return keep(app, caller, sent, id, of, &[stored]).await;
        }
        ChangeNeed::Space(_) | ChangeNeed::Owner(_) => {}
    }
    let now = app.now();
    if !caller.p.has_fresh_dashboard_sign_in(now) {
        return Err(Error::new(
            ErrorCode::AuthFreshSigninRequired,
            "Changing accounts, groups, roles, integrations, backends and nodes needs a sign-in \
             within the last 15 minutes. Sign in again, and the dashboard returns here.",
        )
        .into());
    }
    if let ReviewChange::UserCreate { role, .. } | ReviewChange::UserRole { role, .. } =
        &body.changes[0]
    {
        server_role(app, role).await?;
    }
    // What the person may give, not what the dashboard's token may do.
    let person = caller.p.as_the_person();
    let id = app.auth.new_review_id()?;
    let (stored, name, revision) = match &body.changes[0] {
        ReviewChange::UserCreate { name, email, role } => {
            let (given, noted) = server_role(app, role).await?;
            app.auth.check_new_user(&person, name, given).await?;
            (
                Stored::UserCreate {
                    name: name.clone(),
                    email: email.clone(),
                    role: role.clone(),
                    role_key: noted.key,
                    role_revision: noted.revision,
                },
                name.clone(),
                0,
            )
        }
        ReviewChange::UserRole { name, role } => {
            let user = user_named(app, name).await?;
            let (given, noted) = server_role(app, role).await?;
            if user.role == given {
                return Err(bad(format!(
                    "The account {} has the role {} already.",
                    visible(name),
                    visible(role)
                ))
                .into());
            }
            app.auth
                .check_user_change(
                    &person,
                    user.id,
                    &UserChange {
                        email: None,
                        role: Some(given),
                        disabled: None,
                    },
                )
                .await?;
            (
                Stored::UserRole {
                    name: name.clone(),
                    id: user.id.to_string(),
                    revision: user.revision,
                    was: super::users::server_name(app, user.role).map_err(error_of)?,
                    role: role.clone(),
                    role_key: noted.key,
                    role_revision: noted.revision,
                },
                name.clone(),
                user.revision,
            )
        }
        change @ (ReviewChange::UserDisable { name } | ReviewChange::UserEnable { name }) => {
            let disable = matches!(change, ReviewChange::UserDisable { .. });
            let user = user_named(app, name).await?;
            if user.disabled == disable {
                return Err(bad(format!(
                    "The account {} is {} already.",
                    visible(name),
                    if disable { "disabled" } else { "enabled" }
                ))
                .into());
            }
            app.auth
                .check_user_change(
                    &person,
                    user.id,
                    &UserChange {
                        email: None,
                        role: None,
                        disabled: Some(disable),
                    },
                )
                .await?;
            let (id, revision) = (user.id.to_string(), user.revision);
            let stored = if disable {
                Stored::UserDisable {
                    name: name.clone(),
                    id,
                    revision,
                }
            } else {
                Stored::UserEnable {
                    name: name.clone(),
                    id,
                    revision,
                }
            };
            (stored, name.clone(), revision)
        }
        ReviewChange::UserResetPassword { name } => {
            let user = user_named(app, name).await?;
            app.auth.check_password_reset(&person, user.id).await?;
            (
                Stored::UserResetPassword {
                    name: name.clone(),
                    id: user.id.to_string(),
                    revision: user.revision,
                },
                name.clone(),
                user.revision,
            )
        }
        ReviewChange::GroupCreate { name, members } => {
            let members = checked_members(app, members).await?;
            app.auth
                .check_new_group(&person, name, &user_ids(app, &members).await?)
                .await?;
            (
                Stored::GroupCreate {
                    name: name.clone(),
                    members,
                },
                name.clone(),
                0,
            )
        }
        ReviewChange::GroupMembers { name, add, remove } => {
            let group = group_named(app, name).await?;
            openseat_auth::admin::require_local_group(&group)?;
            let was = member_names(app, &group).await?;
            let add = checked_members(app, add).await?;
            let has = |list: &[Who], name: &str| list.iter().any(|w| w.name == name);
            if let Some(both) = add.iter().find(|a| remove.contains(&a.name)) {
                return Err(bad(format!(
                    "The user {} is both added to the group and taken off it.",
                    visible(&both.name)
                ))
                .into());
            }
            if let Some(not) = remove.iter().find(|r| !has(&was, r)) {
                return Err(bad(format!(
                    "The user {} is not a member of the group {}.",
                    visible(not),
                    visible(name)
                ))
                .into());
            }
            if let Some(already) = add.iter().find(|a| has(&was, &a.name)) {
                return Err(bad(format!(
                    "The user {} is a member of the group {} already.",
                    visible(&already.name),
                    visible(name)
                ))
                .into());
            }
            let mut members: Vec<Who> = was
                .iter()
                .filter(|m| !remove.contains(&m.name))
                .cloned()
                .chain(add)
                .collect();
            members.sort_by(|a, b| a.name.cmp(&b.name));
            if members == was {
                return Err(bad("this changes no member of the group").into());
            }
            app.auth
                .check_group_change(&person, group.id, &user_ids(app, &members).await?)
                .await?;
            (
                Stored::GroupMembers {
                    name: name.clone(),
                    id: group.id.to_string(),
                    revision: group.revision,
                    was,
                    members,
                },
                name.clone(),
                group.revision,
            )
        }
        ReviewChange::GroupDelete { name } => {
            let group = group_named(app, name).await?;
            app.auth.check_group_delete(&person, group.id).await?;
            let members = member_names(app, &group).await?;
            (
                Stored::GroupDelete {
                    name: name.clone(),
                    id: group.id.to_string(),
                    revision: group.revision,
                    members,
                },
                name.clone(),
                group.revision,
            )
        }
        ReviewChange::IntegrationCreate { integration } => {
            // Everything the route refuses before it seals the secret, and
            // the name.
            super::integrations::checked_new(app, integration, now).await?;
            if app
                .store
                .integration_by_name(&integration.name)
                .await?
                .is_some()
            {
                return Err(Error::new(
                    ErrorCode::ConflictNameTaken,
                    format!(
                        "There is already an integration named `{}`.",
                        integration.name
                    ),
                )
                .into());
            }
            (
                Stored::IntegrationCreate {
                    facts: IntegrationFacts::of(integration),
                    sealed: app
                        .auth
                        .seal_review_value(&id, integration.client_secret.expose())?,
                },
                integration.name.clone(),
                0,
            )
        }
        ReviewChange::IntegrationUpdate { name, update } => {
            let known = super::integrations::by_name(app, name).await?;
            super::integrations::check_update(app, update)?;
            let display_name = match &update.display_name {
                Some(new) if *new == known.display_name => {
                    return Err(bad(format!(
                        "The integration {} has that display name already.",
                        visible(name)
                    ))
                    .into());
                }
                Some(new) => Some((known.display_name.clone(), new.clone())),
                None => None,
            };
            let scopes = match &update.scopes {
                Some(new) => {
                    let (mut old, mut now_scopes) = (known.scopes.clone(), new.clone());
                    old.sort();
                    now_scopes.sort();
                    if old == now_scopes {
                        return Err(bad(format!(
                            "The integration {} has those scopes already.",
                            visible(name)
                        ))
                        .into());
                    }
                    Some((known.scopes.clone(), new.clone()))
                }
                None => None,
            };
            let sealed = update
                .client_secret
                .as_ref()
                .map(|secret| app.auth.seal_review_value(&id, secret.expose()))
                .transpose()?;
            if display_name.is_none() && scopes.is_none() && sealed.is_none() {
                return Err(bad("this changes nothing of the integration").into());
            }
            (
                Stored::IntegrationUpdate {
                    name: name.clone(),
                    id: known.id.to_string(),
                    revision: known.revision,
                    display_name,
                    sealed,
                    scopes,
                    connections: app.store.count_connections(known.id).await?,
                },
                name.clone(),
                known.revision,
            )
        }
        ReviewChange::IntegrationDelete { name } => {
            let known = super::integrations::by_name(app, name).await?;
            let spaces = spaces_using(app, known.id).await?;
            let unnamed = not_opened(app, &person, &spaces).await?;
            (
                Stored::IntegrationDelete {
                    name: name.clone(),
                    id: known.id.to_string(),
                    revision: known.revision,
                    template: known.template,
                    integration_kind: known.kind,
                    connections: app.store.count_connections(known.id).await?,
                    spaces,
                    unnamed,
                },
                name.clone(),
                known.revision,
            )
        }
        ReviewChange::BackendState { name, state } => {
            // What the route refuses before it looks at the backend.
            app.deployer.check_backend_state(name, *state)?;
            let row = app
                .store
                .backends()
                .await?
                .into_iter()
                .find(|b| b.name == *name)
                .ok_or_else(|| {
                    Error::new(
                        ErrorCode::RequestNotFound,
                        format!(
                            "there is no backend {}; `openseat admin backends` lists them",
                            visible(name)
                        ),
                    )
                })?;
            // Stopping again is allowed, as the route allows it: it stops
            // what a stop that failed in part left running.
            if row.state == *state && *state != BackendState::Stopped {
                return Err(bad(format!(
                    "The backend {} is {} already.",
                    visible(name),
                    state.as_str()
                ))
                .into());
            }
            let info = super::backends::backend_infos(app)
                .await?
                .into_iter()
                .find(|info| info.name == *name);
            (
                Stored::BackendState {
                    name: name.clone(),
                    revision: row.revision,
                    was: row.state,
                    state: *state,
                    default: info.as_ref().is_some_and(|i| i.default),
                    configured: info
                        .as_ref()
                        .is_some_and(|i| i.state != BackendState::Missing),
                    spaces: info.as_ref().map_or(0, |i| i.spaces),
                    instances: info.as_ref().map_or(0, |i| i.instances),
                },
                name.clone(),
                row.revision,
            )
        }
        ReviewChange::NodeDrain { name, deadline } => {
            // What the route refuses before it writes: SQLite, a name that
            // is no member, an ended member, the last active member.
            let found = super::nodes::check_drainable(app, name).await?;
            // The route answers a node that drains as it stands; a review
            // of a change that is made already makes nothing, so it is
            // refused.
            if found.member.state == openseat_store::model::MemberState::Draining {
                let since = found
                    .member
                    .drained_at
                    .map(|at| format!(" since {}", openseat_types::api::Timestamp::from_millis(at)))
                    .unwrap_or_default();
                return Err(Error::new(
                    ErrorCode::NodeNotDrainable,
                    format!(
                        "The node {} drains already{since}: a drain keeps its deadline and is \
                         not undone.",
                        visible(name)
                    ),
                )
                .into());
            }
            use openseat_store::repo::MemberRepo;
            let instances = app
                .store
                .members()
                .await?
                .into_iter()
                .find(|(m, _)| m.id == found.member.id)
                .and_then(|(_, beat)| beat)
                .and_then(|beat| beat.published)
                .filter(|text| crate::shared::Published::publishes_spaces(text))
                .map(|text| {
                    crate::shared::Published::read(Some(&text))
                        .spaces
                        .iter()
                        .flat_map(|space| space.versions.iter())
                        .fold(0_u32, |sum, (_, count)| sum.saturating_add(*count))
                });
            (
                Stored::NodeDrain {
                    name: name.clone(),
                    id: found.member.id.as_str().to_owned(),
                    deadline: *deadline,
                    others_active: found.others_active as u64,
                    instances,
                },
                name.clone(),
                0,
            )
        }
        ReviewChange::RoleCreate { role } => {
            let row = super::roles::check_make(app, &person, role).await?;
            let shape = Shape::of(app, &row)?;
            (
                Stored::RoleCreate {
                    names: roles_named_by(app, &row).await?,
                    role: CreateRole {
                        kind: row.kind,
                        name: shape.name,
                        description: shape.description,
                        permissions: shape.permissions,
                        reach: shape.reach,
                        every_space: shape.every_space,
                        space_role: shape.space_role,
                    },
                },
                row.name,
                0,
            )
        }
        ReviewChange::RoleUpdate {
            role_kind,
            name,
            revision,
            update,
        } => {
            // The revision is the one the person saw: an old one is refused
            // here, as the route refuses it.
            let role = (*role_kind, name.as_str());
            let planned = super::roles::check_change(app, &person, role, *revision, update).await?;
            if planned.becomes == planned.was {
                return Err(bad(format!(
                    "This changes nothing of the role {}.",
                    visible(name)
                ))
                .into());
            }
            let becomes = Shape::of(app, &planned.becomes)?;
            (
                Stored::RoleUpdate {
                    role_kind: *role_kind,
                    key: planned.was.key.clone(),
                    revision: planned.was.revision,
                    update: update.clone(),
                    was: Shape::of(app, &planned.was)?,
                    names: roles_named_by(app, &planned.becomes).await?,
                    becomes,
                    reaches: reach_of(app, &planned.was).await?,
                },
                planned.was.name.clone(),
                planned.was.revision,
            )
        }
        ReviewChange::RoleDelete {
            role_kind,
            name,
            replace_with,
        } => {
            let planned = app
                .auth
                .check_role_delete(&person, *role_kind, name, replace_with.as_deref())
                .await?;
            let change = match &planned.replacement {
                Some(other) => Some((Shape::of(app, &planned.role)?, Shape::of(app, other)?)),
                None => None,
            };
            (
                Stored::RoleDelete {
                    change,
                    role_kind: *role_kind,
                    name: planned.role.name.clone(),
                    key: planned.role.key.clone(),
                    revision: planned.role.revision,
                    replacement: planned.replacement.as_ref().map(NotedRole::of),
                    reaches: reach_of(app, &planned.role).await?,
                },
                planned.role.name,
                planned.role.revision,
            )
        }
        ReviewChange::GroupRole { name, role } => {
            let group = group_named(app, name).await?;
            let given = app
                .auth
                .check_group_role(&person, group.id, role.as_deref())
                .await?;
            let was = role_of_group(app, &group).await?;
            let given = given.map(|row| NotedRole::of(&row));
            if was.as_ref() == given.as_ref().map(|role| &role.name) {
                return Err(bad(match &was {
                    Some(role) => format!(
                        "The group {} has the server role {} already.",
                        visible(name),
                        visible(role)
                    ),
                    None => format!("The group {} has no server role.", visible(name)),
                })
                .into());
            }
            let members = member_ids(app, &group).await?;
            (
                Stored::GroupRole {
                    name: name.clone(),
                    id: group.id.to_string(),
                    revision: group.revision,
                    was,
                    role: given.as_ref().map(|role| role.name.clone()),
                    role_key: given.as_ref().map(|role| role.key.clone()),
                    role_revision: given.and_then(|role| role.revision),
                    members: members.len() as u64,
                    member_ids: Some(members),
                },
                name.clone(),
                group.revision,
            )
        }
        _ => unreachable!(
            "only a change of an account, a group, a role, an integration, a backend or a node \
             comes here"
        ),
    };
    // Every one is strong: an account that cannot prove is told now, with
    // the command that makes the change.
    let of = (no_space(&stored), name, revision);
    keep(app, caller, sent, id, of, &[stored]).await
}

/// The role the review noted, if its name still stands for it: the same key
/// and, where one was noted, the same revision.
async fn role_as_noted(
    app: &App,
    kind: RoleKind,
    noted: &NotedRole,
) -> Result<Option<RoleRow>, Error> {
    Ok(noted.found(app.store.role_by_name(kind, &noted.name).await?))
}

/// Makes the one change of a review of an account or a group, as the person,
/// by the same calls the routes make, on the object as the review noted it.
async fn perform_admin(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    row: &Row,
    change: &Stored,
) -> Result<Done, Error> {
    let changed = |what: &str| {
        Error::new(
            ErrorCode::ReviewObjectChanged,
            format!(
                "{what} changed after this review was prepared, so the review makes nothing of \
                 what it shows. Prepare the change again.",
            ),
        )
    };
    let account = |what: &str| changed(&format!("The account {}", visible(what)));
    let group_gone = |what: &str| changed(&format!("The group {}", visible(what)));
    let role_gone = |what: &str| changed(&format!("The role {}", visible(what)));
    // The server role the review noted: the one the store has, never the one
    // this node's memory has under the name, which may be older. A review of
    // an older release noted no key.
    let noted_server_role =
        async |name: &str, key: &str, revision: Option<i64>| -> Result<StoredRole, Error> {
            if key.is_empty() {
                return Ok(server_role(app, name).await?.0);
            }
            let noted = NotedRole {
                name: name.to_owned(),
                key: key.to_owned(),
                revision,
            };
            role_as_noted(app, RoleKind::Server, &noted)
                .await?
                .and_then(|row| StoredRole::parse(&row.key))
                .ok_or_else(|| role_gone(name))
        };
    // Every space role a change names still stands for the one noted.
    let names_as_noted = async |names: &[NotedRole]| -> Result<(), Error> {
        for noted in names {
            if role_as_noted(app, RoleKind::Space, noted).await?.is_none() {
                return Err(role_gone(&noted.name));
            }
        }
        Ok(())
    };
    // The role was read as noted, and moved before it was written.
    let role_moved = |name: &str, e: Error| match e.code {
        ErrorCode::ConflictRevision | ErrorCode::RequestNotFound => role_gone(name),
        _ => e,
    };
    // The user the review noted, as it is now: the same id and revision.
    async fn user_as_noted(
        app: &App,
        name: &str,
        id: &str,
        revision: i64,
    ) -> Option<openseat_store::model::User> {
        app.store
            .user_by_name(name)
            .await
            .ok()
            .flatten()
            .filter(|u| u.id.to_string() == id && u.revision == revision)
    }
    // The person holds the permission of the change now (their role may have
    // changed since the review was prepared). A backend's state and a node's
    // drain ask nobody after this.
    for need in needs_of_stored(change) {
        if let ChangeNeed::Server(perm) = need {
            require_server(&person.subject(), perm)?;
        }
    }
    match change {
        Stored::UserCreate {
            name,
            email,
            role,
            role_key,
            role_revision,
        } => {
            if app.store.user_by_name(name).await?.is_some() {
                return Err(account(name));
            }
            let role = noted_server_role(role, role_key, *role_revision).await?;
            let made = app
                .auth
                .create_user(&person, name, email.as_deref(), role)
                .await?;
            Ok(Done::Password {
                user: made.user.name,
                password: made.password,
            })
        }
        Stored::UserRole {
            name,
            id,
            revision,
            role,
            role_key,
            role_revision,
            ..
        } => {
            let user = user_as_noted(app, name, id, *revision)
                .await
                .ok_or_else(|| account(name))?;
            let role = noted_server_role(role, role_key, *role_revision).await?;
            app.auth
                .update_user(
                    &person,
                    user.id,
                    *revision,
                    UserChange {
                        email: None,
                        role: Some(role),
                        disabled: None,
                    },
                )
                .await?;
            Ok(Done::Made)
        }
        Stored::UserDisable { name, id, revision } | Stored::UserEnable { name, id, revision } => {
            let user = user_as_noted(app, name, id, *revision)
                .await
                .ok_or_else(|| account(name))?;
            let (_, left) = app
                .auth
                .update_user_and_note(
                    &person,
                    user.id,
                    *revision,
                    UserChange {
                        email: None,
                        role: None,
                        disabled: Some(matches!(change, Stored::UserDisable { .. })),
                    },
                )
                .await?;
            Ok(match super::users::ownerless_out(left) {
                Some(left) => Done::Ownerless(left),
                None => Done::Made,
            })
        }
        Stored::UserResetPassword { name, id, revision } => {
            let user = user_as_noted(app, name, id, *revision)
                .await
                .ok_or_else(|| account(name))?;
            let reset = app.auth.reset_password(&person, user.id, *revision).await?;
            Ok(Done::Password {
                user: reset.user.name,
                password: reset.password,
            })
        }
        Stored::GroupCreate { name, members } => {
            if app.store.group_by_name(name).await?.is_some() {
                return Err(group_gone(name));
            }
            let ids = user_ids(app, members).await.map_err(|_| group_gone(name))?;
            app.auth.create_group(&person, name, &ids).await?;
            Ok(Done::Made)
        }
        Stored::GroupMembers {
            name,
            id,
            revision,
            was,
            members,
        } => {
            let group = app
                .store
                .group_by_name(name)
                .await?
                .filter(|g| g.id.to_string() == *id && g.revision == *revision)
                .ok_or_else(|| group_gone(name))?;
            if member_names(app, &group).await? != *was {
                return Err(group_gone(name));
            }
            let ids = user_ids(app, members).await.map_err(|_| group_gone(name))?;
            app.auth
                .update_group(&person, group.id, *revision, name, &ids)
                .await?;
            Ok(Done::Made)
        }
        Stored::GroupDelete {
            name,
            id,
            revision,
            members,
        } => {
            let group = app
                .store
                .group_by_name(name)
                .await?
                .filter(|g| g.id.to_string() == *id && g.revision == *revision)
                .ok_or_else(|| group_gone(name))?;
            if member_names(app, &group).await? != *members {
                return Err(group_gone(name));
            }
            app.auth.delete_group(&person, group.id, *revision).await?;
            Ok(Done::Made)
        }
        Stored::RoleCreate { role, names } => {
            if app
                .store
                .role_by_name(role.kind, &role.name)
                .await?
                .is_some()
            {
                return Err(role_gone(&role.name));
            }
            names_as_noted(names).await?;
            super::roles::make(app, &person, role)
                .await
                .map_err(|e| match e.code {
                    // Another role has the name now.
                    ErrorCode::ConflictNameTaken => role_gone(&role.name),
                    _ => e,
                })?;
            Ok(Done::Made)
        }
        Stored::RoleUpdate {
            role_kind,
            key,
            revision,
            update,
            was,
            names,
            ..
        } => {
            let noted = NotedRole {
                name: was.name.clone(),
                key: key.clone(),
                revision: Some(*revision),
            };
            role_as_noted(app, *role_kind, &noted)
                .await?
                .ok_or_else(|| role_gone(&was.name))?;
            names_as_noted(names).await?;
            let role = (*role_kind, was.name.as_str());
            super::roles::change(app, &person, role, Some(key), *revision, update)
                .await
                .map_err(|e| role_moved(&was.name, e))?;
            Ok(Done::Made)
        }
        Stored::RoleDelete {
            role_kind,
            name,
            key,
            revision,
            replacement,
            reaches,
            ..
        } => {
            let noted = NotedRole {
                name: name.clone(),
                key: key.clone(),
                revision: Some(*revision),
            };
            let row = role_as_noted(app, *role_kind, &noted)
                .await?
                .ok_or_else(|| role_gone(name))?;
            // What holds it moves and the tokens go: they are the ones the
            // page listed.
            if !reach_of(app, &row).await?.same_as(reaches) {
                return Err(changed(&format!(
                    "What holds or follows the role {}",
                    visible(name)
                )));
            }
            if let Some(other) = replacement
                && role_as_noted(app, *role_kind, other).await?.is_none()
            {
                return Err(role_gone(&other.name));
            }
            app.auth
                .delete_noted_role(
                    &person,
                    *role_kind,
                    name,
                    key,
                    *revision,
                    replacement.as_ref().map(|role| role.name.as_str()),
                )
                .await
                .map_err(|e| role_moved(name, e))?;
            Ok(Done::Made)
        }
        Stored::GroupRole {
            name,
            id,
            revision,
            was,
            role,
            role_key,
            role_revision,
            member_ids: noted_members,
            ..
        } => {
            let group = app
                .store
                .group_by_name(name)
                .await?
                .filter(|g| g.id.to_string() == *id && g.revision == *revision)
                .ok_or_else(|| group_gone(name))?;
            if role_of_group(app, &group).await? != *was {
                return Err(group_gone(name));
            }
            // Whom the change reaches: the members the page counted.
            if let Some(noted) = noted_members
                && member_ids(app, &group).await? != *noted
            {
                return Err(group_gone(name));
            }
            if let Some(role) = role {
                let key = role_key.as_deref().unwrap_or_default();
                noted_server_role(role, key, *role_revision).await?;
            }
            app.auth
                .set_group_role(&person, group.id, *revision, role.as_deref())
                .await
                .map_err(|e| match e.code {
                    ErrorCode::ConflictRevision => group_gone(name),
                    _ => e,
                })?;
            Ok(Done::Made)
        }
        Stored::IntegrationCreate { facts, sealed } => {
            let Some(value) = app.auth.open_review_value(&row.id, sealed) else {
                return Err(Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    "the client secret of this review cannot be opened",
                ));
            };
            super::integrations::create(
                State(app.clone()),
                Caller::of_person(app, person, ctx, &types::integrations::CREATE)
                    .map_err(error_of)?,
                Json(facts.with_secret(&value)),
            )
            .await
            .map_err(|e| match error_of(e) {
                // Another integration has the name now.
                e if e.code == ErrorCode::ConflictNameTaken => {
                    changed(&format!("The integration {}", visible(&facts.name)))
                }
                e => e,
            })?;
            Ok(Done::Made)
        }
        Stored::IntegrationUpdate {
            name,
            id,
            revision,
            display_name,
            sealed,
            scopes,
            ..
        } => {
            let client_secret = match sealed {
                Some(sealed) => {
                    let Some(value) = app.auth.open_review_value(&row.id, sealed) else {
                        return Err(Error::new(
                            ErrorCode::StorageDatabaseUnavailable,
                            "the client secret of this review cannot be opened",
                        ));
                    };
                    Some(Sensitive::new(value.to_string()))
                }
                None => None,
            };
            let noted = id
                .parse::<openseat_types::id::IntegrationId>()
                .map_err(|_| changed(&format!("The integration {}", visible(name))))?;
            super::integrations::update_expecting(
                app,
                &Caller::of_person(app, person, ctx, &types::integrations::UPDATE)
                    .map_err(error_of)?,
                name,
                &UpdateIntegration {
                    display_name: display_name.as_ref().map(|(_, new)| new.clone()),
                    client_secret,
                    scopes: scopes.as_ref().map(|(_, new)| new.clone()),
                },
                Some((noted, *revision)),
            )
            .await
            .map_err(|e| match error_of(e) {
                // The row changed between the read and the write.
                e if e.code == ErrorCode::ConflictRevision
                    || e.code == ErrorCode::IntegrationNotFound =>
                {
                    changed(&format!("The integration {}", visible(name)))
                }
                e => e,
            })?;
            Ok(Done::Made)
        }
        Stored::IntegrationDelete {
            name,
            id,
            revision,
            spaces,
            ..
        } => {
            let noted = id
                .parse::<openseat_types::id::IntegrationId>()
                .map_err(|_| changed(&format!("The integration {}", visible(name))))?;
            // Attachments and sources do not move the integration's
            // revision: the spaces that lose them are compared by name.
            if spaces_using(app, noted).await? != *spaces {
                return Err(changed(&format!(
                    "The spaces that use the integration {}",
                    visible(name)
                )));
            }
            super::integrations::delete_expecting(
                app,
                &Caller::of_person(app, person, ctx, &types::integrations::DELETE)
                    .map_err(error_of)?,
                name,
                Some((noted, *revision)),
            )
            .await
            .map_err(|e| match error_of(e) {
                e if e.code == ErrorCode::ConflictRevision
                    || e.code == ErrorCode::IntegrationNotFound =>
                {
                    changed(&format!("The integration {}", visible(name)))
                }
                e => e,
            })?;
            Ok(Done::Made)
        }
        Stored::BackendState {
            name,
            revision,
            was,
            state,
            ..
        } => {
            // The record as the review noted it (the same state, the same
            // revision) is checked under the backend's own lock.
            super::backends::apply_state(
                app,
                name,
                *state,
                person.user.id,
                Some((*revision, *was)),
            )
            .await
            .map_err(|e| {
                // A step that failed after the state was written: say so.
                let written =
                    e.0.detail
                        .as_ref()
                        .is_some_and(|d| d.get("state").is_some());
                let mut e = error_of(e);
                if written {
                    e = e.with_detail(serde_json::json!({ "state_written": true }));
                }
                e
            })?;
            Ok(Done::Made)
        }
        Stored::NodeDrain {
            name, id, deadline, ..
        } => {
            // The member the review noted: the same start, still active.
            // The drain is then the route's own, with its guards, and its
            // refusal is the route's; a change since is checked with the
            // write.
            let noted = openseat_store::model::NodeId(id.clone());
            super::nodes::drain_node(app, name, *deadline, Some(&noted))
                .await
                .map_err(error_of)?;
            Ok(Done::Made)
        }
        Stored::GalaxyMember { .. } | Stored::GalaxyBounds { .. } => {
            galaxies::perform(app, person, ctx, change).await
        }
        Stored::Volume {
            galaxy, act, of, ..
        } => volumes::perform(app, person, ctx, (galaxy, act, of.as_ref())).await,
        _ => {
            let _ = row;
            Err(Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                "a review of an account, a group, an integration or a backend holds another \
                 change",
            ))
        }
    }
}

/// The ids of the members a review noted, each of an account that still has
/// that name and that id: an account made again under a name is another.
async fn user_ids(app: &App, members: &[Who]) -> Result<Vec<openseat_types::id::UserId>, Error> {
    let mut ids = Vec::new();
    for who in members {
        let user = user_named(app, &who.name).await?;
        if user.id.to_string() != who.id {
            return Err(Error::new(
                ErrorCode::ReviewObjectChanged,
                "an account of the review was made again",
            ));
        }
        ids.push(user.id);
    }
    Ok(ids)
}

fn noted_integration(integration: &openseat_store::model::Integration) -> NotedIntegration {
    NotedIntegration {
        id: integration.id.to_string(),
        kind: format!("{:?}", integration.kind).to_lowercase(),
    }
}

/// After `wait`, empties the reviews that have run out by then: those, and
/// no other (DB-28 (3)); a review that still waits keeps its changes.
pub async fn empty_when_over(app: Arc<App>, wait: std::time::Duration) {
    tokio::time::sleep(wait).await;
    let _ = app.store.empty_expired_reviews(app.now()).await;
}

/// `GET /reviews/{id}`: only for the session that prepared it.
pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let Some(dashboard) = caller.p.dashboard else {
        return Err(review_required("only the dashboard's token reads a review").into());
    };
    // With the dashboard off no review is read (DB-26 (7)).
    super::refuse_with_dashboard_off(&app)?;
    let _ = app.store.empty_expired_reviews(app.now()).await;
    let row = app
        .store
        .review(&id)
        .await?
        .filter(|row| row.session_id == dashboard.session)
        .ok_or_else(|| super::not_found("review"))?;
    Ok(ok(&to_api(&row, app.now())?))
}

/// The changes of a stored review.
pub fn stored_of(row: &Row) -> Result<Vec<Stored>, Error> {
    serde_json::from_str(&row.changes).map_err(|_| {
        Error::new(
            ErrorCode::StorageDatabaseUnavailable,
            "a review's changes cannot be read",
        )
    })
}

/// The words of a rollback: what serves, what runs, which settings change and
/// how, and what follows from it.
#[allow(clippy::too_many_arguments)]
fn rollback_words(
    version: u32,
    was: Option<u32>,
    keep_settings: bool,
    shown: &[Shown],
    schedule: Option<&ScheduleMove>,
    space: RollbackSpace,
    renders: bool,
    following: bool,
    approval: &[String],
    by_owner: bool,
) -> String {
    let mut text = format!(
        "The space goes back to version {version}{}.",
        match was {
            Some(was) => format!(", which serves instead of version {was}"),
            None => String::new(),
        }
    );
    text.push_str(match space {
        RollbackSpace::Service => " The instances are replaced by those of that version.",
        RollbackSpace::Job | RollbackSpace::Document => {
            " The space runs the code of that version from now on; no instance is replaced."
        }
    });
    match (space, renders) {
        (RollbackSpace::Document, true) => text.push_str(
            " The version has no kept output, so it is rendered once first, as a deployment \
             would, and that output is served.",
        ),
        (RollbackSpace::Document | RollbackSpace::Job, false) => {
            text.push_str(" Its most recent kept output, if it has one, is served again.");
        }
        _ => {}
    }
    if keep_settings {
        text.push_str(" The space keeps the settings it has now.");
    } else if shown.is_empty() && schedule.is_none() {
        text.push_str(
            " The settings the version was deployed with come back; they are the settings the \
             space has now.",
        );
    } else {
        text.push_str(
            " The settings the version was deployed with come back, in place of the settings the \
             space has now.",
        );
        for s in shown {
            text.push_str(&format!(
                " The setting {} changes from {} to {}.",
                s.key, s.old, s.new
            ));
        }
        if let Some(moved) = schedule {
            text.push_str(&match (&moved.was, &moved.new) {
                (Some(was), Some(new)) => format!(
                    " The schedule changes from {} to {}.",
                    schedule_text(was),
                    schedule_text(new)
                ),
                (None, Some(new)) => {
                    format!(" The schedule {} is given.", schedule_text(new))
                }
                (Some(was), None) => {
                    format!(" The schedule {} is removed.", schedule_text(was))
                }
                (None, None) => String::new(),
            });
        }
    }
    if !approval.is_empty() {
        text.push_str(&format!(
            " The settings that come back change what the owner approved ({}). {}",
            approval
                .iter()
                .map(|k| visible(k))
                .collect::<Vec<_>>()
                .join(", "),
            if by_owner {
                "As the owner's change, the rollback approves the state it makes."
            } else {
                "The owner approves the state again before the integrations that act as the \
                 owner use it."
            }
        ));
    }
    if following {
        text.push_str(" The space follows its Git source now; following stops.");
    }
    text
}

/// The words of each change, as plain text: the page escapes them.
pub fn words(stored: &[Stored]) -> Vec<String> {
    let mut lines = Vec::new();
    for change in stored {
        match change {
            Stored::Settings {
                shown,
                self_access,
                self_access_was,
                ..
            } => {
                for s in shown {
                    lines.push(format!(
                        "The setting {} changes from {} to {}.",
                        s.key, s.old, s.new
                    ));
                }
                if let Some(on) = self_access {
                    let word = |on: &bool| if *on { "on" } else { "off" };
                    lines.push(format!(
                        "The space's access to its own state over its Hub socket is switched {} \
                         (it is {} now).",
                        word(on),
                        word(self_access_was)
                    ));
                }
            }
            Stored::Access { shown, .. }
            | Stored::GalaxyMember { shown, .. }
            | Stored::GalaxyBounds { shown, .. }
            | Stored::Volume { shown, .. }
            | Stored::VolumeMount { shown, .. }
            | Stored::SpaceMove { shown, .. } => lines.extend(shown.iter().cloned()),
            Stored::AddressAdd { value, domain } => lines.push(format!(
                "{} {} is added to the space.",
                if *domain {
                    "The custom domain"
                } else {
                    "The alias"
                },
                visible(value)
            )),
            Stored::AddressRemove { value } => lines.push(format!(
                "The address {} is taken off the space.",
                visible(value)
            )),
            Stored::AddressPrimary { value } => lines.push(format!(
                "The address {} becomes the one that names the space.",
                visible(value)
            )),
            Stored::IntegrationAttach {
                integration,
                attached_as,
                state,
                noted,
                changed,
            } => lines.push(format!(
                "The integration {} is attached to the space {}{}.{}",
                integration_text(integration, noted.as_ref()),
                match attached_as {
                    AttachedAs::Viewer => "for its viewers: each viewer connects their own account",
                    AttachedAs::Service => "as a service: the space acts with its own account",
                    AttachedAs::Owner => "for its owner: the space acts as its owner",
                },
                match state {
                    Some(state) => format!(", with the state {}", visible(state)),
                    None => String::new(),
                },
                if *attached_as == AttachedAs::Owner {
                    format!(" {}", approval_words(changed))
                } else {
                    String::new()
                }
            )),
            Stored::IntegrationDetach { integration, noted } => lines.push(format!(
                "The integration {} is detached from the space.",
                integration_text(integration, noted.as_ref())
            )),
            Stored::OwnerApprove { state, changed } => lines.push(format!(
                "The owner approves the whole state {} of the space for the integrations that \
                 its jobs use their token for. {}",
                visible(state),
                approval_words(changed)
            )),
            Stored::Rollback {
                version,
                was,
                keep_settings,
                shown,
                schedule,
                space,
                renders,
                following,
                approval,
                by_owner,
                ..
            } => lines.push(rollback_words(
                *version,
                *was,
                *keep_settings,
                shown,
                schedule.as_ref(),
                *space,
                *renders,
                *following,
                approval,
                *by_owner,
            )),
            Stored::DeleteSpace => lines.push(
                "The space is deleted, with its versions, its secrets, its data and its \
                 addresses. It cannot be brought back."
                    .to_owned(),
            ),
            Stored::SecretSet {
                name,
                force,
                replaces,
                ..
            } => {
                lines.push(format!(
                    "The secret {name} is {}. Its value is not shown here, and the space's \
                     instances receive it as an environment variable.{}",
                    if *replaces {
                        "given a new value, replacing the one it has"
                    } else {
                        "added, with a value"
                    },
                    instances(*force)
                ));
            }
            Stored::ScheduleSet { now, was, .. } => lines.push(match was {
                Some(was) => format!(
                    "The schedule changes from {} to {}. {SCHEDULE_LASTS}",
                    schedule_text(was),
                    schedule_text(now)
                ),
                None => format!(
                    "The space is given the schedule {}. {SCHEDULE_LASTS}",
                    schedule_text(now)
                ),
            }),
            Stored::ScheduleClear { was } => lines.push(format!(
                "The schedule {} is cleared, so the space no longer starts runs by itself. \
                 {SCHEDULE_LASTS}",
                schedule_text(was)
            )),
            Stored::SourceSet {
                integration,
                repository,
                git_ref,
                path,
                follow,
                noted,
                was,
            } => {
                let now = format!(
                    "the repository {} at {}, directory {}, through the integration {}",
                    visible(repository),
                    visible(git_ref),
                    visible(path),
                    integration_text(integration, noted.as_ref()),
                );
                let lead = match was {
                    Some(was) => format!(
                        "The Git source of the space changes from {} to {now}.",
                        source_text(was)
                    ),
                    None => format!("The space is given the Git source {now}."),
                };
                lines.push(format!(
                    "{lead} {} Deployments from the source run the code found there.",
                    if *follow {
                        "The space follows it: the Hub deploys whenever the ref moves, with the \
                         account of the person who agrees to this review."
                    } else {
                        "The space does not follow it: it is deployed from it by hand."
                    }
                ));
            }
            Stored::SourceClear { was } => lines.push(format!(
                "The Git source of the space, {}, is removed. The space can no longer be \
                 deployed from it, and it stops following it.",
                source_text(was)
            )),
            Stored::CacheClear {} => lines.push(
                "What earlier Rust builds of the space compiled is removed, for everybody. The \
                 next build compiles everything again. What serves goes on. A deployment that is \
                 under way is not stopped, and what it builds may still go live. Rolling back \
                 to an earlier version brings back what was built with the cache."
                    .to_owned(),
            ),
            Stored::SourceUnfollow { was } => lines.push(format!(
                "The space stops following its Git source, {}: the Hub no longer deploys when \
                 the ref moves. The space can still be deployed from the source by hand.",
                source_text(was)
            )),
            Stored::MailSet {
                on_success,
                on_failure,
                was_success,
                was_failure,
                ..
            } => lines.push(format!(
                "The mail about the space's runs changes. A run that succeeds is mailed to {} \
                 (to {} now). A run that fails, times out or is lost is mailed to {} (to {} \
                 now).",
                recipients_text(on_success),
                recipients_text(was_success),
                recipients_text(on_failure),
                recipients_text(was_failure),
            )),
            Stored::NotifyClear { space, host, .. } => lines.push(format!(
                "The notification of the space {} to {} is cleared. The Hub stops telling that \
                 host when a run or a deployment of the space ends, and the notifications \
                 still waiting to be sent are deleted. Setting one again is done with the \
                 command line.",
                visible(space),
                visible(host),
            )),
            Stored::SecretDelete {
                name,
                force,
                exists,
            } => {
                lines.push(format!(
                    "The secret {name} is deleted{}.{}",
                    if *exists {
                        ""
                    } else {
                        " (the space has none of this name now)"
                    },
                    instances(*force)
                ));
            }
            Stored::UserCreate {
                name, email, role, ..
            } => lines.push(format!(
                "The account {} is created with the role {}{}. It gets a one-time password, \
                 which the Hub shows once after you agree and keeps no copy of.",
                visible(name),
                visible(role),
                match email {
                    Some(email) => format!(" and the email address {}", visible(email)),
                    None => String::new(),
                }
            )),
            Stored::UserRole {
                name,
                id,
                was,
                role,
                ..
            } => lines.push(format!(
                "The role of the account {} (id {}) changes from {} to {}.",
                visible(name),
                visible(id),
                visible(was),
                visible(role)
            )),
            Stored::UserDisable { name, id, .. } => lines.push(format!(
                "The account {} (id {}) is disabled: it cannot sign in, and its sessions end.",
                visible(name),
                visible(id)
            )),
            Stored::UserEnable { name, id, .. } => lines.push(format!(
                "The account {} (id {}) is enabled: it can sign in again.",
                visible(name),
                visible(id)
            )),
            Stored::UserResetPassword { name, id, .. } => lines.push(format!(
                "The password of the account {} (id {}) is replaced by a one-time password, \
                 which the Hub shows once after you agree. Its sessions end and its API tokens \
                 are revoked.",
                visible(name),
                visible(id)
            )),
            Stored::GroupCreate { name, members } => lines.push(format!(
                "The group {} is created with {}.",
                visible(name),
                members_text(members)
            )),
            Stored::GroupMembers {
                name,
                id,
                was,
                members,
                ..
            } => {
                let added: Vec<Who> = members
                    .iter()
                    .filter(|m| !was.contains(m))
                    .cloned()
                    .collect();
                let removed: Vec<Who> = was
                    .iter()
                    .filter(|m| !members.contains(m))
                    .cloned()
                    .collect();
                if !added.is_empty() {
                    lines.push(format!(
                        "The group {} (id {}) gains {}.",
                        visible(name),
                        visible(id),
                        who_list(&added)
                    ));
                }
                if !removed.is_empty() {
                    lines.push(format!(
                        "The group {} (id {}) loses {}.",
                        visible(name),
                        visible(id),
                        who_list(&removed)
                    ));
                }
            }
            Stored::GroupDelete {
                name, id, members, ..
            } => lines.push(format!(
                "The group {} (id {}) is deleted, with its memberships and the access rules of \
                 spaces that name it. It has {} now.",
                visible(name),
                visible(id),
                members_text(members)
            )),
            Stored::RoleCreate { role, .. } => lines.extend(create_role_words(role)),
            Stored::RoleUpdate {
                role_kind,
                was,
                becomes,
                reaches,
                ..
            } => lines.extend(update_role_words(*role_kind, was, becomes, reaches)),
            Stored::RoleDelete {
                role_kind,
                name,
                replacement,
                reaches,
                change,
                ..
            } => lines.extend(delete_role_words(
                *role_kind,
                name,
                replacement.as_ref().map(|role| role.name.as_str()),
                reaches,
                change.as_ref(),
            )),
            Stored::GroupRole {
                name,
                was,
                role,
                members,
                ..
            } => lines.extend(group_role_words(
                name,
                was.as_deref(),
                role.as_deref(),
                *members,
            )),
            Stored::IntegrationCreate { facts, .. } => {
                lines.extend(create_integration_words(facts))
            }
            Stored::IntegrationUpdate {
                name,
                id,
                display_name,
                sealed,
                scopes,
                connections,
                ..
            } => {
                if let Some((was, new)) = display_name {
                    lines.push(format!(
                        "The display name of the integration {} (id {}) changes from {} to {}.",
                        visible(name),
                        visible(id),
                        visible(was),
                        visible(new)
                    ));
                }
                if sealed.is_some() {
                    lines.push(format!(
                        "The client secret of the integration {} (id {}) is replaced. The new \
                         secret is not shown; the page keeps it only until it is made.",
                        visible(name),
                        visible(id)
                    ));
                }
                if let Some((was, new)) = scopes {
                    lines.push(format!(
                        "The scopes of the integration {} (id {}) change from {} to {}. Each of \
                         its {} connection(s) must be made again by its user.",
                        visible(name),
                        visible(id),
                        scopes_text(was),
                        scopes_text(new),
                        connections
                    ));
                }
            }
            Stored::IntegrationDelete {
                name,
                id,
                template,
                integration_kind,
                connections,
                spaces,
                unnamed,
                ..
            } => lines.push(format!(
                "The integration {} (id {}; template: {}; kind: {}) is deleted, with its {} \
                 connection(s), the attachments of spaces to it, the grants given for them and \
                 the Git sources of spaces through it: {}. The service is asked to revoke the \
                 tokens of each connection.",
                visible(name),
                visible(id),
                template.as_str(),
                integration_kind.as_str(),
                connections,
                using_text(spaces, unnamed)
            )),
            Stored::BackendState {
                name,
                was,
                state,
                default,
                configured,
                spaces,
                instances,
                ..
            } => {
                lines.push(if was == state {
                    format!(
                        "The backend {} is {} already; this stops again what still runs on it.",
                        visible(name),
                        state.as_str()
                    )
                } else {
                    format!(
                        "The state of the backend {} changes from {} to {}.",
                        visible(name),
                        was.as_str(),
                        state.as_str()
                    )
                });
                lines.push(format!(
                    "It has {spaces} space(s) and runs {instances} instance(s) now{}{}.",
                    if *default {
                        "; it is the default backend"
                    } else {
                        ""
                    },
                    if *configured {
                        ""
                    } else {
                        "; it is not in the configuration"
                    }
                ));
                lines.push(
                    match state {
                        BackendState::Open => {
                            "It takes new spaces and runs its own; the instances of its spaces \
                             are given back if it was stopped."
                        }
                        BackendState::Closed => {
                            "It takes no new space; its spaces go on. The instances of its \
                             spaces are given back if it was stopped."
                        }
                        _ => {
                            "It starts nothing: its instances and runs are stopped, and its \
                             spaces are unavailable."
                        }
                    }
                    .to_owned(),
                );
            }
            Stored::NodeDrain {
                name,
                deadline,
                others_active,
                instances,
                ..
            } => {
                lines.push(format!(
                    "The node {} is drained: it leaves the balancer, its instances end as \
                     others take their place, and no new work starts there.",
                    visible(name)
                ));
                lines.push(match instances {
                    Some(n) => format!(
                        "{others_active} other node(s) are active now; this one runs {n} \
                         instance(s)."
                    ),
                    None => format!("{others_active} other node(s) are active now."),
                });
                lines.push(match deadline {
                    Some(after) => {
                        format!("What is still running on it {after} after you agree is stopped.")
                    }
                    None => "There is no deadline: the node waits for what runs on it to end, \
                         without end."
                        .to_owned(),
                });
                lines.push(
                    "There is no way back: a drained node is stopped and started again as a \
                     new member."
                        .to_owned(),
                );
            }
        }
    }
    lines
}

/// Whether the error is of a change of a volume whose quota was stored before
/// the rest was refused.
fn quota_made(error: &Error) -> bool {
    let detail = error.detail.as_ref();
    detail.is_some_and(|d| d["quota_made"] == true)
}

/// What a change of an account, group, integration or backend that failed
/// made: nothing, unless a backend's state was written and a step after it
/// failed.
fn admin_failure(error: Error, words: Vec<String>) -> Failed {
    let written = error
        .detail
        .as_ref()
        .is_some_and(|d| d.get("state_written").is_some());
    if quota_made(&error) {
        return Failed {
            made: vec!["The quota of the volume was changed.".to_owned()],
            begun: Vec::new(),
            left: vec!["How many spaces may write to the volume.".to_owned()],
            error,
        };
    }
    if written {
        Failed {
            made: vec!["The state of the backend was written.".to_owned()],
            begun: Vec::new(),
            left: vec![
                "The change is incomplete: the instances and runs may still run, or the \
                 instances of its spaces are not all given back. Prepare a review to stop the \
                 backend again (a stopped backend can be stopped again), or use `openseat \
                 admin backends`."
                    .to_owned(),
            ],
            error,
        }
    } else {
        Failed {
            made: Vec::new(),
            begun: Vec::new(),
            left: words,
            error,
        }
    }
}

/// The names of the spaces that have the integration attached or a Git
/// source through it, sorted.
async fn spaces_using(
    app: &App,
    id: openseat_types::id::IntegrationId,
) -> Result<Vec<String>, Error> {
    let mut names = Vec::new();
    for space in app.store.list_spaces().await? {
        let attached = app
            .store
            .attachments(space.id)
            .await?
            .iter()
            .any(|a| a.integration_id == id);
        let sourced = app
            .store
            .source(space.id)
            .await?
            .is_some_and(|s| s.integration_id == id);
        if attached || sourced {
            names.push(space.name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// Those of the spaces that the person cannot open.
async fn not_opened(app: &App, person: &Principal, names: &[String]) -> Result<Vec<String>, Error> {
    let subject = person.subject();
    let mut out = Vec::new();
    for name in names {
        let opens = match app.store.space_by_name(name).await? {
            Some(space) => {
                let held = app.store.list_access_rules(space.id).await?;
                rules::space_permissions(&subject, &rules::SpaceAccess::of(&space, &held))
                    .contains(Perm::SpaceOpen)
            }
            None => false,
        };
        if !opens {
            out.push(name.clone());
        }
    }
    Ok(out)
}

/// The spaces that use an integration: those the person can open by name,
/// the others as a number.
fn using_text(spaces: &[String], unnamed: &[String]) -> String {
    let named: Vec<String> = spaces
        .iter()
        .filter(|name| !unnamed.contains(name))
        .map(|name| visible(name))
        .collect();
    let named = (!named.is_empty()).then(|| format!("the spaces {}", named.join(", ")));
    let others = (!unnamed.is_empty())
        .then(|| format!("{} you cannot open", count(unnamed.len() as u64, "space")));
    match (named, others) {
        (Some(named), Some(others)) => format!("{named} and {others}"),
        (Some(one), None) | (None, Some(one)) => one,
        (None, None) => "no space uses it".to_owned(),
    }
}

fn scopes_text(scopes: &[String]) -> String {
    if scopes.is_empty() {
        "none".to_owned()
    } else {
        scopes
            .iter()
            .map(|s| visible(s))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The lines of a new integration: what it is and where it points. The client
/// secret is not among them, and not in `facts`.
fn create_integration_words(facts: &IntegrationFacts) -> Vec<String> {
    let mut lines = vec![format!(
        "The integration {} is registered: template {}, kind {}, client id {}{}.",
        visible(&facts.name),
        facts.template.as_str(),
        facts.integration_kind.as_str(),
        visible(&facts.client_id),
        match &facts.display_name {
            Some(display) => format!(", display name {}", visible(display)),
            None => String::new(),
        }
    )];
    let addresses: Vec<String> = [
        ("base address", &facts.base_url),
        ("authorize address", &facts.authorize_url),
        ("token address", &facts.token_url),
        ("user-info address", &facts.userinfo_url),
        ("revoke address", &facts.revoke_url),
        ("account id field", &facts.account_id_field),
        ("account name field", &facts.account_name_field),
    ]
    .into_iter()
    .filter_map(|(what, value)| value.as_ref().map(|v| format!("{what} {}", visible(v))))
    .collect();
    if !addresses.is_empty() {
        lines.push(format!(
            "It talks to the service at: {}.",
            addresses.join("; ")
        ));
    }
    lines.push(format!("Its scopes: {}.", scopes_text(&facts.scopes)));
    lines.push(
        "Its client secret is stored sealed and is not shown here or anywhere after it is \
         made."
            .to_owned(),
    );
    lines
}

/// "1 space", "2 spaces".
fn count(n: u64, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// A permission by its name, with what it lets one do.
fn permission_text(name: &str) -> String {
    match CATALOGUE.iter().find(|entry| entry.name == name) {
        Some(entry) => format!("{}: {}", entry.name, entry.description),
        None => format!("{}.", visible(name)),
    }
}

/// A server role's reach: the space role that bounds what it lets an account
/// hold in a space, or `*`.
fn reach_text(reach: Option<&str>) -> String {
    match reach {
        Some("*") => "every space role".to_owned(),
        Some(name) => format!("the space role {}", visible(name)),
        None => "no space role".to_owned(),
    }
}

fn every_space_text(every_space: Option<&str>) -> String {
    match every_space {
        Some(name) => format!("the space role {}", visible(name)),
        None => "none".to_owned(),
    }
}

/// The tokens by label and account, and how many more there are than the
/// review lists.
fn followers_text(reaches: &Reach) -> String {
    let mut text = reaches
        .followers
        .iter()
        .map(|f| format!("{} of {}", visible(&f.label), visible(&f.user)))
        .collect::<Vec<_>>()
        .join(", ");
    let more = reaches
        .tokens
        .saturating_sub(reaches.followers.len() as u64);
    if more > 0 {
        text.push_str(&format!(", and {more} more"));
    }
    text
}

/// What holds a role: "2 accounts, 0 groups, 3 access rules in 1 space", and
/// for a galaxy role "3 members in 2 galaxies".
fn held_text(kind: RoleKind, reaches: &Reach) -> String {
    if kind == RoleKind::Galaxy {
        let galaxies = match reaches.galaxies {
            1 => "1 galaxy".to_owned(),
            n => format!("{n} galaxies"),
        };
        return format!("{} in {galaxies}", count(reaches.members, "member"));
    }
    format!(
        "{}, {}, {} in {}",
        count(reaches.users, "account"),
        count(reaches.groups, "group"),
        count(reaches.rules, "access rule"),
        count(reaches.spaces, "space")
    )
}

/// "The server role a", "The server roles a, b": those that name a space
/// role; `None` without one.
fn named_by_text(reaches: &Reach) -> Option<String> {
    let names: Vec<String> = reaches.named_by.iter().map(|(n, _)| visible(n)).collect();
    match names.len() {
        0 => None,
        1 => Some(format!("The server role {} names", names[0])),
        _ => Some(format!("The server roles {} name", names.join(", "))),
    }
}

fn create_role_words(role: &CreateRole) -> Vec<String> {
    let kind = types::roles::kind_word(role.kind);
    let mut lines = vec![format!(
        "The {kind} role {} is created.",
        visible(&role.name)
    )];
    if !role.description.is_empty() {
        lines.push(format!("Its description: {}", visible(&role.description)));
    }
    if role.permissions.is_empty() {
        lines.push("It holds no permission of the Hub.".to_owned());
    }
    for name in &role.permissions {
        lines.push(format!("It holds {}", permission_text(name)));
    }
    if role.kind == RoleKind::Server {
        lines.push(format!(
            "Its reach is {}: in a space, an account with this role holds no more than that.",
            reach_text(role.reach.as_deref())
        ));
        lines.push(match role.every_space.as_deref() {
            Some(name) => format!(
                "It gives the space role {} in every space, private ones too.",
                visible(name)
            ),
            None => "It gives no role in every space.".to_owned(),
        });
    }
    if role.kind == RoleKind::Galaxy {
        lines.push(match role.space_role.as_deref() {
            Some(name) => format!(
                "It gives the space role {} in every space of the galaxy, private ones too.",
                visible(name)
            ),
            None => "It gives no role in the spaces of the galaxy.".to_owned(),
        });
    }
    lines
}

/// Whose permissions change: a role's, or those of the holders of a role
/// that another one replaces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Whose {
    Role,
    Holders,
}

/// What a role holds after a change and not before, and the other way
/// round, with its reach and the role it gives in every space.
fn gains_and_losses(whose: Whose, was: &Shape, becomes: &Shape) -> Vec<String> {
    let (gains, loses, reach, gives) = match whose {
        Whose::Role => ("It gains", "It loses", "Its reach", "The role it gives"),
        Whose::Holders => ("They gain", "They lose", "Their reach", "The role they get"),
    };
    let mut lines = Vec::new();
    for name in &becomes.permissions {
        if !was.permissions.contains(name) {
            lines.push(format!("{gains} {}", permission_text(name)));
        }
    }
    for name in &was.permissions {
        if !becomes.permissions.contains(name) {
            lines.push(format!("{loses} {}", permission_text(name)));
        }
    }
    if was.reach != becomes.reach {
        lines.push(format!(
            "{reach} changes from {} to {}.",
            reach_text(was.reach.as_deref()),
            reach_text(becomes.reach.as_deref())
        ));
    }
    if was.every_space != becomes.every_space {
        lines.push(format!(
            "{gives} in every space changes from {} to {}.",
            every_space_text(was.every_space.as_deref()),
            every_space_text(becomes.every_space.as_deref())
        ));
    }
    if was.space_role != becomes.space_role {
        lines.push(format!(
            "{gives} in every space of the galaxy changes from {} to {}.",
            every_space_text(was.space_role.as_deref()),
            every_space_text(becomes.space_role.as_deref())
        ));
    }
    lines
}

fn update_role_words(
    role_kind: RoleKind,
    was: &Shape,
    becomes: &Shape,
    reaches: &Reach,
) -> Vec<String> {
    let kind = types::roles::kind_word(role_kind);
    let mut lines = vec![format!("The {kind} role {} changes.", visible(&was.name))];
    if was.name != becomes.name {
        lines.push(format!(
            "Its name changes from {} to {}.",
            visible(&was.name),
            visible(&becomes.name)
        ));
    }
    if was.description != becomes.description {
        let text = |description: &str| {
            if description.is_empty() {
                "none".to_owned()
            } else {
                format!("\u{201c}{}\u{201d}", visible(description))
            }
        };
        lines.push(format!(
            "Its description changes from {} to {}.",
            text(&was.description),
            text(&becomes.description)
        ));
    }
    lines.extend(gains_and_losses(Whose::Role, was, becomes));
    lines.push(format!("It reaches {}.", held_text(role_kind, reaches)));
    // No token follows a galaxy role.
    if role_kind != RoleKind::Galaxy {
        lines.push(match reaches.tokens {
            0 => "No token follows it.".to_owned(),
            1 => format!("1 token follows it: {}.", followers_text(reaches)),
            n => format!("{n} tokens follow it: {}.", followers_text(reaches)),
        });
    }
    if let Some(who) = named_by_text(reaches) {
        lines.push(format!(
            "{who} it, as the reach or as the role given in every space: this changes what an \
             account with a role of these holds."
        ));
    }
    if !reaches.given_by.is_empty() {
        let names: Vec<String> = reaches.given_by.iter().map(|(n, _)| visible(n)).collect();
        lines.push(format!(
            "The galaxy role{} {} in every space of the galaxy: this changes what the members \
             with {} hold there.",
            if names.len() == 1 { "" } else { "s" },
            if names.len() == 1 {
                format!("{} gives it", names[0])
            } else {
                format!("{} give it", names.join(", "))
            },
            if names.len() == 1 {
                "this role"
            } else {
                "one of these"
            },
        ));
    }
    if let Some(open) = reaches.open_spaces {
        lines.push(format!(
            "{} open to all users or to everyone {} this role.",
            count(open, "space"),
            if open == 1 { "gives" } else { "give" }
        ));
    }
    lines
}

fn delete_role_words(
    role_kind: RoleKind,
    name: &str,
    replacement: Option<&str>,
    reaches: &Reach,
    change: Option<&(Shape, Shape)>,
) -> Vec<String> {
    let kind = types::roles::kind_word(role_kind);
    let mut lines = vec![format!("The {kind} role {} is deleted.", visible(name))];
    let held = reaches.users + reaches.groups + reaches.rules + reaches.members > 0;
    lines.push(match replacement {
        Some(other) if held => format!(
            "The {kind} role {} takes its place: {} move to it.",
            visible(other),
            held_text(role_kind, reaches)
        ),
        _ if role_kind == RoleKind::Galaxy => "No member of a galaxy holds it.".to_owned(),
        _ => "No account, group or access rule holds it.".to_owned(),
    });
    // A replacement may widen what the holders have: it is shown (AC-20).
    if held && let Some((was, becomes)) = change {
        lines.extend(gains_and_losses(Whose::Holders, was, becomes));
        if role_kind == RoleKind::Server && becomes.name == "admin" {
            lines.push(
                "Every account, and every member of a group, that holds it becomes an \
                 administrator."
                    .to_owned(),
            );
        }
    }
    if role_kind != RoleKind::Galaxy {
        lines.push(match reaches.tokens {
            0 => "No token follows it, so none is revoked.".to_owned(),
            1 => format!("This 1 token is revoked: {}.", followers_text(reaches)),
            n => format!("These {n} tokens are revoked: {}.", followers_text(reaches)),
        });
    }
    lines
}

fn group_role_words(
    name: &str,
    was: Option<&str>,
    role: Option<&str>,
    members: u64,
) -> Vec<String> {
    let mut lines = vec![match (was, role) {
        (None, Some(role)) => format!(
            "The group {} gets the server role {}.",
            visible(name),
            visible(role)
        ),
        (Some(was), Some(role)) => format!(
            "The server role of the group {} changes from {} to {}.",
            visible(name),
            visible(was),
            visible(role)
        ),
        (was, None) => format!(
            "The group {} loses the server role {}.",
            visible(name),
            visible(was.unwrap_or_default())
        ),
    }];
    let its = match members {
        1 => "Its 1 member".to_owned(),
        n => format!("Its {n} members"),
    };
    lines.push(match (members, role) {
        (0, _) => "It has no member now.".to_owned(),
        (1, Some(_)) => format!("{its} holds it at once."),
        (_, Some(_)) => format!("{its} hold it at once."),
        (1, None) => format!("{its} loses it at once."),
        (_, None) => format!("{its} lose it at once."),
    });
    if role == Some("admin") {
        lines.push("Every member becomes an administrator.".to_owned());
    }
    lines
}

fn members_text(members: &[Who]) -> String {
    if members.is_empty() {
        "no members".to_owned()
    } else {
        format!("the members {}", who_list(members))
    }
}

/// An integration as the page names it: by name, kind and id.
fn integration_text(name: &str, noted: Option<&NotedIntegration>) -> String {
    match noted {
        Some(n) => format!(
            "{} (kind: {}; id: {})",
            visible(name),
            visible(&n.kind),
            n.id
        ),
        None => visible(name),
    }
}

/// What changed in the space since the owner last approved its state, in
/// words: which part, by whom, the version's number, the names (never
/// values) (DB-30 (2)).
fn approval_words(changed: &[StateChange]) -> String {
    if changed.is_empty() {
        return "Nothing has changed since the owner last approved it.".to_owned();
    }
    let parts: Vec<String> = changed
        .iter()
        .map(|c| {
            let what = match c.part.as_str() {
                "version" => match c.version {
                    Some(number) => format!("the active version, now number {number}"),
                    None => "the active version".to_owned(),
                },
                "settings" => "the settings".to_owned(),
                "secrets" => "the secrets".to_owned(),
                "backend" => match &c.approved_backend {
                    Some(was) => format!("the backend (the owner approved {})", visible(was)),
                    None => "the backend (none was approved)".to_owned(),
                },
                other => visible(other),
            };
            let names = if c.names.is_empty() {
                String::new()
            } else {
                format!(
                    ": {}",
                    c.names
                        .iter()
                        .map(|n| visible(n))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let by = match (&c.by, &c.at) {
                (Some(by), Some(at)) => format!(" (last changed by {} at {at})", visible(by)),
                (Some(by), None) => format!(" (last changed by {})", visible(by)),
                _ => " (who changed it is not known)".to_owned(),
            };
            format!("{what}{names}{by}")
        })
        .collect();
    format!(
        "Changed since the owner last approved: {}.",
        parts.join("; ")
    )
}

/// The parts of the space's state that changed since the owner's approval,
/// for the state the person saw; refused when that is not the current one.
async fn approval_state(
    app: &App,
    space: &openseat_store::model::Space,
    state: &str,
) -> Result<Vec<StateChange>, super::ApiError> {
    let hub = app.store.space_hub(space.id).await?;
    let seen = super::attachments::approval_out(app, &hub.approved, space).await?;
    if state != seen.current_state {
        return Err(super::attachments::stale_state(space, &seen));
    }
    Ok(seen.changed)
}

fn instances(force: bool) -> &'static str {
    if force {
        " The instances are replaced at once, without waiting for new ones to be ready."
    } else {
        ""
    }
}

/// Whether an error with this code says nothing of whether the change was
/// made: the Hub or its database stopped in the middle of it.
fn may_have_been_made(code: &str) -> bool {
    code == ErrorCode::StorageDatabaseUnavailable.as_str()
        || code == ErrorCode::DeployInterrupted.as_str()
}

/// Why a review stopped, and what it made before: the page and the answer
/// say both (DB-26 (5)).
#[derive(Debug)]
pub struct Failed {
    pub error: Error,
    /// The lines of the changes made, in words.
    pub made: Vec<String>,
    /// The lines of the changes the deployer took and has not yet made.
    pub begun: Vec<String>,
    /// The lines of the changes not made, in words.
    pub left: Vec<String>,
}

impl Failed {
    /// Whether nobody knows if what was left was made too. An error may know
    /// it better than its code does.
    fn is_unknown(&self) -> bool {
        let detail = self.error.detail.as_ref();
        may_have_been_made(self.error.code.as_str()) && detail.is_none_or(|d| d["made"] != false)
    }

    /// What is recorded: the code, then how many of how many lines were made
    /// (a change only begun is not made), with a `+` where there may be more.
    pub fn outcome(&self) -> String {
        format!(
            "{} {}{}/{}",
            self.error.code.as_str(),
            self.made.len(),
            if self.is_unknown() { "+" } else { "" },
            self.made.len() + self.begun.len() + self.left.len()
        )
    }

    /// The page's words on what was and was not made.
    pub fn lines(&self) -> String {
        let say = |list: &[String]| {
            if list.is_empty() {
                "nothing".to_owned()
            } else {
                list.join(" ")
            }
        };
        let begun = if self.begun.is_empty() {
            String::new()
        } else {
            format!(
                ". Taken by the Hub and being made, not yet made: {}",
                say(&self.begun)
            )
        };
        let made = say(&self.made);
        let made = made.trim_end_matches('.');
        let left = say(&self.left);
        if self.is_unknown() {
            return format!(
                "Made before it stopped: {made}{begun}. It is not known whether these were made; \
                 look before you prepare them again: {left}"
            );
        }
        format!("Made before it stopped: {made}{begun}. Not made: {left}")
    }
}

/// Whether the person holds more by their server roles than their own access
/// and signed in too long ago for it. A proof given for this review (a strong
/// one) counts as a fresh sign-in.
async fn lapsed(app: &App, person: &Principal, row: &Row, strong: bool) -> Result<bool, Error> {
    if strong || !rules::beyond_limited(&person.subject()) {
        return Ok(false);
    }
    let now = app.now();
    let session = app.store.session(row.session_id).await?;
    let fresh = session.and_then(|s| s.signed_in_at).is_some_and(|at| {
        at <= now + 60_000 && now - at <= openseat_auth::dashboard::FRESH_SIGN_IN
    });
    Ok(!fresh)
}

/// Makes the changes of a review that was used, as `person`, by their
/// session (DB-26 (2), (3), (5)):
///
/// 1. the space must be the same one, and the names of its secrets that the
///    review touches must be as the review noted them; if not, nothing is
///    done;
/// 2. the settings of the review are made as **one** update, conditional on
///    the revision the space had when the review was prepared: the update's
///    own transaction is the check, so no value of a setting the review did
///    not show is written, and nothing is made if another person changed
///    the space;
/// 3. then each secret, in order, by the handler of its ordinary route; the
///    first refusal ends the review, and the answer says what was made.
pub async fn perform(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    row: &Row,
    proof: Option<&ReviewProof>,
) -> Result<Done, Failed> {
    performed(app, person, ctx, row, proof, strength_of).await
}

/// [`perform`], with the strength of the changes as `strength_of` says it: for
/// the tests alone, so no release build has it.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub async fn perform_at(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    row: &Row,
    proof: Option<&ReviewProof>,
    strength_of: fn(&[Stored]) -> Strength,
) -> Result<Done, Failed> {
    performed(app, person, ctx, row, proof, strength_of).await
}

async fn performed(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    row: &Row,
    proof: Option<&ReviewProof>,
    strength_of: fn(&[Stored]) -> Strength,
) -> Result<Done, Failed> {
    let stored = stored_of(row).map_err(|error| Failed {
        error,
        made: Vec::new(),
        begun: Vec::new(),
        left: Vec::new(),
    })?;
    // The lines the person was shown, by change: the counts are of lines
    // (DB-28 (4)).
    let lines: Vec<Vec<String>> = stored
        .iter()
        .map(|change| words(std::slice::from_ref(change)))
        .collect();
    if stored.is_empty() {
        // A review whose changes were emptied (it ran out, or the Hub
        // stopped) makes nothing, and does not say it did.
        return Err(Failed {
            error: Error::new(
                ErrorCode::ReviewExpired,
                "This review holds no changes any more: it ran out. Nothing was changed.",
            ),
            made: Vec::new(),
            begun: Vec::new(),
            left: Vec::new(),
        });
    }
    // What came of each change so far: made, only begun (the deployer took
    // it and is making it), or not yet taken.
    let stopped_with = |error: Error, taken: &[Taken]| {
        let of = |wanted: Taken| -> Vec<String> {
            lines
                .iter()
                .enumerate()
                .filter(|(i, _)| taken.get(*i).copied().unwrap_or(Taken::No) == wanted)
                .flat_map(|(_, l)| l.iter().cloned())
                .collect()
        };
        Failed {
            error,
            made: of(Taken::Made),
            begun: of(Taken::Begun),
            left: of(Taken::No),
        }
    };
    // A strong review is made only with a proof, for this review: its
    // handlers ask for a sign-in in person that the review stands for, and
    // nothing is written to the session or the token (DB-5).
    let strong = strength_of(&stored) == Strength::Strong;
    let person = match (strong, proof) {
        (false, _) => person,
        (true, Some(proof)) => person.with_review_proof(proof, app.now()),
        (true, None) => {
            return Err(Failed {
                error: Error::new(
                    ErrorCode::AuthRecentSigninRequired,
                    "this review needs the proof of who you are, which was not given",
                ),
                made: Vec::new(),
                begun: Vec::new(),
                left: lines.concat(),
            });
        }
    };
    let stopped = |error: Error, _made: usize| stopped_with(error, &[]);
    // What a server role gives beyond an account's own access counts only
    // within fifteen minutes of a sign-in by proof (DB-25 (3)); the time may
    // have run out between preparing the review and agreeing to it. It is
    // asked of every review before anything is made.
    let lapsed = lapsed(app, &person, row, strong)
        .await
        .map_err(|e| stopped(e, 0))?;
    // What is no permission in the space cannot be compared with what the
    // account has there: it is refused, and never left out.
    let needs = stored.iter().flat_map(needs_of_stored);
    let beyond_the_space = needs.map(ChangeNeed::in_space).any(|perm| perm.is_none());
    if lapsed && (stored[0].object().is_some() || beyond_the_space) {
        return Err(stopped(
            Error::new(
                ErrorCode::AuthFreshSigninRequired,
                "This change needs a sign-in within the last 15 minutes. Sign in again and \
                 prepare the change again. Nothing was changed.",
            ),
            0,
        ));
    }
    // A change of an account or a group is the only change of its review,
    // made as the person on the object as the review noted it.
    if stored.len() == 1 && stored[0].object().is_some() {
        return perform_admin(app, person, ctx, row, &stored[0])
            .await
            .map_err(|error| admin_failure(error, lines.concat()));
    }
    let changed = |what: &str| {
        Error::new(
            ErrorCode::ReviewObjectChanged,
            format!(
                "{what} changed after this review was prepared, so the review makes nothing of \
                 what it shows. Prepare the change again.",
            ),
        )
    };
    let space = app
        .store
        .space_by_name(&row.space_name)
        .await
        .map_err(|e| stopped(e.into(), 0))?
        .filter(|space| space.id == row.space_id)
        .ok_or_else(|| {
            stopped(
                changed(&format!("The space {}", visible(&row.space_name))),
                0,
            )
        })?;
    // After those fifteen minutes the person has no more in the space than
    // their own account has.
    if lapsed {
        let stored_rules = app
            .store
            .list_access_rules(space.id)
            .await
            .map_err(|e| stopped(e.into(), 0))?;
        let access = rules::SpaceAccess::of(&space, &stored_rules);
        let held = rules::space_permissions(&rules::limited(&person.subject()), &access);
        if !needed_in_space(&stored).all(|perm| held.contains(perm)) {
            return Err(stopped(
                Error::new(
                    ErrorCode::AuthFreshSigninRequired,
                    "An administrator reaches a space that is not their own only after a \
                     sign-in within the last 15 minutes. Sign in again and prepare the \
                     change again. Nothing was changed.",
                ),
                0,
            ));
        }
    }
    // The secrets it touches are as they were when the review was shown.
    let names: Vec<String> = app
        .store
        .list_secrets(space.id)
        .await
        .map_err(|e| stopped(e.into(), 0))?
        .into_iter()
        .map(|s| s.name)
        .collect();
    for change in &stored {
        let moved = match change {
            Stored::SecretSet { name, replaces, .. } => names.contains(name) != *replaces,
            Stored::SecretDelete { name, exists, .. } => names.contains(name) != *exists,
            _ => false,
        };
        if moved {
            return Err(stopped(
                changed(&format!(
                    "The secrets of the space {}",
                    visible(&row.space_name)
                )),
                0,
            ));
        }
    }
    // A name that stands for another id than the review showed refuses it
    // (DB-30 (3)).
    for change in &stored {
        match change {
            Stored::Access { noted, .. } => {
                for n in noted {
                    let now = principal_id(app, n.kind, &n.name)
                        .await
                        .map_err(|e| stopped(error_of(e), 0))?;
                    if now.as_deref() != Some(n.id.as_str()) {
                        return Err(stopped(
                            changed(&format!(
                                "The account the name {} stood for",
                                visible(&n.name)
                            )),
                            0,
                        ));
                    }
                }
            }
            Stored::IntegrationAttach {
                integration,
                noted: Some(n),
                ..
            }
            | Stored::IntegrationDetach {
                integration,
                noted: Some(n),
            }
            | Stored::SourceSet {
                integration,
                noted: Some(n),
                ..
            } => {
                let now = app
                    .store
                    .integration_by_name(integration)
                    .await
                    .map_err(|e| stopped(e.into(), 0))?;
                if now.map(|i| i.id.to_string()).as_deref() != Some(n.id.as_str()) {
                    return Err(stopped(
                        changed(&format!(
                            "The integration the name {} stood for",
                            visible(integration)
                        )),
                        0,
                    ));
                }
            }
            _ => {}
        }
    }
    // The source and the mail settings are as they were when the review was
    // shown: what the words give as old is what they are now.
    for change in &stored {
        let (was, current) = match change {
            Stored::SourceSet { was, .. } => (
                was.clone(),
                source_facts(app, &space)
                    .await
                    .map_err(|e| stopped(error_of(e), 0))?,
            ),
            Stored::SourceClear { was } | Stored::SourceUnfollow { was } => (
                Some(was.clone()),
                source_facts(app, &space)
                    .await
                    .map_err(|e| stopped(error_of(e), 0))?,
            ),
            Stored::NotifyClear {
                host,
                revision,
                created_at,
                ..
            } => {
                let moved = || {
                    changed(&format!(
                        "The notification of the space {}",
                        visible(&row.space_name)
                    ))
                };
                let made = app.store.notify(space.id).await.ok().flatten();
                match app.deployer.notify_settings(space.id).await {
                    Ok(n)
                        if n.host == *host
                            && n.revision == *revision
                            && made.is_some_and(|m| m.created_at == *created_at) => {}
                    Ok(_) => return Err(stopped(moved(), 0)),
                    Err(e) if e.code == ErrorCode::NotifyNotSet => {
                        return Err(stopped(moved(), 0));
                    }
                    Err(e) => return Err(stopped(e, 0)),
                }
                continue;
            }
            Stored::MailSet {
                was_success,
                was_failure,
                ..
            } => {
                let now = app
                    .deployer
                    .mail_settings(space.id)
                    .await
                    .map_err(|e| stopped(e, 0))?;
                if now.on_success != *was_success || now.on_failure != *was_failure {
                    return Err(stopped(
                        changed(&format!(
                            "The mail settings of the space {}",
                            visible(&row.space_name)
                        )),
                        0,
                    ));
                }
                continue;
            }
            _ => continue,
        };
        if was != current {
            return Err(stopped(
                changed(&format!(
                    "The Git source of the space {}",
                    visible(&row.space_name)
                )),
                0,
            ));
        }
    }
    // A rollback is made on the versions as the review showed them: the number
    // still stands for that version, and the one that serves is the one the
    // words give as the old.
    for change in &stored {
        if let Stored::Rollback {
            version,
            version_id,
            was_id,
            ..
        } = change
        {
            let target = app
                .store
                .version_by_number(space.id, i64::from(*version))
                .await
                .map_err(|e| stopped(e.into(), 0))?;
            let serves = space.active_version_id.map(|id| id.to_string());
            if target.map(|v| v.id.to_string()).as_ref() != Some(version_id) || serves != *was_id {
                return Err(stopped(
                    changed(&format!(
                        "The versions of the space {}",
                        visible(&row.space_name)
                    )),
                    0,
                ));
            }
        }
    }
    // A strong review is made on the space as it was shown: the access, the
    // addresses and the integrations it names are those of that revision.
    if strong && space.revision != row.space_revision {
        return Err(stopped(
            changed(&format!("The space {}", visible(&row.space_name))),
            0,
        ));
    }
    let mut taken: Vec<Taken> = Vec::new();
    let mut following: Vec<ChangeId> = Vec::new();
    for change in stored {
        // The caller is checked as the route of the change is: its row names
        // what it needs.
        let made = match route_of(&change) {
            Some(route) => match Caller::of_person(app, person.clone(), ctx.clone(), route) {
                Ok(made) => Some(made),
                Err(error) => return Err(stopped_with(error_of(error), &taken)),
            },
            // A change of an account, a group, an integration or a backend
            // takes no caller: `perform_admin` makes it.
            None => None,
        };
        let caller = || {
            made.clone()
                .expect("a change of a space has the caller of its route")
        };
        let done = match change {
            Stored::Settings {
                settings,
                unset,
                self_access,
                ..
            } => super::spaces::update(
                State(app.clone()),
                caller(),
                Path(row.space_name.clone()),
                IfMatch(row.space_revision),
                Json(UpdateSpace {
                    settings,
                    unset,
                    self_access,
                    ..UpdateSpace::default()
                }),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if error.code == ErrorCode::ConflictRevision {
                    changed(&format!("The space {}", visible(&row.space_name)))
                } else {
                    error
                }
            }),
            Stored::Access {
                visibility,
                rules,
                end_bound,
                noted,
                ..
            } => super::access::put_noting(
                app,
                &caller(),
                &row.space_name,
                row.space_revision,
                PutAccess {
                    visibility,
                    rules,
                    end_bound,
                },
                &noted,
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                match error.code {
                    ErrorCode::ConflictRevision => {
                        changed(&format!("The space {}", visible(&row.space_name)))
                    }
                    // A name now stands for another account (DB-31 (5)).
                    ErrorCode::ReviewObjectChanged => {
                        changed("An account a name of the review stood for")
                    }
                    _ => error,
                }
            }),
            Stored::AddressAdd { value, domain } => super::addresses::add(
                State(app.clone()),
                caller(),
                Path(row.space_name.clone()),
                Json(AddAddress {
                    value,
                    kind: domain.then_some(AddressKind::Domain),
                }),
            )
            .await
            .map_err(error_of),
            Stored::AddressRemove { value } => super::addresses::remove(
                State(app.clone()),
                caller(),
                Path((row.space_name.clone(), value)),
            )
            .await
            .map_err(error_of),
            Stored::AddressPrimary { value } => super::addresses::set_primary(
                State(app.clone()),
                caller(),
                Path((row.space_name.clone(), value)),
            )
            .await
            .map_err(error_of),
            Stored::IntegrationAttach {
                integration,
                attached_as,
                state,
                noted,
                ..
            } => super::attachments::attach_noting(
                app.clone(),
                caller(),
                row.space_name.clone(),
                integration.clone(),
                Attach { attached_as, state },
                noted.as_ref().map(|n| n.id.as_str()),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                match error.code {
                    ErrorCode::ConflictRevision => changed(&format!(
                        "The state of the space {}",
                        visible(&row.space_name)
                    )),
                    // The name now stands for another integration (DB-31 (5)).
                    ErrorCode::ReviewObjectChanged => changed(&format!(
                        "The integration the name {} stood for",
                        visible(&integration)
                    )),
                    _ => error,
                }
            }),
            Stored::IntegrationDetach { integration, noted } => super::attachments::detach_noting(
                app.clone(),
                caller(),
                row.space_name.clone(),
                integration.clone(),
                noted.as_ref().map(|n| n.id.as_str()),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if error.code == ErrorCode::ConflictRevision {
                    changed(&format!(
                        "The owner of the space {}",
                        visible(&row.space_name)
                    ))
                } else if error.code == ErrorCode::ReviewObjectChanged {
                    changed(&format!(
                        "The integration the name {} stood for",
                        visible(&integration)
                    ))
                } else {
                    error
                }
            }),
            // The state is the one the review noted, or the owner approves
            // nothing.
            Stored::OwnerApprove { state, .. } => super::attachments::approve(
                State(app.clone()),
                caller(),
                Path(row.space_name.clone()),
                Json(Approve { state }),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if error.code == ErrorCode::ConflictRevision {
                    changed(&format!(
                        "The state of the space {}",
                        visible(&row.space_name)
                    ))
                } else {
                    error
                }
            }),
            Stored::ScheduleSet {
                schedule,
                timezone,
                missed,
                ..
            } => super::schedules::set(
                app,
                &caller(),
                &row.space_name,
                None,
                &SetSchedule {
                    schedule,
                    timezone,
                    missed,
                },
                Some(row.space_revision),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if error.code == ErrorCode::ConflictRevision {
                    changed(&format!("The space {}", visible(&row.space_name)))
                } else {
                    error
                }
            }),
            Stored::ScheduleClear { .. } => super::schedules::clear(
                app,
                &caller(),
                &row.space_name,
                None,
                Some(row.space_revision),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if error.code == ErrorCode::ConflictRevision {
                    changed(&format!("The space {}", visible(&row.space_name)))
                } else {
                    error
                }
            }),
            Stored::SourceSet {
                integration,
                repository,
                git_ref,
                path,
                follow,
                noted,
                ..
            } => {
                let name = integration.clone();
                super::sources::put_noting(
                    app.clone(),
                    caller(),
                    row.space_name.clone(),
                    SetSource {
                        integration,
                        repository,
                        git_ref,
                        path,
                        follow,
                    },
                    noted.as_ref().map(|n| n.id.as_str()),
                )
                .await
                .map_err(|error| {
                    let error = error_of(error);
                    if error.code == ErrorCode::ReviewObjectChanged {
                        changed(&format!(
                            "The integration the name {} stood for",
                            visible(&name)
                        ))
                    } else {
                        error
                    }
                })
            }
            Stored::SourceClear { .. } => {
                super::sources::delete(State(app.clone()), caller(), Path(row.space_name.clone()))
                    .await
                    .map_err(error_of)
            }
            Stored::CacheClear {} => {
                super::caches::clear(State(app.clone()), caller(), Path(row.space_name.clone()))
                    .await
                    .map_err(error_of)
            }
            Stored::SourceUnfollow { .. } => {
                super::sources::unfollow(State(app.clone()), caller(), Path(row.space_name.clone()))
                    .await
                    .map_err(error_of)
            }
            Stored::MailSet {
                on_success,
                on_failure,
                revision,
                ..
            } => super::mail::set(
                app,
                &caller(),
                &row.space_name,
                false,
                "",
                &SetMailSettings {
                    on_success,
                    on_failure,
                },
                |_| Ok(revision),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if error.code == ErrorCode::ConflictRevision {
                    changed(&format!(
                        "The mail settings of the space {}",
                        visible(&row.space_name)
                    ))
                } else {
                    error
                }
            }),
            // Compared and deleted in one transaction, on the revision shown:
            // a change between the check above and here is not cleared.
            Stored::NotifyClear {
                revision,
                created_at,
                ..
            } => super::notify::delete_at(
                app,
                &caller(),
                &row.space_name,
                Some((revision, created_at)),
            )
            .await
            .map_err(|error| {
                let error = error_of(error);
                if matches!(
                    error.code,
                    ErrorCode::ConflictRevision | ErrorCode::NotifyNotSet
                ) {
                    changed(&format!(
                        "The notification of the space {}",
                        visible(&row.space_name)
                    ))
                } else {
                    error
                }
            }),
            Stored::DeleteSpace => {
                super::spaces::delete(State(app.clone()), caller(), Path(row.space_name.clone()))
                    .await
                    .map_err(error_of)
            }
            // The deployer takes a rollback and makes it: it is begun.
            Stored::Rollback {
                version_id,
                was_id,
                keep_settings,
                ..
            } => {
                // By id, and only if no change of the space is not over and
                // the versions are as shown (checked under the space's gate).
                let ids = version_id
                    .parse::<openseat_types::id::VersionId>()
                    .ok()
                    .zip(match was_id {
                        Some(id) => id.parse::<openseat_types::id::VersionId>().ok().map(Some),
                        None => Some(None),
                    });
                match ids {
                    Some((version, serving)) => super::versions::activate_shown(
                        app,
                        &caller(),
                        &row.space_name,
                        version,
                        serving,
                        keep_settings,
                        // Settings that come back are shown as a difference
                        // from the space as it was: its revision still.
                        (!keep_settings).then_some(row.space_revision),
                    )
                    .await
                    .map_err(error_of),
                    None => Err(changed(&format!(
                        "The versions of the space {}",
                        visible(&row.space_name)
                    ))),
                }
            }
            Stored::SpaceMove { to, galaxy, .. } => {
                galaxies::perform_move(app, &caller(), row, &to, &galaxy).await
            }
            Stored::VolumeMount {
                galaxy, of, mount, ..
            } => volumes::perform_mount(app, &caller(), row, (&galaxy, &of, mount.as_ref())).await,
            // Made by `perform_admin`, before the space is looked for.
            Stored::UserCreate { .. }
            | Stored::UserRole { .. }
            | Stored::UserDisable { .. }
            | Stored::UserEnable { .. }
            | Stored::UserResetPassword { .. }
            | Stored::GroupCreate { .. }
            | Stored::GroupMembers { .. }
            | Stored::GroupDelete { .. }
            | Stored::IntegrationCreate { .. }
            | Stored::IntegrationUpdate { .. }
            | Stored::IntegrationDelete { .. }
            | Stored::BackendState { .. }
            | Stored::NodeDrain { .. }
            | Stored::RoleCreate { .. }
            | Stored::RoleUpdate { .. }
            | Stored::RoleDelete { .. }
            | Stored::GroupRole { .. }
            | Stored::GalaxyMember { .. }
            | Stored::GalaxyBounds { .. }
            | Stored::Volume { .. } => Err(bad(
                "a change of an account, a group, a role, an integration, a backend, a node or a \
                 galaxy is a review of its own",
            )),
            Stored::SecretSet {
                name: secret,
                sealed,
                force,
                replaces,
            } => {
                let Some(value) = app.auth.open_review_value(&row.id, &sealed) else {
                    return Err(stopped_with(
                        Error::new(
                            ErrorCode::StorageDatabaseUnavailable,
                            "a secret of this review cannot be opened",
                        ),
                        &taken,
                    ));
                };
                // The secret is as the review shows it, checked where it
                // is stored (DB-28 (2)).
                super::secrets::put_expecting(
                    app,
                    &caller(),
                    &row.space_name,
                    &secret,
                    &PutSecret {
                        value: value.to_string(),
                        force,
                    },
                    Some(replaces),
                )
                .await
                .map_err(error_of)
            }
            Stored::SecretDelete {
                name: secret,
                force,
                exists,
            } => super::secrets::delete_expecting(
                app,
                &caller(),
                &row.space_name,
                &secret,
                force,
                Some(exists),
            )
            .await
            .map_err(error_of),
        };
        match done {
            Ok(response) if response.status() == axum::http::StatusCode::ACCEPTED => {
                taken.push(Taken::Begun);
                following.extend(change_id_of(response).await);
            }
            Ok(_) => taken.push(Taken::Made),
            Err(error) => return Err(stopped_with(error, &taken)),
        }
    }
    Ok(if taken.contains(&Taken::Begun) {
        Done::Begun(following)
    } else {
        Done::Made
    })
}

/// How the one change of a review ended, by the answer of its handler: a `202`
/// is a change that the Hub took and is making.
async fn done_of(response: axum::response::Response) -> Done {
    if response.status() == axum::http::StatusCode::ACCEPTED {
        return Done::Begun(change_id_of(response).await.into_iter().collect());
    }
    Done::Made
}

/// The id of the change in a `202`, which says how it ends.
async fn change_id_of(response: axum::response::Response) -> Option<ChangeId> {
    const MOST: usize = 1 << 20;
    let body = axum::body::to_bytes(response.into_body(), MOST).await;
    let change: serde_json::Value = serde_json::from_slice(&body.ok()?).ok()?;
    change["id"].as_str()?.parse().ok()
}

/// The route whose handler makes a change of a space. The changes of an
/// account, a group, an integration or a backend are made by
/// `perform_admin`, and take no caller here.
fn route_of(change: &Stored) -> Option<&'static Route> {
    Some(match change {
        Stored::Settings { .. } => &types::spaces::UPDATE,
        Stored::Access { .. } => &types::access::PUT,
        Stored::AddressAdd { .. } => &types::addresses::ADD,
        Stored::AddressRemove { .. } => &types::addresses::REMOVE,
        Stored::AddressPrimary { .. } => &types::addresses::SET_PRIMARY,
        Stored::IntegrationAttach { .. } => &types::hub_socket::ATTACH,
        Stored::IntegrationDetach { .. } => &types::hub_socket::DETACH,
        Stored::OwnerApprove { .. } => &types::hub_socket::APPROVE,
        Stored::DeleteSpace => &types::spaces::DELETE,
        Stored::Rollback { .. } => &types::versions::ACTIVATE,
        Stored::SecretSet { .. } => &types::secrets::PUT,
        Stored::SecretDelete { .. } => &types::secrets::DELETE,
        Stored::ScheduleSet { .. } => &types::schedules::PUT,
        Stored::ScheduleClear { .. } => &types::schedules::DELETE,
        Stored::SourceSet { .. } => &types::sources::PUT,
        Stored::SourceClear { .. } => &types::sources::DELETE,
        Stored::SourceUnfollow { .. } => &types::sources::UNFOLLOW,
        Stored::MailSet { .. } => &types::mail::PUT,
        Stored::CacheClear {} => &types::caches::CLEAR,
        Stored::NotifyClear { .. } => &types::hooks::NOTIFY_DELETE,
        Stored::UserCreate { .. }
        | Stored::UserRole { .. }
        | Stored::UserDisable { .. }
        | Stored::UserEnable { .. }
        | Stored::UserResetPassword { .. }
        | Stored::GroupCreate { .. }
        | Stored::GroupMembers { .. }
        | Stored::GroupDelete { .. }
        | Stored::IntegrationCreate { .. }
        | Stored::IntegrationUpdate { .. }
        | Stored::IntegrationDelete { .. }
        | Stored::BackendState { .. }
        | Stored::NodeDrain { .. }
        | Stored::RoleCreate { .. }
        | Stored::RoleUpdate { .. }
        | Stored::RoleDelete { .. }
        | Stored::GroupRole { .. }
        | Stored::GalaxyMember { .. }
        | Stored::GalaxyBounds { .. }
        | Stored::Volume { .. } => return None,
        Stored::SpaceMove { to, .. } => galaxies::move_route(to),
        Stored::VolumeMount { mount, .. } => volumes::mount_route(mount.is_some()),
    })
}

/// What came of one change of a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    /// Not taken yet.
    No,
    /// Made: the Hub holds it.
    Made,
    /// The deployer took it and is making it: it can still fail.
    Begun,
}

/// How a review that was not refused ended (DB-28 (4)).
#[derive(Clone, PartialEq, Eq)]
pub enum Done {
    /// Every change was made.
    Made,
    /// An account was made or its password replaced: the one-time password
    /// is shown once, on the page, and kept nowhere.
    Password { user: String, password: String },
    /// An account was disabled, and it was the last owner of galaxies.
    Ownerless(OwnerlessGalaxies),
    /// Every change was made, and the Hub warns of something that the page
    /// could not say before.
    Warned(Vec<String>),
    /// A change was begun and is being made by the deployer, the replacement
    /// of instances included; each of these changes says how it ends.
    Begun(Vec<ChangeId>),
}

impl Done {
    /// What the review's row keeps of it.
    pub fn outcome(&self) -> String {
        match self {
            Done::Begun(ids) => {
                let ids = ids.iter().map(|id| format!(" {id}"));
                std::iter::once(BEGUN.to_owned()).chain(ids).collect()
            }
            Done::Warned(warnings) => format!("done {}", warnings.join(" ")),
            Done::Made | Done::Password { .. } | Done::Ownerless(_) => "done".to_owned(),
        }
    }
}

impl std::fmt::Debug for Done {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Done::Made => f.write_str("Made"),
            Done::Begun(ids) => f.debug_tuple("Begun").field(ids).finish(),
            Done::Warned(warnings) => f.debug_tuple("Warned").field(warnings).finish(),
            Done::Ownerless(left) => f.debug_tuple("Ownerless").field(left).finish(),
            // The one-time password is not written to a log or a test's output.
            Done::Password { user, .. } => f
                .debug_struct("Password")
                .field("user", user)
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::route_table::{Dash, Need, table};
    use serde_json::json;

    /// What a review does with the change a refused route makes.
    enum Words {
        /// A review of this strength, made of these kinds of `ReviewChange`.
        Of(Strength, &'static [&'static str]),
        /// Another act of this kind, which the row of its first route names.
        More(&'static str),
        /// No words: the route has none, and the reason says why.
        None(&'static str),
    }

    /// The name of a kind of change, matched without a wildcard so that a
    /// kind added to `ReviewChange` stops this test compiling until the
    /// table below says which route it is for.
    fn kind(change: &ReviewChange) -> &'static str {
        match change {
            ReviewChange::Settings { .. } => "settings",
            ReviewChange::SecretSet { .. } => "secret_set",
            ReviewChange::SecretDelete { .. } => "secret_delete",
            ReviewChange::Access { .. } => "access",
            ReviewChange::SelfAccess { .. } => "self_access",
            ReviewChange::AddressAdd { .. } => "address_add",
            ReviewChange::AddressRemove { .. } => "address_remove",
            ReviewChange::AddressPrimary { .. } => "address_primary",
            ReviewChange::IntegrationAttach { .. } => "integration_attach",
            ReviewChange::IntegrationDetach { .. } => "integration_detach",
            ReviewChange::OwnerApprove { .. } => "owner_approve",
            ReviewChange::DeleteSpace {} => "delete_space",
            ReviewChange::Rollback { .. } => "rollback",
            ReviewChange::ScheduleSet { .. } => "schedule_set",
            ReviewChange::ScheduleClear {} => "schedule_clear",
            ReviewChange::SourceSet { .. } => "source_set",
            ReviewChange::SourceClear {} => "source_clear",
            ReviewChange::SourceUnfollow {} => "source_unfollow",
            ReviewChange::MailSet { .. } => "mail_set",
            ReviewChange::NotifyClear {} => "notify_clear",
            ReviewChange::CacheClear {} => "cache_clear",
            ReviewChange::UserCreate { .. } => "user_create",
            ReviewChange::UserRole { .. } => "user_role",
            ReviewChange::UserDisable { .. } => "user_disable",
            ReviewChange::UserEnable { .. } => "user_enable",
            ReviewChange::UserResetPassword { .. } => "user_reset_password",
            ReviewChange::GroupCreate { .. } => "group_create",
            ReviewChange::GroupMembers { .. } => "group_members",
            ReviewChange::GroupDelete { .. } => "group_delete",
            ReviewChange::IntegrationCreate { .. } => "integration_create",
            ReviewChange::IntegrationUpdate { .. } => "integration_update",
            ReviewChange::IntegrationDelete { .. } => "integration_delete",
            ReviewChange::BackendState { .. } => "backend_state",
            ReviewChange::NodeDrain { .. } => "node_drain",
            ReviewChange::RoleCreate { .. } => "role_create",
            ReviewChange::RoleUpdate { .. } => "role_update",
            ReviewChange::RoleDelete { .. } => "role_delete",
            ReviewChange::GroupRole { .. } => "group_role",
            ReviewChange::GalaxyMember { .. } => "galaxy_member",
            ReviewChange::GalaxyBounds { .. } => "galaxy_bounds",
            ReviewChange::SpaceMove { .. } => "space_move",
            ReviewChange::VolumeCreate { .. } => "volume_create",
            ReviewChange::VolumeUpdate { .. } => "volume_update",
            ReviewChange::VolumeDelete { .. } => "volume_delete",
            ReviewChange::VolumeRestore { .. } => "volume_restore",
            ReviewChange::VolumeMount { .. } => "volume_mount",
        }
    }

    const ALL_KINDS: [&str; 46] = [
        "volume_create",
        "volume_update",
        "volume_delete",
        "volume_restore",
        "volume_mount",
        "settings",
        "secret_set",
        "secret_delete",
        "access",
        "self_access",
        "address_add",
        "address_remove",
        "address_primary",
        "integration_attach",
        "integration_detach",
        "owner_approve",
        "delete_space",
        "rollback",
        "schedule_set",
        "schedule_clear",
        "source_set",
        "source_clear",
        "source_unfollow",
        "mail_set",
        "notify_clear",
        "cache_clear",
        "user_create",
        "user_role",
        "user_disable",
        "user_enable",
        "user_reset_password",
        "group_create",
        "group_members",
        "group_delete",
        "integration_create",
        "integration_update",
        "integration_delete",
        "backend_state",
        "node_drain",
        "role_create",
        "role_update",
        "role_delete",
        "group_role",
        "galaxy_member",
        "galaxy_bounds",
        "space_move",
    ];

    /// Every route the dashboard's token may not use, as the route table
    /// names it, with what a review has for it: words and
    /// a strength, or the refusal and why (D3a4: "every key and change of
    /// the API has words and a strength, or is refused by name").
    fn changes() -> Vec<(&'static str, Words)> {
        use Strength::{Confirm, Strong};
        let none = |why| Words::None(why);
        vec![
            (
                "t_spaces::CREATE",
                none("a space is made with `openseat deploy` or the CLI; it uploads code"),
            ),
            ("t_spaces::UPDATE", Words::Of(Confirm, &["settings"])),
            ("t_spaces::DELETE", Words::Of(Strong, &["delete_space"])),
            (
                "t_bundles::UPLOAD",
                none("code that runs is uploaded with the client"),
            ),
            (
                "t_deployments::CREATE",
                none("a deployment runs code of someone's choosing"),
            ),
            ("t_versions::ACTIVATE", Words::Of(Confirm, &["rollback"])),
            ("t_schedules::PUT", Words::Of(Confirm, &["schedule_set"])),
            (
                "t_schedules::DELETE",
                Words::Of(Confirm, &["schedule_clear"]),
            ),
            (
                "t_instances::RESTART",
                none("a restart is not a change of the space's data"),
            ),
            ("t_caches::CLEAR", Words::Of(Confirm, &["cache_clear"])),
            ("t_access::PUT", Words::Of(Strong, &["access"])),
            ("t_addresses::ADD", Words::Of(Strong, &["address_add"])),
            (
                "t_addresses::REMOVE",
                Words::Of(Strong, &["address_remove"]),
            ),
            (
                "t_addresses::SET_PRIMARY",
                Words::Of(Strong, &["address_primary"]),
            ),
            ("t_sources::PUT", Words::Of(Strong, &["source_set"])),
            ("t_sources::DELETE", Words::Of(Confirm, &["source_clear"])),
            (
                "t_sources::UNFOLLOW",
                Words::Of(Confirm, &["source_unfollow"]),
            ),
            ("t_secrets::PUT", Words::Of(Strong, &["secret_set"])),
            ("t_secrets::DELETE", Words::Of(Confirm, &["secret_delete"])),
            (
                "t_secrets::BATCH",
                none("a review holds up to twenty single changes instead"),
            ),
            (
                "t_foreign::UPLOAD",
                none("code that runs is uploaded with the client"),
            ),
            (
                "t_types::DETECT",
                none("an administrator's change of the Hub"),
            ),
            (
                "t_types::CHECK",
                none("an administrator's change of the Hub"),
            ),
            (
                "t_types::RELOAD",
                none("an administrator's change of the Hub"),
            ),
            ("t_users::CREATE", Words::Of(Strong, &["user_create"])),
            (
                "t_users::UPDATE",
                Words::Of(
                    Strong,
                    &[
                        "user_role",
                        "user_disable",
                        "user_enable",
                        "user_reset_password",
                    ],
                ),
            ),
            (
                "t_users::DELETE",
                none("users, groups and roles are the administrator's, with the client"),
            ),
            (
                "t_identities::CREATE",
                none("users, groups and roles are the administrator's, with the client"),
            ),
            (
                "t_identities::DELETE",
                none("users, groups and roles are the administrator's, with the client"),
            ),
            ("t_groups::CREATE", Words::Of(Strong, &["group_create"])),
            (
                "t_groups::PUT",
                Words::Of(Strong, &["group_members", "group_role"]),
            ),
            ("t_groups::DELETE", Words::Of(Strong, &["group_delete"])),
            (
                "t_tokens::CREATE",
                none("a token is made on the Hub's token page"),
            ),
            (
                "t_tokens::DELETE",
                none("a token is deleted on the Hub's token page"),
            ),
            (
                "t_integrations::CREATE",
                Words::Of(Strong, &["integration_create"]),
            ),
            (
                "t_integrations::UPDATE",
                Words::Of(Strong, &["integration_update"]),
            ),
            (
                "t_integrations::DELETE",
                Words::Of(Strong, &["integration_delete"]),
            ),
            (
                "t_integrations::DISCONNECT_MINE",
                none("an account is disconnected on the Hub's own page"),
            ),
            (
                "t_integrations::DISCONNECT_USER",
                none("an account is disconnected on the Hub's own page"),
            ),
            ("t_hub::ATTACH", Words::Of(Strong, &["integration_attach"])),
            ("t_hub::DETACH", Words::Of(Strong, &["integration_detach"])),
            ("t_hub::APPROVE", Words::Of(Strong, &["owner_approve"])),
            (
                "t_hub::WITHDRAW_GRANT",
                none("a grant is withdrawn on the Hub's own page"),
            ),
            (
                "types::backends::SET_STATE",
                Words::Of(Strong, &["backend_state"]),
            ),
            (
                "types::rebuilds::CREATE",
                none("an administrator's change of the Hub"),
            ),
            (
                "types::rebuilds::CANCEL",
                none("an administrator's change of the Hub"),
            ),
            (
                "types::nodes::CONFIRM",
                none("an administrator's change of the Hub"),
            ),
            ("t_roles::CREATE", Words::Of(Strong, &["role_create"])),
            ("t_roles::UPDATE", Words::Of(Strong, &["role_update"])),
            ("t_roles::DELETE", Words::Of(Strong, &["role_delete"])),
            ("types::nodes::DRAIN", Words::Of(Strong, &["node_drain"])),
            ("t_mail::PUT", Words::Of(Confirm, &["mail_set"])),
            (
                "t_mail::ME",
                none("an address for mail is set on the Hub's own page"),
            ),
            ("t_mail::TEST", none("an administrator's change of the Hub")),
            (
                "t_hooks::NOTIFY_PUT",
                none("a notification is set with `openseat notify`"),
            ),
            (
                "t_hooks::NOTIFY_ROTATE",
                none("a notification's secret is made with `openseat notify`"),
            ),
            (
                "t_hooks::NOTIFY_TEST",
                none("a test delivery is asked for with `openseat notify`"),
            ),
            (
                "t_hooks::NOTIFY_DELETE",
                Words::Of(Confirm, &["notify_clear"]),
            ),
            (
                "t_galaxies::CREATE",
                none("a galaxy is made with `openseat galaxy create`"),
            ),
            (
                "t_galaxies::UPDATE",
                none("the title and the description of a galaxy are changed with the CLI"),
            ),
            (
                "t_galaxies::DELETE",
                none("a galaxy is deleted with `openseat galaxy delete`"),
            ),
            (
                "t_galaxies::PUT_MEMBER",
                Words::Of(Strong, &["galaxy_member"]),
            ),
            ("t_galaxies::DELETE_MEMBER", Words::More("galaxy_member")),
            (
                "t_galaxies::PUT_BOUNDS",
                Words::Of(Strong, &["galaxy_bounds"]),
            ),
            (
                "t_galaxies::CREATE_SPACE",
                none("a space is made with `openseat deploy` or the CLI; it uploads code"),
            ),
            ("t_galaxies::ADOPT", Words::Of(Strong, &["space_move"])),
            ("t_galaxies::PUT_OFFER", Words::More("space_move")),
            (
                "t_galaxies::DELETE_OFFER",
                none("an offer is withdrawn with the CLI"),
            ),
            ("t_galaxies::ACCEPT", Words::More("space_move")),
            (
                "t_galaxies::DECLINE",
                none("an offer is declined with the CLI"),
            ),
            (
                "t_galaxies::CREATE_VOLUME",
                Words::Of(Strong, &["volume_create"]),
            ),
            (
                "t_galaxies::UPDATE_VOLUME",
                Words::Of(Strong, &["volume_update"]),
            ),
            (
                "t_galaxies::DELETE_VOLUME",
                Words::Of(Strong, &["volume_delete"]),
            ),
            (
                "t_galaxies::RESTORE_VOLUME",
                Words::Of(Strong, &["volume_restore"]),
            ),
            (
                "t_galaxies::PUT_MOUNT",
                Words::Of(Strong, &["volume_mount"]),
            ),
            ("t_galaxies::DELETE_MOUNT", Words::More("volume_mount")),
        ]
    }

    #[test]
    fn every_route_the_token_may_not_use_has_words_with_a_strength_or_is_refused_by_name() {
        let changes = changes();
        let refused: Vec<&str> = table()
            .iter()
            .filter(|e| e.dashboard == Dash::Review)
            .map(|e| e.name)
            .collect();
        for name in &refused {
            assert_eq!(
                changes.iter().filter(|(n, _)| n == name).count(),
                1,
                "{name} has one row in the table of changes"
            );
        }
        for (name, _) in &changes {
            assert!(refused.contains(name), "{name} is a refused route");
        }
        // The kinds of change a review holds are those the table names
        // with words, and each is the words of one route.
        let mut named: Vec<&str> = changes
            .iter()
            .filter_map(|(_, w)| match w {
                Words::Of(_, kinds) => Some(kinds.iter().copied()),
                Words::More(_) | Words::None(_) => None,
            })
            .flatten()
            .collect();
        named.sort_unstable();
        // `self_access` rides on the update of the space's settings.
        named.push("self_access");
        let mut all: Vec<&str> = ALL_KINDS.to_vec();
        all.sort_unstable();
        named.sort_unstable();
        assert_eq!(named, all);
        let mut kinds: Vec<&str> = ALL_KINDS.to_vec();
        kinds.dedup();
        assert_eq!(kinds.len(), ALL_KINDS.len());
        // A refused route with words is refused to the token itself.
        for (name, w) in &changes {
            let row = table().iter().find(|e| e.name == *name).expect("a row");
            assert_eq!(row.dashboard, Dash::Review, "{name}");
            match w {
                Words::None(why) => assert!(!why.is_empty(), "{name} says why it has no review"),
                Words::More(kind) => assert!(ALL_KINDS.contains(kind), "{name}: {kind}"),
                Words::Of(..) => {}
            }
        }
    }

    fn source_facts_of() -> SourceFacts {
        SourceFacts {
            integration: "github".into(),
            repository: "acme/site".into(),
            git_ref: "main".into(),
            path: ".".into(),
            follow: true,
        }
    }

    #[test]
    fn the_words_of_a_source_and_of_mail_name_what_was_and_what_becomes() {
        let set = |was, follow| Stored::SourceSet {
            integration: "github".into(),
            repository: "acme/site".into(),
            git_ref: "main".into(),
            path: "docs".into(),
            follow,
            noted: Some(NotedIntegration {
                id: "i1".into(),
                kind: "user".into(),
            }),
            was,
        };
        let first = words(&[set(None, true)]);
        assert_eq!(
            first[0],
            "The space is given the Git source the repository acme/site at main, directory \
             docs, through the integration github (kind: user; id: i1). The space follows it: \
             the Hub deploys whenever the ref moves, with the account of the person who agrees \
             to this review. Deployments from the source run the code found there."
        );
        let changed = words(&[set(Some(source_facts_of()), false)]);
        assert!(
            changed[0].starts_with(
                "The Git source of the space changes from the repository acme/site at main, \
                 directory ., through the integration github, followed to the repository"
            ),
            "{changed:?}"
        );
        assert!(
            changed[0].contains("The space does not follow it: it is deployed from it by hand."),
            "{changed:?}"
        );
        let clear = words(&[Stored::SourceClear {
            was: source_facts_of(),
        }]);
        assert!(
            clear[0].contains("is removed") && clear[0].contains("acme/site"),
            "{clear:?}"
        );
        let off = words(&[Stored::SourceUnfollow {
            was: source_facts_of(),
        }]);
        assert!(off[0].contains("stops following"), "{off:?}");
        let cleared = words(&[Stored::NotifyClear {
            space: "nightly".into(),
            host: "alerts.example.test\u{202e}".into(),
            revision: 3,
            created_at: 1,
        }]);
        assert!(
            cleared[0].starts_with("The notification of the space nightly to alerts.example.test")
                && cleared[0].contains("is cleared")
                && !cleared[0].contains('\u{202e}'),
            "{cleared:?}"
        );
        let mail = words(&[Stored::MailSet {
            on_success: vec!["viewers".into()],
            on_failure: vec!["owner".into(), "a@example.com\u{202e}".into()],
            was_success: Vec::new(),
            was_failure: vec!["owner".into()],
            revision: 1,
        }]);
        assert_eq!(
            mail[0],
            "The mail about the space's runs changes. A run that succeeds is mailed to viewers \
             (to nobody now). A run that fails, times out or is lost is mailed to owner, \
             a@example.com\\u{202e} (to owner now)."
        );
        // Odd characters in a source are written out.
        let mut hostile = source_facts_of();
        hostile.repository = "a/b\u{202e}".into();
        assert!(!words(&[Stored::SourceClear { was: hostile }])[0].contains('\u{202e}'));
    }

    #[test]
    fn the_words_of_an_account_and_of_a_group_name_what_was_and_what_becomes() {
        let one = |change: Stored| words(&[change]).join(" ");
        let id = || "i".to_owned();
        assert_eq!(
            one(Stored::UserCreate {
                name: "dora".into(),
                email: Some("d@example.test".into()),
                role: "publisher".into(),
                role_key: "publisher".into(),
                role_revision: Some(1),
            }),
            "The account dora is created with the role publisher and the email address \
             d@example.test. It gets a one-time password, which the Hub shows once after you \
             agree and keeps no copy of."
        );
        assert_eq!(
            one(Stored::UserRole {
                name: "dora".into(),
                id: id(),
                revision: 2,
                was: "viewer".into(),
                role: "admin".into(),
                role_key: "admin".into(),
                role_revision: Some(1),
            }),
            "The role of the account dora (id i) changes from viewer to admin."
        );
        assert!(
            one(Stored::UserDisable {
                name: "dora".into(),
                id: id(),
                revision: 2
            })
            .contains("sessions end")
        );
        assert!(
            one(Stored::UserEnable {
                name: "dora".into(),
                id: id(),
                revision: 2
            })
            .contains("can sign in again")
        );
        assert!(
            one(Stored::UserResetPassword {
                name: "dora".into(),
                id: id(),
                revision: 2
            })
            .contains("API tokens are revoked")
        );
        assert_eq!(
            one(Stored::GroupCreate {
                name: "staff".into(),
                members: Vec::new()
            }),
            "The group staff is created with no members."
        );
        assert_eq!(
            one(Stored::GroupMembers {
                name: "staff".into(),
                id: id(),
                revision: 1,
                was: vec![Who::of("a"), Who::of("b")],
                members: vec![Who::of("b"), Who::of("c")],
            }),
            "The group staff (id i) gains c (id id-c). The group staff (id i) loses a (id id-a)."
        );
        assert!(
            one(Stored::GroupDelete {
                name: "staff".into(),
                id: id(),
                revision: 1,
                members: vec![Who::of("a")],
            })
            .contains("spaces that name it. It has the members a (id id-a) now.")
        );
    }

    #[test]
    fn a_change_of_an_account_or_a_group_is_one_of_its_object_and_a_space_s_is_not() {
        let user = Stored::UserDisable {
            name: "u".into(),
            id: "i".into(),
            revision: 1,
        };
        assert_eq!(
            user.object(),
            Some(ReviewObject {
                kind: ObjectKind::User,
                name: "u".into()
            })
        );
        assert_eq!(Stored::DeleteSpace.object(), None);
        assert_eq!(strength_of(&[user]), Strength::Strong);
    }

    #[test]
    fn the_id_of_no_space_says_the_kind_and_the_numbers_stay() {
        // Exhaustive, so that a new kind gets a number.
        let number = |kind| match kind {
            ObjectKind::User => 1,
            ObjectKind::Group => 2,
            ObjectKind::Integration => 3,
            ObjectKind::Backend => 4,
            ObjectKind::Node => 5,
            ObjectKind::Role => 6,
            ObjectKind::Galaxy => 7,
            ObjectKind::Volume => 8,
        };
        for (kind, stored) in KINDS {
            assert_eq!(stored, number(kind), "{kind:?}");
            let id = format!("00000000-0000-0000-0000-{stored:012}");
            assert_eq!(kind_in(id.parse().unwrap()), Some(kind));
        }
        for other in [
            "00000000-0000-0000-0000-000000000000",
            "00000000-0000-0000-0000-0000000000ff",
        ] {
            assert_eq!(kind_in(other.parse().unwrap()), None);
        }
        assert_eq!(kind_in(openseat_types::id::SpaceId::new()), None);
    }

    fn github_facts() -> IntegrationFacts {
        IntegrationFacts {
            name: "github".into(),
            display_name: Some("GitHub".into()),
            template: Template::Github,
            integration_kind: IntegrationKind::User,
            base_url: None,
            authorize_url: None,
            token_url: None,
            userinfo_url: None,
            revoke_url: None,
            account_id_field: None,
            account_name_field: None,
            client_id: "Iv1.abc".into(),
            scopes: vec!["repo".into(), "read:user".into()],
        }
    }

    #[test]
    fn a_backend_whose_state_was_written_and_stop_failed_is_reported_as_incomplete() {
        let half = Error::new(
            ErrorCode::RequestInvalid,
            "the backend `b` is stopped, but 1 step failed",
        )
        .with_detail(serde_json::json!({ "state_written": true }));
        let failed = admin_failure(half, vec!["The state changes.".into()]);
        let text = failed.lines();
        assert!(
            text.contains("The state of the backend was written."),
            "{text}"
        );
        assert!(text.contains("The change is incomplete"), "{text}");
        assert!(text.contains("openseat admin backends"), "{text}");
        let plain = admin_failure(
            Error::new(ErrorCode::RequestInvalid, "no"),
            vec!["The state changes.".into()],
        );
        assert_eq!(
            plain.lines(),
            "Made before it stopped: nothing. Not made: The state changes."
        );
    }

    #[test]
    fn the_words_of_an_integration_and_a_backend_show_no_secret_and_name_what_changes() {
        let one = |change: Stored| words(&[change]).join(" ");
        let created = one(Stored::IntegrationCreate {
            facts: github_facts(),
            sealed: "k.SEALEDVALUE".into(),
        });
        assert!(created.contains("The integration github is registered: template github, kind user, client id Iv1.abc, display name GitHub."), "{created}");
        assert!(created.contains("Its scopes: repo read:user."), "{created}");
        assert!(created.contains("sealed and is not shown"), "{created}");
        assert!(!created.contains("SEALEDVALUE"), "{created}");
        // The facts of a request hold no secret: the request with one is made
        // from them and the secret given apart.
        let body = github_facts().with_secret("the-secret");
        assert_eq!(body.client_secret.expose(), "the-secret");
        assert!(
            !serde_json::to_string(&github_facts())
                .unwrap()
                .contains("secret")
        );
        let update = one(Stored::IntegrationUpdate {
            name: "github".into(),
            id: "i1".into(),
            revision: 3,
            display_name: Some(("GitHub".into(), "GH".into())),
            sealed: Some("k.SEALEDVALUE".into()),
            scopes: Some((vec!["repo".into()], vec!["repo".into(), "read:user".into()])),
            connections: 4,
        });
        assert_eq!(
            update,
            "The display name of the integration github (id i1) changes from GitHub to GH. \
             The client secret of the integration github (id i1) is replaced. The new secret \
             is not shown; the page keeps it only until it is made. The scopes of the \
             integration github (id i1) change from repo to repo read:user. Each of its 4 \
             connection(s) must be made again by its user."
        );
        assert!(!update.contains("SEALEDVALUE"));
        assert_eq!(
            one(Stored::IntegrationDelete {
                name: "github".into(),
                id: "i1".into(),
                revision: 3,
                template: Template::Github,
                integration_kind: IntegrationKind::User,
                connections: 2,
                spaces: vec!["docs".into(), "report".into()],
                unnamed: Vec::new(),
            }),
            "The integration github (id i1; template: github; kind: user) is deleted, with its \
             2 connection(s), the attachments of spaces to it, the grants given for them and \
             the Git sources of spaces through it: the spaces docs, report. The service is \
             asked to revoke the tokens of each connection."
        );
        let names = |names: &[&str]| -> Vec<String> { names.iter().map(|n| (*n).into()).collect() };
        for (all, unnamed, text) in [
            (&[][..], &[][..], "no space uses it"),
            (
                &["a", "b"],
                &["b"],
                "the spaces a and 1 space you cannot open",
            ),
            (&["a", "b"], &["a", "b"], "2 spaces you cannot open"),
        ] {
            assert_eq!(using_text(&names(all), &names(unnamed)), text);
        }
        let backend = one(Stored::BackendState {
            name: "default".into(),
            revision: 2,
            was: BackendState::Open,
            state: BackendState::Stopped,
            default: true,
            configured: true,
            spaces: 3,
            instances: 5,
        });
        assert!(
            backend.starts_with(
                "The state of the backend default changes from open to stopped. It has 3 space(s) \
             and runs 5 instance(s) now; it is the default backend."
            ),
            "{backend}"
        );
        assert!(
            backend.contains("its instances and runs are stopped"),
            "{backend}"
        );
        let drain = one(Stored::NodeDrain {
            name: "node-b".into(),
            id: "n1".into(),
            deadline: Some(openseat_types::units::Duration::from_mins(30)),
            others_active: 2,
            instances: Some(4),
        });
        assert!(
            drain.starts_with(
                "The node node-b is drained: it leaves the balancer, its instances end as \
                 others take their place, and no new work starts there. 2 other node(s) are \
                 active now; this one runs 4 instance(s). What is still running on it 30m \
                 after you agree is stopped."
            ),
            "{drain}"
        );
        let open = one(Stored::NodeDrain {
            name: "node-b".into(),
            id: "n1".into(),
            deadline: None,
            others_active: 1,
            instances: None,
        });
        assert!(open.contains("There is no deadline"), "{open}");
        assert_eq!(
            Stored::NodeDrain {
                name: "node-b".into(),
                id: "n1".into(),
                deadline: None,
                others_active: 1,
                instances: None,
            }
            .object(),
            Some(ReviewObject {
                kind: ObjectKind::Node,
                name: "node-b".into()
            })
        );
        // Every one has an object, which the page names and the person types.
        assert_eq!(
            Stored::BackendState {
                name: "b".into(),
                revision: 1,
                was: BackendState::Open,
                state: BackendState::Closed,
                default: false,
                configured: false,
                spaces: 0,
                instances: 0,
            }
            .object(),
            Some(ReviewObject {
                kind: ObjectKind::Backend,
                name: "b".into()
            })
        );
    }

    fn facts(schedule: &str, timezone: &str, missed: Missed) -> ScheduleFacts {
        ScheduleFacts {
            schedule: schedule.to_owned(),
            timezone: timezone.to_owned(),
            missed,
        }
    }

    /// A stored change of each kind, for the tests that go through them all.
    fn stored_of_kind(kind: &str) -> Stored {
        match kind {
            "settings" | "self_access" => Stored::Settings {
                settings: None,
                unset: Vec::new(),
                shown: Vec::new(),
                self_access: (kind == "self_access").then_some(true),
                self_access_was: false,
            },
            "secret_set" => Stored::SecretSet {
                name: "A".into(),
                sealed: String::new(),
                force: false,
                replaces: false,
            },
            "secret_delete" => Stored::SecretDelete {
                name: "A".into(),
                force: false,
                exists: true,
            },
            "delete_space" => Stored::DeleteSpace,
            "rollback" => Stored::Rollback {
                version: 2,
                version_id: "v".into(),
                was: Some(3),
                was_id: Some("w".into()),
                keep_settings: false,
                shown: Vec::new(),
                schedule: None,
                space: RollbackSpace::Service,
                renders: false,
                following: false,
                approval: Vec::new(),
                by_owner: false,
            },
            "access" => Stored::Access {
                visibility: Visibility::Private,
                rules: Vec::new(),
                end_bound: Vec::new(),
                shown: Vec::new(),
                noted: Vec::new(),
            },
            "address_add" => Stored::AddressAdd {
                value: "a".into(),
                domain: false,
            },
            "address_remove" => Stored::AddressRemove { value: "a".into() },
            "address_primary" => Stored::AddressPrimary { value: "a".into() },
            "integration_attach" => Stored::IntegrationAttach {
                integration: "i".into(),
                attached_as: AttachedAs::Viewer,
                state: None,
                noted: None,
                changed: Vec::new(),
            },
            "integration_detach" => Stored::IntegrationDetach {
                integration: "i".into(),
                noted: None,
            },
            "owner_approve" => Stored::OwnerApprove {
                state: "s".into(),
                changed: Vec::new(),
            },
            "schedule_set" => Stored::ScheduleSet {
                schedule: "0 7 * * *".into(),
                timezone: None,
                missed: None,
                now: facts("0 7 * * *", "UTC", Missed::Skip),
                was: None,
            },
            "schedule_clear" => Stored::ScheduleClear {
                was: facts("0 7 * * *", "UTC", Missed::Skip),
            },
            "source_set" => Stored::SourceSet {
                integration: "g".into(),
                repository: "a/b".into(),
                git_ref: "main".into(),
                path: ".".into(),
                follow: false,
                noted: None,
                was: None,
            },
            "source_clear" => Stored::SourceClear {
                was: source_facts_of(),
            },
            "source_unfollow" => Stored::SourceUnfollow {
                was: source_facts_of(),
            },
            "cache_clear" => Stored::CacheClear {},
            "notify_clear" => Stored::NotifyClear {
                space: "s".into(),
                host: "alerts.example.test".into(),
                revision: 1,
                created_at: 1,
            },
            "mail_set" => Stored::MailSet {
                on_success: Vec::new(),
                on_failure: vec!["owner".into()],
                was_success: Vec::new(),
                was_failure: Vec::new(),
                revision: 0,
            },
            "user_create" => Stored::UserCreate {
                name: "u".into(),
                email: None,
                role: "viewer".into(),
                role_key: "viewer".into(),
                role_revision: Some(1),
            },
            "user_role" => Stored::UserRole {
                name: "u".into(),
                id: "i".into(),
                revision: 1,
                was: "viewer".into(),
                role: "admin".into(),
                role_key: "admin".into(),
                role_revision: Some(1),
            },
            "user_disable" => Stored::UserDisable {
                name: "u".into(),
                id: "i".into(),
                revision: 1,
            },
            "user_enable" => Stored::UserEnable {
                name: "u".into(),
                id: "i".into(),
                revision: 1,
            },
            "user_reset_password" => Stored::UserResetPassword {
                name: "u".into(),
                id: "i".into(),
                revision: 1,
            },
            "group_create" => Stored::GroupCreate {
                name: "g".into(),
                members: Vec::new(),
            },
            "group_members" => Stored::GroupMembers {
                name: "g".into(),
                id: "i".into(),
                revision: 1,
                was: Vec::new(),
                members: vec![Who::of("u")],
            },
            "group_delete" => Stored::GroupDelete {
                name: "g".into(),
                id: "i".into(),
                revision: 1,
                members: Vec::new(),
            },
            "integration_create" => Stored::IntegrationCreate {
                facts: github_facts(),
                sealed: String::new(),
            },
            "integration_update" => Stored::IntegrationUpdate {
                name: "g".into(),
                id: "i".into(),
                revision: 1,
                display_name: Some(("A".into(), "B".into())),
                sealed: None,
                scopes: None,
                connections: 0,
            },
            "integration_delete" => Stored::IntegrationDelete {
                name: "g".into(),
                id: "i".into(),
                revision: 1,
                template: Template::Github,
                integration_kind: IntegrationKind::User,
                connections: 0,
                spaces: Vec::new(),
                unnamed: Vec::new(),
            },
            "node_drain" => Stored::NodeDrain {
                name: "n".into(),
                id: "i".into(),
                deadline: None,
                others_active: 1,
                instances: None,
            },
            "backend_state" => Stored::BackendState {
                name: "b".into(),
                revision: 1,
                was: BackendState::Open,
                state: BackendState::Stopped,
                default: false,
                configured: true,
                spaces: 0,
                instances: 0,
            },
            "role_create" => Stored::RoleCreate {
                role: CreateRole {
                    kind: RoleKind::Server,
                    name: "ops".into(),
                    description: String::new(),
                    permissions: vec!["server.status.read".into()],
                    reach: Some("viewer".into()),
                    every_space: None,
                    space_role: None,
                },
                names: vec![noted("viewer")],
            },
            "role_update" => Stored::RoleUpdate {
                role_kind: RoleKind::Space,
                key: "k".into(),
                revision: 2,
                update: UpdateRole::default(),
                was: shape("deployer", &["space.open"]),
                becomes: shape("deployer", &["space.open", "space.deploy"]),
                reaches: Reach::default(),
                names: Vec::new(),
            },
            "role_delete" => Stored::RoleDelete {
                role_kind: RoleKind::Space,
                name: "deployer".into(),
                key: "k".into(),
                revision: 2,
                replacement: None,
                reaches: Reach::default(),
                change: None,
            },
            "group_role" => Stored::GroupRole {
                name: "team".into(),
                id: "i".into(),
                revision: 1,
                was: None,
                role: Some("ops".into()),
                role_key: Some("k".into()),
                role_revision: Some(1),
                members: 2,
                member_ids: None,
            },
            "galaxy_member" => galaxy_member(true),
            "galaxy_bounds" => Stored::GalaxyBounds {
                galaxy: a_who("analytics"),
                revision: 1,
                bounds: PutBounds::default(),
                shown: Vec::new(),
            },
            "space_move" => space_move(into_a_galaxy()),
            "volume_create" => a_volume(volumes::Act::Create(
                serde_json::from_value(json!({ "name": "v", "kind": "process", "quota": 1 }))
                    .unwrap(),
            )),
            "volume_update" => a_volume(volumes::Act::Update(Default::default())),
            "volume_delete" => a_volume(volumes::Act::Delete),
            "volume_restore" => a_volume(volumes::Act::Restore { delete_after: None }),
            "volume_mount" => volume_mount(true),
            _ => panic!("no sample of {kind}"),
        }
    }

    fn a_who(name: &str) -> Who {
        Who {
            name: name.into(),
            id: "i".into(),
        }
    }

    fn a_noted_volume() -> volumes::Of {
        volumes::Of {
            volume: a_who("v"),
            revision: 1,
            mounts: Vec::new(),
        }
    }

    fn a_volume(act: volumes::Act) -> Stored {
        Stored::Volume {
            galaxy: a_who("analytics"),
            act,
            of: Some(a_noted_volume()),
            shown: Vec::new(),
        }
    }

    fn volume_mount(mounts: bool) -> Stored {
        Stored::VolumeMount {
            galaxy: a_who("analytics"),
            of: a_noted_volume(),
            mount: mounts.then(|| PutMount {
                path: "/mnt/v".into(),
                read_only: true,
            }),
            shown: Vec::new(),
        }
    }

    fn into_a_galaxy() -> galaxies::Destination {
        galaxies::Destination::Galaxy {
            control: 1,
            groups: Vec::new(),
        }
    }

    #[tokio::test]
    async fn an_answer_of_202_is_a_change_begun() {
        let id = ChangeId::new();
        let body = serde_json::json!({ "id": id });
        let begun = done_of(super::super::accepted(&body)).await;
        assert_eq!(begun, Done::Begun(vec![id]));
        assert_eq!(done_of(ok(&body)).await, Done::Made);
    }

    #[test]
    fn what_may_have_been_made_is_not_said_to_be_not_made() {
        let failed = |code| Failed {
            error: Error::new(code, "it stopped"),
            made: vec!["One.".into()],
            begun: Vec::new(),
            left: vec!["Two.".into()],
        };
        let lines = |code| failed(code).lines();
        for code in [
            ErrorCode::StorageDatabaseUnavailable,
            ErrorCode::DeployInterrupted,
        ] {
            assert_eq!(
                lines(code),
                "Made before it stopped: One. It is not known whether these were made; look \
                 before you prepare them again: Two."
            );
        }
        assert!(lines(ErrorCode::AuthForbidden).ends_with("Not made: Two."));

        // What is recorded says it too, and an error that knows better counts.
        for code in [
            ErrorCode::StorageDatabaseUnavailable,
            ErrorCode::DeployInterrupted,
        ] {
            assert_eq!(failed(code).outcome(), format!("{} 1+/2", code.as_str()));
            let mut known = failed(code);
            known.error.detail = Some(serde_json::json!({ "made": false }));
            assert_eq!(known.outcome(), format!("{} 1/2", code.as_str()));
        }
        let refused = failed(ErrorCode::AuthForbidden).outcome();
        assert_eq!(refused, "auth.forbidden 1/2");

        // A quota that is stored, and writers of which nobody knows.
        let mut lost = Error::new(ErrorCode::StorageDatabaseUnavailable, "it stopped");
        lost.detail = Some(serde_json::json!({ "quota_made": true }));
        let lost = admin_failure(lost, vec!["The volume changes.".into()]);
        assert_eq!(lost.outcome(), "storage.database_unavailable 1+/2");
    }

    #[test]
    fn what_a_review_began_is_told_apart_from_a_refusal() {
        let ids = vec![ChangeId::new(), ChangeId::new()];
        for ids in [Vec::new(), ids[..1].to_vec(), ids] {
            assert_eq!(begun(&Done::Begun(ids.clone()).outcome()), Some(ids));
        }
        for other in ["done", "review.object_changed", "begun.x 0/1"] {
            assert_eq!(begun(other), None, "{other}");
        }
        let warned = Done::Warned(vec!["One.".into(), "Two.".into()]).outcome();
        assert_eq!(made(&warned), Some(Some("One. Two.")));
        assert_eq!(made(&Done::Made.outcome()), Some(None));
        for other in ["begun", "donex", "review.object_changed 0/1"] {
            assert_eq!(made(other), None, "{other}");
        }
    }

    fn galaxy_member(gets_a_role: bool) -> Stored {
        Stored::GalaxyMember {
            galaxy: a_who("analytics"),
            principal_kind: PrincipalKind::User,
            principal: a_who("anna"),
            revision: 0,
            was: None,
            role: gets_a_role.then(|| noted("member")),
            names: Vec::new(),
            member_ids: None,
            bound: Vec::new(),
            shown: Vec::new(),
        }
    }

    fn space_move(to: galaxies::Destination) -> Stored {
        Stored::SpaceMove {
            to,
            galaxy: a_who("analytics"),
            shown: Vec::new(),
        }
    }

    fn noted(name: &str) -> NotedRole {
        NotedRole {
            name: name.into(),
            key: name.into(),
            revision: Some(1),
        }
    }

    fn shape(name: &str, permissions: &[&str]) -> Shape {
        Shape {
            name: name.into(),
            description: String::new(),
            permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
            reach: None,
            every_space: None,
            space_role: None,
        }
    }

    /// A change of each kind, as the dashboard sends it.
    fn change_of_kind(kind: &str) -> ReviewChange {
        let mut body = match kind {
            "settings" => json!({ "unset": ["title"] }),
            "secret_set" => json!({ "name": "A", "value": "v" }),
            "secret_delete" => json!({ "name": "A" }),
            "access" => json!({ "visibility": "private", "rules": [] }),
            "self_access" => json!({ "enabled": true }),
            "address_add" | "address_remove" | "address_primary" => json!({ "value": "a" }),
            "integration_attach" => json!({ "integration": "i", "as": "viewer" }),
            "integration_detach" => json!({ "integration": "i" }),
            "owner_approve" => json!({ "state": "s" }),
            "rollback" => json!({ "version": 2 }),
            "schedule_set" => json!({ "schedule": "0 7 * * *" }),
            "source_set" => json!({ "integration": "g", "repository": "a/b", "ref": "main" }),
            "mail_set" | "delete_space" | "schedule_clear" | "source_clear" | "source_unfollow"
            | "notify_clear" | "cache_clear" => json!({}),
            "user_create" | "user_role" => json!({ "name": "u", "role": "viewer" }),
            "user_disable"
            | "user_enable"
            | "user_reset_password"
            | "group_create"
            | "group_members"
            | "group_delete"
            | "integration_delete"
            | "node_drain" => {
                json!({ "name": "n" })
            }
            "integration_create" => json!({ "integration": {
                "name": "g", "template": "github", "kind": "user", "client_id": "c",
                "client_secret": "s"
            } }),
            "integration_update" => json!({ "name": "g", "update": { "display_name": "B" } }),
            "backend_state" => json!({ "name": "b", "state": "stopped" }),
            "role_create" => json!({ "role": {
                "kind": "space", "name": "deployer", "permissions": ["space.open"]
            } }),
            "role_update" => json!({
                "role_kind": "space", "name": "deployer", "revision": 2,
                "update": { "permissions": ["space.open", "space.deploy"] }
            }),
            "role_delete" => json!({ "role_kind": "space", "name": "deployer" }),
            "group_role" => json!({ "name": "team", "role": "ops" }),
            "galaxy_member" => json!({
                "galaxy": "analytics", "principal_kind": "user", "principal": "anna",
                "role": "member"
            }),
            "galaxy_bounds" => json!({ "galaxy": "analytics", "bounds": { "max_spaces": 3 } }),
            "space_move" => json!({ "to": { "galaxy": "analytics" } }),
            "volume_create" => json!({ "galaxy": "analytics", "volume": {
                "name": "v", "kind": "process", "quota": 1
            } }),
            "volume_update" => json!({
                "galaxy": "analytics", "volume": "v", "update": { "quota": 1 }
            }),
            "volume_delete" | "volume_restore" => json!({ "galaxy": "analytics", "volume": "v" }),
            "volume_mount" => json!({ "galaxy": "analytics", "volume": "v", "mount": {
                "path": "/mnt/v", "read_only": true
            } }),
            _ => panic!("no sample of {kind}"),
        };
        body["kind"] = json!(kind);
        serde_json::from_value(body.clone()).unwrap_or_else(|e| panic!("{body}: {e}"))
    }

    #[test]
    fn every_change_needs_what_its_route_needs() {
        const APART: [&str; 4] = [
            "self_access",
            "owner_approve",
            "integration_attach",
            "integration_detach",
        ];
        let mut apart = 0;
        let mut seen = 0;
        for (route, w) in changes() {
            let Words::Of(_, kinds) = w else { continue };
            let row = table().iter().find(|e| e.name == route).expect("a row");
            // `self_access` rides on the update of the space's settings, as a
            // case of that route.
            let ride: &[&str] = if route == "t_spaces::UPDATE" {
                &["self_access"]
            } else {
                &[]
            };
            for name in kinds.iter().chain(ride) {
                let change = change_of_kind(name);
                assert_eq!(kind(&change), *name);
                let needs = need_of(&change);
                let route_needs = if *name == "self_access" {
                    row.case("self access").expect("the case")
                } else {
                    row.need
                };
                match (route_needs, needs) {
                    (Need::Space(a), ChangeNeed::Space(b)) => assert_eq!(a, b, "{name}"),
                    (Need::Server(a), ChangeNeed::Server(b)) => assert_eq!(a, b, "{name}"),
                    // Asked by the row of the route itself.
                    (_, ChangeNeed::Route(asked)) => assert_eq!(*asked, row.route, "{name}"),
                    // Four kinds ask something else than their routes: each
                    // is written out in the test after this one.
                    (Need::OwnerPerson { .. }, ChangeNeed::Owner(_)) => {
                        assert!(APART.contains(name), "{name}");
                        apart += 1;
                    }
                    (a, b) => panic!("{name}: the route needs {a:?}, the review {b:?}"),
                }
                // The agreement asks the same.
                assert_eq!(needs_of_stored(&stored_of_kind(name)), [needs], "{name}");
                // And the route that prepares reviews names what is asked in
                // the space.
                if let Some(perm) = needs.in_space() {
                    let create = table()
                        .iter()
                        .find(|e| e.route == types::reviews::CREATE)
                        .expect("a row");
                    assert!(create.also.contains(&perm), "{name}: {perm:?}");
                }
                seen += 1;
            }
        }
        assert_eq!(seen, ALL_KINDS.len());
        assert_eq!(apart, APART.len());
        // One update may hold settings and the access to its own state.
        let both = Stored::Settings {
            settings: Some(SpaceSettings::default()),
            unset: Vec::new(),
            shown: Vec::new(),
            self_access: Some(true),
            self_access_was: false,
        };
        assert_eq!(
            needs_of_stored(&both),
            [
                ChangeNeed::Space(Perm::SpaceSettingsEdit),
                ChangeNeed::Owner(Perm::SpaceAccessManage)
            ]
        );
    }

    /// A kind that makes the acts of more than one route is asked by the row
    /// of the one it makes, when it is prepared and when it is agreed to.
    #[test]
    fn a_change_of_a_galaxy_is_asked_by_the_route_of_its_act() {
        use galaxies::Destination;
        use types::galaxies as t;
        let member = |role: serde_json::Value| {
            let mut body = json!({
                "kind": "galaxy_member", "galaxy": "analytics", "principal_kind": "user",
                "principal": "anna"
            });
            body["role"] = role;
            body
        };
        let moves = |to: serde_json::Value| json!({ "kind": "space_move", "to": to });
        let me = Destination::Me {
            by: "i".into(),
            offered_at: 1,
            comes: galaxies::Comes {
                secrets: 0,
                attachments: 0,
                rules: 0,
                source: false,
            },
        };
        for (change, stored, route) in [
            (member(json!("member")), galaxy_member(true), t::PUT_MEMBER),
            (member(json!(null)), galaxy_member(false), t::DELETE_MEMBER),
            (
                moves(json!({ "galaxy": "analytics" })),
                space_move(into_a_galaxy()),
                t::ADOPT,
            ),
            (
                moves(json!({ "account": "anna" })),
                space_move(Destination::Account(a_who("anna"))),
                t::PUT_OFFER,
            ),
            (moves(json!("me")), space_move(me), t::ACCEPT),
            (
                json!({ "kind": "volume_mount", "galaxy": "analytics", "volume": "v" }),
                volume_mount(false),
                t::DELETE_MOUNT,
            ),
        ] {
            let change: ReviewChange = serde_json::from_value(change).unwrap();
            for need in [need_of(&change), needs_of_stored(&stored)[0]] {
                let ChangeNeed::Route(asked) = need else {
                    panic!("{change:?} needs {need:?}");
                };
                assert_eq!(*asked, route, "{change:?}");
            }
            assert_eq!(strength_of(&[stored]), Strength::Strong, "{change:?}");
        }
    }

    /// Where the preparation of a review asks something else than the route
    /// of the change: what each asks, written out, so that a change of
    /// either is seen here. The agreement calls the route's own handler, so
    /// the route's need holds there too.
    #[test]
    fn four_changes_ask_something_else_than_their_routes() {
        let row = |name: &str| table().iter().find(|e| e.name == name).expect("a row");
        let owner = |scope| Need::OwnerPerson { scope };
        let review = |name: &str| need_of(&change_of_kind(name));

        // The route: the owner in person, by a credential that reaches
        // `space.deploy`. The review: `space.access.manage`.
        for (name, route) in [
            (
                "self_access",
                row("t_spaces::UPDATE")
                    .case("self access")
                    .expect("the case"),
            ),
            ("owner_approve", row("t_hub::APPROVE").need),
        ] {
            assert_eq!(route, owner(Perm::SpaceDeploy), "{name}");
            assert_eq!(
                review(name),
                ChangeNeed::Owner(Perm::SpaceAccessManage),
                "{name}"
            );
        }

        // The route asks by the kind of the integration; the review asks
        // the same of both kinds: the owner, with `space.deploy`.
        let manage = Perm::ServerIntegrationsManage;
        for (name, route, service) in [
            (
                "integration_attach",
                row("t_hub::ATTACH"),
                Need::Server(manage),
            ),
            (
                "integration_detach",
                row("t_hub::DETACH"),
                Need::OwnerOrServer {
                    space: Perm::SpaceDeploy,
                    server: manage,
                },
            ),
        ] {
            assert_eq!(route.need, owner(Perm::SpaceDeploy), "{name}");
            assert_eq!(
                route.case("personal"),
                Some(owner(Perm::SpaceDeploy)),
                "{name}"
            );
            assert_eq!(route.case("service"), Some(service), "{name}");
            assert_eq!(review(name), ChangeNeed::Owner(Perm::SpaceDeploy), "{name}");
        }
    }

    #[test]
    fn a_review_of_an_account_from_the_release_before_is_read() {
        // The words of before, without a key: it is then not compared.
        for word in ["viewer", "publisher", "admin"] {
            let old = json!([
                { "kind": "user_create", "name": "dora", "email": null, "role": word },
                { "kind": "user_role", "name": "dora", "id": "i", "revision": 2,
                  "was": "unknown", "role": word },
            ]);
            let read: Vec<Stored> = serde_json::from_value(old).unwrap();
            let [
                Stored::UserCreate {
                    role,
                    role_key,
                    role_revision: None,
                    ..
                },
                Stored::UserRole {
                    role: other,
                    role_key: other_key,
                    role_revision: None,
                    ..
                },
            ] = &read[..]
            else {
                panic!("{read:?}");
            };
            assert_eq!((role.as_str(), role_key.as_str()), (word, ""));
            assert_eq!((other.as_str(), other_key.as_str()), (word, ""));
        }
    }

    /// The role a review gives is the row the store has under the name, and
    /// only if it is the one noted.
    #[test]
    fn a_noted_role_is_found_by_its_key_and_its_revision() {
        let row = |key: &str, revision| RoleRow {
            kind: RoleKind::Server,
            key: key.into(),
            name: "ops".into(),
            description: String::new(),
            permissions: openseat_store::model::RolePerms::Set(Default::default()),
            reach: None,
            every_space: None,
            space_role: None,
            locked: false,
            seeded: false,
            revision,
            created_at: 0,
            updated_at: 0,
        };
        let noted = |revision| NotedRole {
            name: "ops".into(),
            key: "k1".into(),
            revision,
        };
        assert_eq!(NotedRole::of(&row("k1", 3)), noted(Some(3)));
        assert_eq!(noted(Some(3)).found(Some(row("k1", 3))), Some(row("k1", 3)));
        for (found, what) in [
            (None, "gone"),
            (Some(row("k2", 3)), "made again"),
            (Some(row("k1", 4)), "edited"),
        ] {
            assert_eq!(noted(Some(3)).found(found), None, "{what}");
        }
        // Without a revision the key alone is compared.
        assert_eq!(noted(None).found(Some(row("k1", 4))), Some(row("k1", 4)));
        assert_eq!(noted(None).found(Some(row("k2", 4))), None);
        let read: NotedRole =
            serde_json::from_value(json!({ "name": "ops", "key": "k1" })).unwrap();
        assert_eq!(read, noted(None));
    }

    #[test]
    fn the_words_of_a_galaxy_role_say_its_space_role_and_its_members() {
        let role = |space_role: Option<&str>| CreateRole {
            kind: RoleKind::Galaxy,
            name: "lead".into(),
            description: String::new(),
            permissions: vec!["galaxy.open".into()],
            reach: None,
            every_space: None,
            space_role: space_role.map(str::to_owned),
        };
        let holds = format!("It holds {}", permission_text("galaxy.open"));
        assert_eq!(
            create_role_words(&role(Some("viewer"))),
            [
                "The galaxy role lead is created.",
                holds.as_str(),
                "It gives the space role viewer in every space of the galaxy, private ones too.",
            ]
        );
        assert_eq!(
            create_role_words(&role(None))[2],
            "It gives no role in the spaces of the galaxy."
        );
        let was = shape("lead", &["galaxy.open"]);
        let mut becomes = shape("lead", &["galaxy.open", "galaxy.events.read"]);
        becomes.space_role = Some("viewer".into());
        let reaches = Reach {
            members: 3,
            galaxies: 2,
            ..Reach::default()
        };
        let gains = permission_text("galaxy.events.read");
        let gives = "in every space of the galaxy changes from none to the space role viewer.";
        assert_eq!(
            update_role_words(RoleKind::Galaxy, &was, &becomes, &reaches),
            [
                "The galaxy role lead changes.".to_owned(),
                format!("It gains {gains}"),
                format!("The role it gives {gives}"),
                "It reaches 3 members in 2 galaxies.".to_owned(),
            ]
        );
        let change = (was, becomes);
        assert_eq!(
            delete_role_words(
                RoleKind::Galaxy,
                "lead",
                Some("member"),
                &reaches,
                Some(&change)
            ),
            [
                "The galaxy role lead is deleted.".to_owned(),
                "The galaxy role member takes its place: 3 members in 2 galaxies move to it."
                    .to_owned(),
                format!("They gain {gains}"),
                format!("The role they get {gives}"),
            ]
        );
        assert_eq!(
            delete_role_words(RoleKind::Galaxy, "lead", None, &Reach::default(), None),
            [
                "The galaxy role lead is deleted.",
                "No member of a galaxy holds it.",
            ]
        );
        // A space role that galaxy roles give.
        let given = |names: &[&str]| {
            let reaches = Reach {
                given_by: names.iter().map(|n| ((*n).into(), (*n).into())).collect(),
                ..Reach::default()
            };
            let viewer = shape("viewer", &["space.open"]);
            let lines = update_role_words(RoleKind::Space, &viewer, &viewer, &reaches);
            lines.last().unwrap().clone()
        };
        assert_eq!(
            given(&["lead"]),
            "The galaxy role lead gives it in every space of the galaxy: this changes what the \
             members with this role hold there."
        );
        assert_eq!(
            given(&["lead", "owner"]),
            "The galaxy roles lead, owner give it in every space of the galaxy: this changes \
             what the members with one of these hold there."
        );
    }

    #[test]
    fn the_words_of_a_role_say_what_it_holds_and_whom_it_reaches() {
        let two = |tokens| Reach {
            users: 1,
            groups: 0,
            rules: 2,
            spaces: 1,
            tokens,
            followers: vec![
                Follower {
                    id: "1".into(),
                    label: "ci".into(),
                    user: "pub-plain".into(),
                },
                Follower {
                    id: "2".into(),
                    label: "night\u{202e}".into(),
                    user: "vwr".into(),
                },
            ],
            open_spaces: None,
            named_by: vec![("ops".into(), "k9".into())],
            ..Reach::default()
        };
        let mut was = shape("auditor", &["server.status.read", "server.users.read"]);
        was.reach = Some("viewer".into());
        was.every_space = Some("viewer".into());
        let mut becomes = shape("checker", &["server.events.read", "server.status.read"]);
        becomes.description = "Checks.".into();
        becomes.reach = Some("*".into());
        assert_eq!(
            words(&[Stored::RoleUpdate {
                role_kind: RoleKind::Server,
                key: "k".into(),
                revision: 1,
                update: UpdateRole::default(),
                was,
                becomes,
                reaches: Reach {
                    named_by: Vec::new(),
                    ..two(2)
                },
                names: Vec::new(),
            }]),
            [
                "The server role auditor changes.".to_owned(),
                "Its name changes from auditor to checker.".to_owned(),
                "Its description changes from none to \u{201c}Checks.\u{201d}.".to_owned(),
                format!("It gains {}", permission_text("server.events.read")),
                format!("It loses {}", permission_text("server.users.read")),
                "Its reach changes from the space role viewer to every space role.".to_owned(),
                "The role it gives in every space changes from the space role viewer to none."
                    .to_owned(),
                "It reaches 1 account, 0 groups, 2 access rules in 1 space.".to_owned(),
                "2 tokens follow it: ci of pub-plain, night\\u{202e} of vwr.".to_owned(),
            ]
        );
        let delete = |replacement: Option<NotedRole>, reaches| {
            words(&[Stored::RoleDelete {
                role_kind: RoleKind::Space,
                name: "deployer".into(),
                key: "k".into(),
                revision: 1,
                change: replacement.as_ref().map(|_| {
                    (
                        shape("deployer", &["space.open", "space.deploy"]),
                        shape("viewer", &["space.open", "space.runs.read"]),
                    )
                }),
                replacement,
                reaches,
            }])
        };
        assert_eq!(
            delete(Some(noted("viewer")), two(3)),
            [
                "The space role deployer is deleted.",
                "The space role viewer takes its place: 1 account, 0 groups, 2 access rules in \
                 1 space move to it.",
                "They gain space.runs.read: Read the runs of the space, without their values.",
                "They lose space.deploy: Upload, deploy, roll back and restart, and set the source.",
                "These 3 tokens are revoked: ci of pub-plain, night\\u{202e} of vwr, and 1 more.",
            ]
        );
        assert_eq!(
            delete(None, Reach::default())[1..],
            [
                "No account, group or access rule holds it.",
                "No token follows it, so none is revoked.",
            ]
        );
        // Another role that names it is another reach; a name is only words.
        let mut other = two(2);
        other.named_by[0].0 = "renamed".into();
        other.followers[0].label = "else".into();
        assert!(two(2).same_as(&other));
        other.named_by.push(("dev".into(), "k8".into()));
        assert!(!two(2).same_as(&other));
        assert!(!two(2).same_as(&two(3)));
        // The members of galaxies and the galaxy roles that give it count too.
        for change in [
            (|r| r.members = 1) as fn(&mut Reach),
            |r| r.galaxies = 1,
            |r| r.given_by.push(("lead".into(), "k7".into())),
        ] {
            let mut other = two(2);
            change(&mut other);
            assert!(!two(2).same_as(&other));
        }
        // As many tokens, and one of them another.
        let mut other = two(2);
        other.followers[1].id = "3".into();
        assert!(!two(2).same_as(&other));
        let group = |was: Option<&str>, role: Option<&str>, members| {
            words(&[Stored::GroupRole {
                name: "team".into(),
                id: "i".into(),
                revision: 1,
                was: was.map(str::to_owned),
                role: role.map(str::to_owned),
                role_key: None,
                role_revision: None,
                members,
                member_ids: None,
            }])
        };
        assert_eq!(
            group(None, Some("ops"), 2),
            [
                "The group team gets the server role ops.",
                "Its 2 members hold it at once."
            ]
        );
        assert_eq!(
            group(Some("ops"), Some("admin"), 1),
            [
                "The server role of the group team changes from ops to admin.",
                "Its 1 member holds it at once.",
                "Every member becomes an administrator.",
            ]
        );
        assert_eq!(
            group(Some("ops"), None, 0),
            [
                "The group team loses the server role ops.",
                "It has no member now."
            ]
        );
    }

    #[test]
    fn the_strength_of_each_kind_is_the_one_the_table_names() {
        let stored = |kinds: &[&str], strength: Strength| {
            for name in kinds {
                let change = stored_of_kind(name);
                assert_eq!(strength_of(&[change]), strength, "{name}");
            }
        };
        for (_, w) in changes() {
            if let Words::Of(strength, kinds) = w {
                stored(kinds, strength);
            }
        }
        let on = |self_access| Stored::Settings {
            settings: None,
            unset: Vec::new(),
            shown: Vec::new(),
            self_access,
            self_access_was: false,
        };
        assert_eq!(strength_of(&[on(None)]), Strength::Confirm);
        assert_eq!(strength_of(&[on(Some(true))]), Strength::Strong);
        // The strongest change sets the strength of the review.
        assert_eq!(
            strength_of(&[
                Stored::SecretDelete {
                    name: "A".into(),
                    force: false,
                    exists: true
                },
                Stored::DeleteSpace
            ]),
            Strength::Strong
        );
        // Every `Stored` has words: none is empty.
        for line in words(&[
            Stored::DeleteSpace,
            Stored::AddressPrimary { value: "x".into() },
        ]) {
            assert!(!line.is_empty());
        }
        assert_eq!(
            kind(&ReviewChange::SelfAccess { enabled: true }),
            "self_access"
        );
    }

    #[test]
    fn a_rollback_is_worded_with_the_version_it_replaces_and_the_settings_it_does_with() {
        let rollback = |keep_settings, was| Stored::Rollback {
            version: 2,
            version_id: "v".into(),
            was,
            was_id: None,
            keep_settings,
            shown: Vec::new(),
            schedule: None,
            space: RollbackSpace::Service,
            renders: false,
            following: false,
            approval: Vec::new(),
            by_owner: false,
        };
        let back = words(&[rollback(false, Some(5))]).join(" ");
        assert!(
            back.contains("goes back to version 2, which serves instead of version 5"),
            "{back}"
        );
        assert!(back.contains("deployed with come back"), "{back}");
        assert!(back.contains("instances are replaced"), "{back}");
        assert!(!back.contains("Git"), "{back}");
        assert!(!back.contains("schedule"), "{back}");
        let kept = words(&[rollback(true, None)]).join(" ");
        assert!(kept.contains("keeps the settings it has now"), "{kept}");
        assert!(!kept.contains("instead of version"), "{kept}");
        assert_eq!(strength_of(&[rollback(false, None)]), Strength::Confirm);
    }

    #[test]
    fn a_rollback_names_every_setting_and_the_schedule_it_changes_and_is_as_strong_as_they_are() {
        let facts = |fields: &str| ScheduleFacts {
            schedule: fields.into(),
            timezone: "UTC".into(),
            missed: Missed::Skip,
        };
        let rollback =
            |keys: &[(&str, &str, &str)], schedule, space, renders, following| Stored::Rollback {
                version: 1,
                version_id: "v".into(),
                was: Some(2),
                was_id: None,
                keep_settings: false,
                shown: keys
                    .iter()
                    .map(|(key, old, new)| Shown {
                        key: (*key).into(),
                        old: (*old).into(),
                        new: (*new).into(),
                    })
                    .collect(),
                schedule,
                space,
                renders,
                following,
                approval: Vec::new(),
                by_owner: false,
            };
        let plain = rollback(
            &[("capacity.max_instances", "2", "4")],
            None,
            RollbackSpace::Service,
            false,
            true,
        );
        let text = words(std::slice::from_ref(&plain)).join(" ");
        assert!(
            text.contains("The setting capacity.max_instances changes from 2 to 4."),
            "{text}"
        );
        assert!(
            text.contains("follows its Git source now; following stops"),
            "{text}"
        );
        assert_eq!(strength_of(&[plain]), Strength::Confirm);
        let strong = rollback(
            &[("launch.env.TOKEN", "the default", "abc")],
            None,
            RollbackSpace::Service,
            false,
            false,
        );
        assert_eq!(strength_of(&[strong]), Strength::Strong);
        // A key with no review is not a first-strength change either.
        let odd = rollback(
            &[("job.variants.a", "1", "2")],
            None,
            RollbackSpace::Service,
            false,
            false,
        );
        assert_eq!(strength_of(&[odd]), Strength::Strong);
        let removed = rollback(
            &[],
            Some(ScheduleMove {
                was: Some(facts("0 3 * * *")),
                new: None,
            }),
            RollbackSpace::Job,
            false,
            false,
        );
        let text = words(&[removed]).join(" ");
        assert!(text.contains("is removed"), "{text}");
        assert!(text.contains("no instance is replaced"), "{text}");
        assert!(!text.contains("instances are replaced"), "{text}");
        let doc = rollback(&[], None, RollbackSpace::Document, true, false);
        let text = words(&[doc]).join(" ");
        assert!(text.contains("rendered once first"), "{text}");
        let given = rollback(
            &[],
            Some(ScheduleMove {
                was: None,
                new: Some(facts("0 3 * * *")),
            }),
            RollbackSpace::Job,
            false,
            false,
        );
        assert!(words(&[given]).join(" ").contains("is given"));
    }

    /// The keys of one table of settings, from the error a deserialiser
    /// gives for a key it does not know.
    fn keys_of(section: &str) -> Vec<String> {
        let json = serde_json::json!({ section: { "zz": 1 } });
        let error = serde_json::from_value::<SpaceSettings>(json)
            .expect_err("`zz` is no setting")
            .to_string();
        let list = error.split("expected").nth(1).expect("the keys are listed");
        let list = list.split(" at line").next().unwrap_or(list);
        list.split('`')
            .skip(1)
            .step_by(2)
            .map(|k| format!("{section}.{k}"))
            .collect()
    }

    #[test]
    fn every_setting_has_a_strength_or_is_refused_by_name() {
        let mut keys = Vec::new();
        for section in [
            "capacity",
            "session",
            "launch",
            "resources",
            "retention",
            "job",
            "compat",
        ] {
            keys.extend(keys_of(section));
        }
        assert!(keys.len() > 15, "{keys:?}");
        // `launch.env` is a table of variables: each is a key of its own.
        let mut confirm = Vec::new();
        let mut strong = Vec::new();
        let mut refused = Vec::new();
        for key in keys {
            let key = if key == "launch.env" {
                "launch.env.NAME".to_owned()
            } else {
                key
            };
            match key_strength(&key) {
                Ok(Strength::Confirm) => confirm.push(key),
                Ok(Strength::Strong) => strong.push(key),
                Err(e) => {
                    assert_eq!(e.code, ErrorCode::AuthReviewRequired, "{key}");
                    assert!(e.message.contains(&key), "the refusal names {key}");
                    refused.push(key);
                }
            }
        }
        // The first strength gives no lasting access, runs no code of
        // someone's choosing and reaches nothing beyond the Hub.
        for key in [
            "capacity.max_instances",
            "retention.versions_kept",
            "resources.memory",
            "job.retries",
        ] {
            assert!(confirm.iter().any(|k| k == key), "{key} is first-strength");
        }
        // The launch command, the environment, the network, the identity
        // the space is given and what it passes on are strong.
        for key in [
            "launch.command",
            "launch.env.NAME",
            "resources.network",
            "session.identity",
            "session.pass_authorization",
            "compat.connect_identity",
        ] {
            assert!(strong.iter().any(|k| k == key), "{key} is strong");
        }
        // What has no words is exactly what this list names.
        refused.sort();
        assert_eq!(
            refused,
            ["job.missed", "job.schedule", "job.timezone"]
                .iter()
                .map(|k| k.to_string())
                .collect::<Vec<_>>(),
            "{refused:?}"
        );
        // A key that is no leaf, no key, and a variant's are refused.
        for key in ["capacity", "variants.x.params", "", "launch"] {
            assert!(key_strength(key).is_err(), "{key}");
        }
    }

    fn job_settings(
        schedule: Option<&str>,
        zone: Option<&str>,
        missed: Option<Missed>,
    ) -> SpaceSettings {
        let mut settings = SpaceSettings::default();
        settings.job.schedule = schedule.map(str::to_owned);
        settings.job.timezone = zone.map(str::to_owned);
        settings.job.missed = missed;
        settings
    }

    #[test]
    fn a_schedule_as_the_hub_shows_it_is_canonical_with_the_default_missed() {
        // Fields with extra spaces and a zone in other case come out as the
        // Hub shows a schedule; a schedule without a zone is UTC, and
        // without `missed` is skipped.
        let plain = job_settings(Some("0  7 * * *"), Some("europe/warsaw"), None);
        let shown = schedule_facts(&plain.job).unwrap().unwrap();
        assert_eq!(shown, facts("0 7 * * *", "Europe/Warsaw", Missed::Skip));
        let bare = job_settings(Some("*/15 * * * *"), None, Some(Missed::RunOnce));
        assert_eq!(
            schedule_facts(&bare.job).unwrap().unwrap(),
            facts("*/15 * * * *", "UTC", Missed::RunOnce)
        );
        assert!(
            schedule_facts(&SpaceSettings::default().job)
                .unwrap()
                .is_none()
        );
        // A schedule that does not parse is no schedule to show.
        let bad = job_settings(Some("every day"), None, None);
        assert_eq!(
            schedule_facts(&bad.job).unwrap_err().code,
            ErrorCode::ScheduleInvalid
        );
    }

    #[test]
    fn the_words_of_a_schedule_name_what_it_was_and_what_it_becomes() {
        let set = |was| Stored::ScheduleSet {
            schedule: "0 7 * * *".into(),
            timezone: Some("Europe/Warsaw".into()),
            missed: Some(Missed::RunOnce),
            now: facts("0 7 * * *", "Europe/Warsaw", Missed::RunOnce),
            was,
        };
        let first = words(&[set(None)]);
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0],
            "The space is given the schedule `0 7 * * *` in the time zone Europe/Warsaw, \
             missed firings made up once. It lasts until the next deployment, which takes the \
             schedule from the project file."
        );
        let changed = words(&[set(Some(facts("30 6 * * 1", "UTC", Missed::Skip)))]);
        assert_eq!(
            changed[0],
            "The schedule changes from `30 6 * * 1` in the time zone UTC, missed firings \
             skipped to `0 7 * * *` in the time zone Europe/Warsaw, missed firings made up \
             once. It lasts until the next deployment, which takes the schedule from the \
             project file."
        );
        let clear = words(&[Stored::ScheduleClear {
            was: facts("30 6 * * 1", "UTC", Missed::Skip),
        }]);
        assert_eq!(
            clear[0],
            "The schedule `30 6 * * 1` in the time zone UTC, missed firings skipped is \
             cleared, so the space no longer starts runs by itself. It lasts until the next \
             deployment, which takes the schedule from the project file."
        );
    }

    #[test]
    fn odd_characters_in_a_schedule_are_written_out() {
        let shown = words(&[Stored::ScheduleClear {
            was: facts("0 7 * * *\u{202e}", "UTC\u{1b}", Missed::Skip),
        }]);
        assert!(
            shown[0].contains("\\u{202e}") && shown[0].contains("\\u{001b}"),
            "{shown:?}"
        );
        assert!(!shown[0].contains('\u{202e}') && !shown[0].contains('\u{1b}'));
    }

    #[test]
    fn a_schedule_change_is_first_strength_and_the_strongest_change_sets_the_review() {
        let set = Stored::ScheduleSet {
            schedule: "0 7 * * *".into(),
            timezone: None,
            missed: None,
            now: facts("0 7 * * *", "UTC", Missed::Skip),
            was: None,
        };
        let clear = Stored::ScheduleClear {
            was: facts("0 7 * * *", "UTC", Missed::Skip),
        };
        assert_eq!(strength_of(std::slice::from_ref(&set)), Strength::Confirm);
        assert_eq!(strength_of(std::slice::from_ref(&clear)), Strength::Confirm);
        // With a secret that is added, the review is strong.
        let secret = Stored::SecretSet {
            name: "A".into(),
            sealed: String::new(),
            force: false,
            replaces: false,
        };
        assert_eq!(strength_of(&[set, secret]), Strength::Strong);
        assert_eq!(strength_of(&[clear]), Strength::Confirm);
    }

    #[test]
    fn a_stored_schedule_change_reads_back_as_it_was_written() {
        let set = Stored::ScheduleSet {
            schedule: "0 7 * * *".into(),
            timezone: Some("UTC".into()),
            missed: None,
            now: facts("0 7 * * *", "UTC", Missed::Skip),
            was: Some(facts("1 7 * * *", "UTC", Missed::Skip)),
        };
        let text = serde_json::to_string(&vec![set.clone()]).unwrap();
        assert!(text.contains("\"kind\":\"schedule_set\""), "{text}");
        let back: Vec<Stored> = serde_json::from_str(&text).unwrap();
        assert_eq!(words(&back), words(&[set]));
    }
}
