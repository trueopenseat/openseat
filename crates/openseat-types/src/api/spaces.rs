//! Spaces: create, list, read, change settings, delete.

use super::changes::Change;
use super::runs::RunState;
use super::{Method, QueryBuilder, Route, SpaceRole, Timestamp, path};
use crate::error::{Error, ErrorCode};
use crate::galaxies::OwnerKind;
use crate::id::{RunId, SpaceId, SpaceName, UserId, VersionId};
use crate::project::Visibility;
use crate::settings::{SpaceSettings, check_env_name};
use serde::{Deserialize, Serialize};

/// `GET /spaces`. Any role, scope `read`. Query [`SpaceListQuery`]; answers
/// `200` with a page of [`SpaceSummary`], only spaces the caller may see.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces");

/// `POST /spaces`. `publisher`, scope `deploy`. Body [`CreateSpace`];
/// answers `201` with [`Space`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/spaces");

/// `GET /spaces/{name}`. Space `viewer`, scope `read`. Answers `200` with
/// [`Space`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}");

/// `PATCH /spaces/{name}`. `collaborator`, scope `deploy`. Takes `If-Match`.
/// Body [`UpdateSpace`]; answers `200` with [`Space`] when only dispatch
/// settings changed, and `202` with a [`Change`] when instances must be
/// replaced. See [`SpaceUpdated`].
pub const UPDATE: Route = Route::new(Method::Patch, "/api/v1/spaces/{name}").with_if_match();

/// `DELETE /spaces/{name}`. `owner`, scope `deploy`. Answers `204`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}");

/// The path of one space.
pub fn space_path(name: &SpaceName) -> String {
    path(&GET, &[name.as_str()])
}

/// The longest external name a space may have.
pub const MAX_EXTERNAL_NAME: usize = 200;

/// The name and number another program knows a space by (stage 3b).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct External {
    /// The name the other program gave; may be empty.
    pub name: String,
    /// A number the Hub gave, unique on the server and never reused.
    pub id: i64,
}

/// What a request gives of [`External`]: only the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalName {
    pub name: String,
}

impl ExternalName {
    /// At most [`MAX_EXTERNAL_NAME`] characters and no control characters.
    pub fn check(&self) -> Result<(), Error> {
        if self.name.chars().count() > MAX_EXTERNAL_NAME {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!("an external name has at most {MAX_EXTERNAL_NAME} characters"),
            ));
        }
        if self.name.chars().any(char::is_control) {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "an external name may not hold control characters",
            ));
        }
        Ok(())
    }
}

/// What a space serves: an application that is started on demand, or the
/// output of a job that runs to completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceKind {
    Service,
    Job,
}

/// A kind that may be absent, for a space that has no type yet. It is sent
/// as the empty text then, as the type is.
pub mod optional_kind {
    use super::SpaceKind;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[allow(clippy::ref_option)] // serde passes a reference
    pub fn serialize<S: Serializer>(kind: &Option<SpaceKind>, s: S) -> Result<S::Ok, S::Error> {
        match kind {
            Some(kind) => kind.serialize(s),
            None => s.serialize_str(""),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SpaceKind>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either {
            Kind(SpaceKind),
            Text(String),
        }
        match Either::deserialize(d)? {
            Either::Kind(kind) => Ok(Some(kind)),
            Either::Text(text) if text.is_empty() => Ok(None),
            Either::Text(text) => Err(serde::de::Error::custom(format!(
                "`{text}` is not a kind of space"
            ))),
        }
    }
}

/// What a space is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceState {
    /// No version is active.
    NotDeployed,
    /// No instance; one starts on the next request.
    Idle,
    /// The first instance is starting.
    Starting,
    Serving,
    /// Every slot is in use and no further instance may start.
    AtCapacity,
    /// Instances keep crashing; the next probe start is at `next_probe_at`.
    CrashLoop,
    /// Its environment was built for another platform; deploy it again.
    PlatformChanged,
    /// A job-kind space that is deployed and has published nothing.
    NoOutput,
    /// A job-kind space with output to serve.
    Ready,
    /// A job-kind space with a run queued or running.
    Running,
}

/// The output a job-kind space serves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentOutput {
    pub run_id: RunId,
    /// The number of the version that produced it.
    pub version: u32,
}

/// The most recent run of a job-kind space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    pub id: RunId,
    pub state: RunState,
    pub reason: Option<ErrorCode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Space {
    pub id: SpaceId,
    pub name: SpaceName,
    /// The content type, for example `shiny-r`. Empty for a space that has
    /// no type yet; its first deployment gives it one.
    #[serde(rename = "type")]
    pub content_type: String,
    /// Absent, sent as the empty text, while the space has no type.
    #[serde(with = "optional_kind")]
    pub kind: Option<SpaceKind>,
    pub title: Option<String>,
    /// The name and number another program knows the space by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<External>,
    /// The owner's user name, or `galaxy:<name>` for a galaxy's space.
    pub owner: String,
    /// What kind of principal owns the space (galaxies, GX-5). `user` in the
    /// answers of older Hubs.
    #[serde(default)]
    pub owner_kind: OwnerKind,
    /// The name of the galaxy that owns the space, for a galaxy's space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub galaxy: Option<String>,
    pub visibility: Visibility,
    /// The primary address.
    pub url: String,
    pub state: SpaceState,
    /// Set in the state `crash_loop`.
    pub next_probe_at: Option<Timestamp>,
    /// The number of the active version.
    pub active_version: Option<u32>,
    /// For a job-kind space: the output it serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_output: Option<CurrentOutput>,
    /// For a job-kind space: its most recent run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<LastRun>,
    /// What was set for the space; defaults are not filled in.
    pub settings: SpaceSettings,
    pub revision: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// True when the server no longer has the space's content type: an
    /// operator's definition was removed. The space keeps running and
    /// serving, and cannot be deployed again until the type is back.
    #[serde(default, skip_serializing_if = "is_false")]
    pub type_missing: bool,
    /// Whether the space may read its own state over its Hub socket.
    #[serde(default)]
    pub self_access: bool,
    /// For the space's owner, when an integration is attached as `owner`:
    /// whether the space's current state is approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_approval: Option<super::hub_socket::OwnerApproval>,
    /// The backend the space runs on (stage 4). Absent for a space that
    /// never ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The protections its backend lacks (stage 4). A client leaves out
    /// those it does not know, from a newer Hub.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "super::backends::known"
    )]
    pub unprotected: Vec<crate::config::Protection>,
    /// Why the space is in its state, where the state alone does not say
    /// (stage 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_detail: Option<StateDetail>,
    /// The space's container-side id on a `podman` backend (stage 4.3,
    /// C76). Shown to administrators only (C125(8)); absent for a space
    /// that has none, and for every other viewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_uid: Option<u32>,
    /// What the answer to a change of settings says besides the space: that
    /// the owner's approval was not recorded, because what was stored held
    /// a key another person set (DB-31 (3)). Only the answer to such a
    /// change carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// What the nodes of the cluster publish of the space (stage 5,
    /// piece 5.2c2): per node, the instances it runs of each version, its
    /// free slots, whether it can start more, and the versions it cannot
    /// start. Empty for a Hub that is not a member of a cluster, and for
    /// a space no node says anything of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<SpaceNode>,
    /// The volumes a galaxy's space mounts. Only for a caller who holds
    /// `space.settings.read`; absent for a personal space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounts: Option<Vec<super::galaxies::SpaceMount>>,
    /// The caller's permissions in the galaxy that owns the space, sorted.
    /// Only in the answer of `GET /spaces/{name}`, and only for who may open
    /// the galaxy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub my_galaxy_permissions: Vec<String>,
    /// The caller's permissions in this space, sorted. Only in the answer of
    /// `GET /spaces/{name}`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub my_permissions: Vec<String>,
}

/// What one node of the cluster publishes of a space (stage 5, piece
/// 5.2c2). It is a few seconds old, and is not exact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceNode {
    /// The node's name.
    pub node: String,
    /// The versions the node runs instances of, with how many of each.
    pub versions: Vec<SpaceNodeVersion>,
    /// The free slots of its ready instances that take new work.
    pub free_slots: u32,
    /// Whether the node can still start an instance within its host
    /// limits.
    pub can_start: bool,
    /// The versions the node cannot start.
    pub unavailable: Vec<VersionId>,
}

/// The instances one node runs of one version of a space (stage 5, piece
/// 5.2c2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceNodeVersion {
    pub version_id: VersionId,
    pub instances: u32,
}

/// The detail of a space's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateDetail {
    /// `platform_changed`: the space's backend is no longer configured.
    BackendMissing,
    /// `platform_changed`: the runtime no longer has the image id the
    /// space's active version runs on (stage 4.3, `backend.image_missing`).
    ImageMissing,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
fn is_false(value: &bool) -> bool {
    !*value
}

/// A space in a list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceSummary {
    pub id: SpaceId,
    pub name: SpaceName,
    #[serde(rename = "type")]
    pub content_type: String,
    #[serde(with = "optional_kind")]
    pub kind: Option<SpaceKind>,
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<External>,
    pub owner: String,
    /// What kind of principal owns the space (galaxies, GX-5). `user` in the
    /// answers of older Hubs.
    #[serde(default)]
    pub owner_kind: OwnerKind,
    /// The name of the galaxy that owns the space, for a galaxy's space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub galaxy: Option<String>,
    pub visibility: Visibility,
    pub url: String,
    pub state: SpaceState,
    pub active_version: Option<u32>,
    pub updated_at: Timestamp,
    /// The owner's user id (stage 3b). Absent for a galaxy's space, and
    /// from the answers of older Hubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<UserId>,
    /// When the space was created (stage 3b). Absent from the answers of
    /// older Hubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<Timestamp>,
    /// The space's revision, for the `If-Match` of an update (stage 3b).
    /// `0` in the answers of older Hubs.
    #[serde(default)]
    pub revision: i64,
    /// The caller's role on this space. Absent when the caller may open
    /// the space only because of its visibility, and from older Hubs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub my_role: Option<SpaceRole>,
    /// The caller's permissions in this space, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub my_permissions: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Only spaces of this content type.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Only spaces owned by this user name. A galaxy's space is no account's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Only spaces of the galaxy with this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub galaxy: Option<String>,
    /// Only spaces whose name or title contains this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    /// Only the space with exactly this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `collaborator`: only spaces the caller may deploy to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RoleFilter>,
    /// `true`: only spaces with an external name and number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<bool>,
    /// Only spaces with this external name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_name: Option<String>,
    /// Only the space with this external number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<i64>,
    /// Only the space with this id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<SpaceId>,
    /// The order of the list. By name, from A to Z, when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<SpaceSort>,
}

/// The order of a list of spaces. `after` and `next` hold for each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpaceSort {
    /// By name, from A to Z.
    #[default]
    #[serde(rename = "name")]
    Name,
    /// By name, from Z to A.
    #[serde(rename = "-name")]
    NameDesc,
    /// By the time of the last change, the oldest first.
    #[serde(rename = "updated")]
    Updated,
    /// By the time of the last change, the newest first.
    #[serde(rename = "-updated")]
    UpdatedDesc,
}

impl SpaceSort {
    pub const fn as_str(self) -> &'static str {
        match self {
            SpaceSort::Name => "name",
            SpaceSort::NameDesc => "-name",
            SpaceSort::Updated => "updated",
            SpaceSort::UpdatedDesc => "-updated",
        }
    }
}

impl std::fmt::Display for SpaceSort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SpaceSort {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        [Self::Name, Self::NameDesc, Self::Updated, Self::UpdatedDesc]
            .into_iter()
            .find(|sort| sort.as_str() == text)
            .ok_or(())
    }
}

/// `owner=` takes this in place of a user name for the caller.
pub const OWNER_ME: &str = "me";

/// The role a list may be narrowed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleFilter {
    Collaborator,
}

impl std::fmt::Display for RoleFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RoleFilter::Collaborator => "collaborator",
        })
    }
}

impl SpaceListQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .opt("type", self.content_type.as_ref())
            .opt("owner", self.owner.as_ref())
            .opt("galaxy", self.galaxy.as_ref())
            .opt("q", self.q.as_ref())
            .opt("name", self.name.as_ref())
            .opt("role", self.role.as_ref())
            .opt("external", self.external.as_ref())
            .opt("external_name", self.external_name.as_ref())
            .opt("external_id", self.external_id.as_ref())
            .opt("id", self.id.as_ref())
            .opt("sort", self.sort.as_ref())
            .finish()
    }
}

/// The answer of a deletion of a space when things of it could not be
/// removed yet (stage 4, C126(5)): the space is deleted; `remains` things
/// of it wait, `openseat admin status` names them, and the Hub tries
/// again in its housekeeping. A deletion that removed everything answers
/// `204` with no body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceDeleted {
    pub remains: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSpace {
    pub name: SpaceName,
    /// Absent or empty: the space has no type until its first deployment.
    #[serde(default, rename = "type", skip_serializing_if = "String::is_empty")]
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `private` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    /// Gives the space an external name and number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalName>,
}

/// A partial update. What is absent is left alone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSpace {
    /// `null` removes the title.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::clearable::deserialize"
    )]
    pub title: Option<Option<String>>,
    /// Settings to set. A setting not named keeps its value; variables in
    /// `launch.env` are added to those already set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SpaceSettings>,
    /// Settings to return to their default, as `<table>.<key>`, for example
    /// `capacity.max_instances`; a variable as `launch.env.<NAME>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset: Vec<String>,
    /// Switches the space's access to its own state over its Hub socket.
    /// Only the owner, with a recent sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_access: Option<bool>,
}

/// The settings of a schedule, which an update of the settings does not
/// change.
const SCHEDULE_KEYS: [&str; 3] = ["job.schedule", "job.timezone", "job.missed"];

fn invalid(message: String) -> Error {
    Error::new(ErrorCode::SettingsInvalid, message)
}

impl UpdateSpace {
    /// The settings a space has after this update, from those it has now.
    /// `unset` is applied after `settings`. The result is not yet checked
    /// against the rules of [`crate::settings`].
    ///
    /// A schedule is not set here: `job.schedule`, `job.timezone` and
    /// `job.missed` are refused, set or unset, and kept as they are. A
    /// schedule is set by a deployment or by `PUT .../schedule`, which
    /// check it and record who changed it.
    pub fn apply(&self, current: &SpaceSettings) -> Result<SpaceSettings, Error> {
        // Variants are in the project file only (stage 3d).
        if self
            .settings
            .as_ref()
            .is_some_and(|patch| !patch.variants.is_empty())
            || self
                .unset
                .iter()
                .any(|key| key == "variants" || key.starts_with("variants."))
        {
            return Err(invalid(
                "`variants` are not changed here; declare them in `[variants]` of the project \
                 file and deploy it"
                    .to_owned(),
            ));
        }
        let named = self.settings.as_ref().is_some_and(|patch| {
            let job = &patch.job;
            job.schedule.is_some() || job.timezone.is_some() || job.missed.is_some()
        }) || self
            .unset
            .iter()
            .any(|key| SCHEDULE_KEYS.contains(&key.as_str()));
        if named {
            return Err(invalid(
                "`job.schedule`, `job.timezone` and `job.missed` are not changed here; set the \
                 schedule with `PUT /api/v1/spaces/{name}/schedule` (`openseat schedule`), \
                 remove it with `DELETE` there, or put it in `[job]` of the project file"
                    .to_owned(),
            ));
        }
        let mut merged = match &self.settings {
            Some(patch) => {
                let mut merged = patch.clone().or(current);
                // `or` leaves the schedule out, because a content type's
                // defaults never hold one. A patch keeps the space's own
                // unless it names it.
                let (job, own) = (&mut merged.job, &current.job);
                if job.schedule.is_none() {
                    job.schedule.clone_from(&own.schedule);
                }
                if job.timezone.is_none() {
                    job.timezone.clone_from(&own.timezone);
                }
                if job.missed.is_none() {
                    job.missed = own.missed;
                }
                merged.variants.clone_from(&current.variants);
                merged
            }
            None => current.clone(),
        };
        if self.unset.is_empty() {
            return Ok(merged);
        }
        let broken = |_| invalid("the settings could not be rewritten".to_owned());
        let mut tree = serde_json::to_value(&merged).map_err(broken)?;
        for key in &self.unset {
            if let Some(name) = key.strip_prefix("launch.env.") {
                check_env_name(name)?;
                merged.launch.env.remove(name);
                if let Some(env) = tree
                    .pointer_mut("/launch/env")
                    .and_then(|e| e.as_object_mut())
                {
                    env.remove(name);
                }
                continue;
            }
            let known = key.split_once('.').filter(|(table, field)| {
                // A setting exists if the settings accept it as unset.
                !field.contains('.')
                    && serde_json::from_value::<SpaceSettings>(
                        serde_json::json!({ *table: { *field: null } }),
                    )
                    .is_ok()
                    && *key != "launch.env"
            });
            let Some((table, field)) = known else {
                return Err(invalid(format!(
                    "`{key}` is not a setting; name one as `<table>.<key>`, for example `capacity.max_instances`, or a variable as `launch.env.<NAME>`"
                )));
            };
            if let Some(table) = tree.get_mut(table).and_then(|t| t.as_object_mut()) {
                table.remove(field);
            }
        }
        serde_json::from_value(tree).map_err(broken)
    }
}

/// The two answers of `PATCH /spaces/{name}`.
#[derive(Clone, Debug, PartialEq)]
pub enum SpaceUpdated {
    /// `200`: the change is in effect.
    Space(Box<Space>),
    /// `202`: instances are being replaced; follow the change.
    Change(Change),
}

impl SpaceUpdated {
    pub const fn http_status(&self) -> u16 {
        match self {
            SpaceUpdated::Space(_) => 200,
            SpaceUpdated::Change(_) => 202,
        }
    }

    /// Reads the answer by its status. `None` for any other status.
    pub fn from_response(status: u16, body: &str) -> Option<Result<Self, serde_json::Error>> {
        match status {
            200 => Some(serde_json::from_str(body).map(|s| SpaceUpdated::Space(Box::new(s)))),
            202 => Some(serde_json::from_str(body).map(SpaceUpdated::Change)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::changes::{ChangeKind, ChangeState};
    use super::super::testing::*;
    use super::*;
    use crate::units::ByteSize;
    use serde_json::json;

    #[test]
    fn a_request_refuses_a_setting_this_release_does_not_know() {
        // Kept stored fields (C13) do not soften what a request says.
        for body in [
            json!({"settings": {"capacity": {"future": 1}}}),
            json!({"settings": {"future": {}}}),
            json!({"settings": {"variants": {"a": {"future": 1}}}}),
        ] {
            assert!(
                serde_json::from_value::<UpdateSpace>(body.clone()).is_err(),
                "{body}"
            );
        }
        assert!(
            serde_json::from_value::<UpdateSpace>(json!({"settings": {"capacity": {}}})).is_ok()
        );
    }

    fn space() -> Space {
        let mut settings = SpaceSettings::default();
        settings.capacity.max_instances = Some(3);
        Space {
            id: "0193a5b0-0000-7000-8000-000000000010".parse().unwrap(),
            name: "sales-dashboard".parse().unwrap(),
            content_type: "shiny-r".into(),
            kind: Some(SpaceKind::Service),
            title: Some("Sales dashboard".into()),
            external: None,
            owner: "alice".into(),
            owner_kind: OwnerKind::User,
            galaxy: None,
            visibility: Visibility::AllUsers,
            url: "https://sales-dashboard.example-apps.com/".into(),
            state: SpaceState::Serving,
            next_probe_at: None,
            active_version: Some(4),
            current_output: None,
            last_run: None,
            settings,
            revision: 12,
            created_at: ts("2026-11-01T08:00:00Z"),
            updated_at: ts("2026-11-29T12:00:00Z"),
            type_missing: false,
            self_access: false,
            owner_approval: None,
            backend: None,
            unprotected: Vec::new(),
            state_detail: None,
            container_uid: None,
            note: None,
            mounts: None,
            my_galaxy_permissions: Vec::new(),
            my_permissions: Vec::new(),
            nodes: Vec::new(),
        }
    }

    #[test]
    fn a_space_shows_its_backend_and_what_it_lacks() {
        let mut space = space();
        space.backend = Some("default".into());
        space.unprotected = vec![crate::config::Protection::FsIsolation];
        space.state_detail = Some(StateDetail::BackendMissing);
        let mut json = space_json();
        json["backend"] = json!("default");
        json["unprotected"] = json!(["fs_isolation"]);
        json["state_detail"] = json!("backend_missing");
        round_trip(&space, json);
    }

    /// Absent and empty differ: absent is a Hub or a caller that is not
    /// told, `[]` a space that mounts nothing.
    #[test]
    fn a_space_lists_what_it_mounts() {
        let mut space = space();
        let mut json = space_json();
        space.mounts = Some(Vec::new());
        json["mounts"] = json!([]);
        round_trip(&space, json.clone());
        space.mounts = Some(vec![super::super::galaxies::SpaceMount {
            volume: "models".parse().unwrap(),
            path: "/mnt/models".into(),
            read_only: true,
        }]);
        json["mounts"] = json!([
            {"volume": "models", "path": "/mnt/models", "read_only": true}
        ]);
        round_trip(&space, json);
    }

    #[test]
    fn a_detail_or_protection_of_a_newer_hub_is_read() {
        let mut json = space_json();
        json["unprotected"] = json!(["fs_isolation", "gpu_isolation"]);
        // `image_missing` is known since stage 4.3: a later detail stands in.
        json["state_detail"] = json!("runtime_missing");
        let space: Space = serde_json::from_value(json).unwrap();
        assert_eq!(space.unprotected, [crate::config::Protection::FsIsolation]);
        assert_eq!(space.state_detail, Some(StateDetail::Unknown));
    }

    fn space_json() -> serde_json::Value {
        json!({
            "id": "0193a5b0-0000-7000-8000-000000000010", "name": "sales-dashboard",
            "type": "shiny-r", "kind": "service", "title": "Sales dashboard",
            "owner": "alice", "owner_kind": "user", "visibility": "all_users",
            "url": "https://sales-dashboard.example-apps.com/",
            "state": "serving", "next_probe_at": null, "active_version": 4,
            "settings": { "capacity": { "max_instances": 3 }, "session": {},
                "launch": {}, "resources": {}, "retention": {} },
            "revision": 12, "created_at": "2026-11-01T08:00:00.000Z",
            "updated_at": "2026-11-29T12:00:00.000Z", "self_access": false
        })
    }

    #[test]
    fn a_space_has_the_shape_of_the_specification() {
        round_trip(&space(), space_json());
    }

    #[test]
    fn a_space_whose_type_is_gone_says_so() {
        let mut gone = space();
        gone.type_missing = true;
        let mut json = space_json();
        json["type_missing"] = json!(true);
        round_trip(&gone, json);
    }

    #[test]
    fn every_space_state_has_its_text() {
        use SpaceState::*;
        for (state, text) in [
            (NotDeployed, "not_deployed"),
            (Idle, "idle"),
            (Starting, "starting"),
            (Serving, "serving"),
            (AtCapacity, "at_capacity"),
            (CrashLoop, "crash_loop"),
            (PlatformChanged, "platform_changed"),
        ] {
            round_trip(&state, json!(text));
        }
    }

    #[test]
    fn a_space_summary_round_trips() {
        round_trip(
            &SpaceSummary {
                id: "0193a5b0-0000-7000-8000-000000000010".parse().unwrap(),
                name: "sales-dashboard".parse().unwrap(),
                content_type: "shiny-r".into(),
                kind: Some(SpaceKind::Service),
                title: None,
                external: None,
                owner: "alice".into(),
                owner_kind: OwnerKind::User,
                galaxy: None,
                visibility: Visibility::Private,
                url: "https://sales-dashboard.example-apps.com/".into(),
                state: SpaceState::CrashLoop,
                active_version: None,
                updated_at: ts("2026-11-29T12:00:00Z"),
                owner_id: Some("0193a5b0-0000-7000-8000-000000000001".parse().unwrap()),
                created_at: Some(ts("2026-11-28T12:00:00Z")),
                revision: 3,
                my_role: None,
                my_permissions: Vec::new(),
            },
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000010", "name": "sales-dashboard",
                "type": "shiny-r", "kind": "service", "title": null, "owner": "alice",
                "owner_kind": "user",
                "visibility": "private", "url": "https://sales-dashboard.example-apps.com/",
                "state": "crash_loop", "active_version": null,
                "updated_at": "2026-11-29T12:00:00.000Z",
                "owner_id": "0193a5b0-0000-7000-8000-000000000001",
                "created_at": "2026-11-28T12:00:00.000Z", "revision": 3
            }),
        );
    }

    #[test]
    fn an_answer_without_the_new_fields_still_reads() {
        // The answers of a Hub from before galaxies.
        let mut old = space_json();
        old.as_object_mut().unwrap().remove("owner_kind").unwrap();
        let space: Space = serde_json::from_value(old).unwrap();
        assert_eq!(space.owner_kind, OwnerKind::User);
        assert_eq!(space.galaxy, None);
        let summary: SpaceSummary = serde_json::from_value(json!({
            "id": "0193a5b0-0000-7000-8000-000000000010", "name": "sales-dashboard",
            "type": "shiny-r", "kind": "service", "title": null, "owner": "alice",
            "visibility": "private", "url": "https://sales-dashboard.example-apps.com/",
            "state": "crash_loop", "active_version": null,
            "updated_at": "2026-11-29T12:00:00.000Z",
            "owner_id": "0193a5b0-0000-7000-8000-000000000001",
            "created_at": "2026-11-28T12:00:00.000Z", "revision": 3
        }))
        .unwrap();
        assert_eq!(summary.owner_kind, OwnerKind::User);
        assert_eq!(summary.galaxy, None);
    }

    #[test]
    fn creating_a_space_round_trips_and_refuses_bad_input() {
        let body = json!({"name": "sales-dashboard", "type": "shiny-r", "visibility": "public"});
        round_trip(
            &CreateSpace {
                name: "sales-dashboard".parse().unwrap(),
                content_type: "shiny-r".into(),
                title: None,
                visibility: Some(Visibility::Public),
                external: None,
            },
            body.clone(),
        );
        refuses_unknown::<CreateSpace>(body);
        // The name is checked as it is read.
        for bad in ["Sales", "a/b", "", "-x", "x.y"] {
            assert!(
                serde_json::from_value::<CreateSpace>(json!({"name": bad, "type": "shiny-r"}))
                    .is_err(),
                "{bad}"
            );
        }
        // The owner is the caller, never a field.
        assert!(
            serde_json::from_value::<CreateSpace>(
                json!({"name": "x", "type": "shiny-r", "owner": "mallory"})
            )
            .is_err()
        );
    }

    #[test]
    fn an_update_round_trips_and_refuses_unknown_fields_at_any_depth() {
        let mut settings = SpaceSettings::default();
        settings.resources.memory = Some(ByteSize::from_gib(4));
        let update = UpdateSpace {
            title: Some(None),
            settings: Some(settings),
            unset: vec!["capacity.max_instances".into()],
            self_access: None,
        };
        let body: serde_json::Value = serde_json::from_str(
            r#"{"title": null,
                "settings": {"capacity": {}, "session": {}, "launch": {},
                             "resources": {"memory": "4GiB"}, "retention": {}},
                "unset": ["capacity.max_instances"]}"#,
        )
        .unwrap();
        round_trip(&update, body);
        round_trip(&UpdateSpace::default(), json!({}));
        refuses_unknown::<UpdateSpace>(json!({"title": "T"}));
        assert!(
            serde_json::from_value::<UpdateSpace>(
                json!({"settings": {"capacity": {"max_instancez": 1}}})
            )
            .is_err()
        );
        // Visibility and owner are not settings.
        assert!(serde_json::from_value::<UpdateSpace>(json!({"visibility": "public"})).is_err());
    }

    #[test]
    fn applying_an_update_sets_what_is_named_and_keeps_the_rest() {
        let mut current = SpaceSettings::default();
        current.capacity.max_instances = Some(3);
        current.capacity.min_instances = Some(1);
        current.launch.env.insert("A".into(), "1".into());
        current.launch.env.insert("B".into(), "2".into());

        let mut patch = SpaceSettings::default();
        patch.capacity.max_instances = Some(5);
        patch.launch.env.insert("B".into(), "two".into());
        patch.launch.env.insert("C".into(), "3".into());
        let update = UpdateSpace {
            title: None,
            settings: Some(patch),
            unset: vec!["capacity.min_instances".into(), "launch.env.A".into()],
            self_access: None,
        };

        let after = update.apply(&current).unwrap();
        assert_eq!(after.capacity.max_instances, Some(5));
        assert_eq!(after.capacity.min_instances, None);
        let env: Vec<_> = after.launch.env.iter().collect();
        assert_eq!(
            env,
            [
                (&"B".to_owned(), &"two".to_owned()),
                (&"C".to_owned(), &"3".to_owned())
            ]
        );
        // Nothing named: nothing changes.
        assert_eq!(UpdateSpace::default().apply(&current).unwrap(), current);
    }

    #[test]
    fn an_update_keeps_the_schedule_and_refuses_to_change_it() {
        let mut current = SpaceSettings::default();
        current.job.schedule = Some("0 7 * * 1-5".into());
        current.job.timezone = Some("Europe/Warsaw".into());
        current.job.missed = Some(crate::schedule::Missed::RunOnce);
        let mut patch = SpaceSettings::default();
        patch.job.retries = Some(2);
        let update = UpdateSpace {
            settings: Some(patch),
            ..UpdateSpace::default()
        };
        let after = update.apply(&current).unwrap();
        assert_eq!(after.job.retries, Some(2));
        assert_eq!(after.job.schedule, current.job.schedule);
        assert_eq!(after.job.timezone, current.job.timezone);
        assert_eq!(after.job.missed, current.job.missed);
        let mut refused = Vec::new();
        for key in ["schedule", "timezone", "missed"] {
            let value = if key == "missed" { "skip" } else { "UTC" };
            let patch: SpaceSettings =
                serde_json::from_value(json!({ "job": { key: value } })).unwrap();
            refused.push(UpdateSpace {
                settings: Some(patch),
                ..UpdateSpace::default()
            });
            refused.push(UpdateSpace {
                unset: vec![format!("job.{key}")],
                ..UpdateSpace::default()
            });
        }
        for update in refused {
            let e = update.apply(&current).unwrap_err();
            assert_eq!(e.code, ErrorCode::SettingsInvalid, "{update:?}");
            assert!(e.message.contains("/schedule"), "{e}");
        }
    }

    #[test]
    fn an_update_keeps_the_variants_and_refuses_to_change_them() {
        let mut current = SpaceSettings::default();
        current.variants.insert(
            crate::params::VariantName::parse("apac").unwrap(),
            serde_json::from_value(json!({ "params": { "region": "APAC" } })).unwrap(),
        );
        let mut patch = SpaceSettings::default();
        patch.job.retries = Some(1);
        let after = UpdateSpace {
            settings: Some(patch.clone()),
            unset: vec!["job.run_timeout".into()],
            ..UpdateSpace::default()
        }
        .apply(&current)
        .unwrap();
        assert_eq!(after.variants, current.variants);
        assert_eq!(after.job.retries, Some(1));
        let mut set = patch;
        set.variants = current.variants.clone();
        for update in [
            UpdateSpace {
                settings: Some(set),
                ..UpdateSpace::default()
            },
            UpdateSpace {
                unset: vec!["variants".into()],
                ..UpdateSpace::default()
            },
            UpdateSpace {
                unset: vec!["variants.apac".into()],
                ..UpdateSpace::default()
            },
        ] {
            let e = update.apply(&current).unwrap_err();
            assert_eq!(e.code, ErrorCode::SettingsInvalid, "{update:?}");
            assert!(e.message.contains("project"), "{e}");
        }
        // Sent as JSON, as `PATCH` gets it.
        let sent: UpdateSpace = serde_json::from_value(
            json!({ "settings": { "variants": { "emea": { "params": {} } } } }),
        )
        .unwrap();
        assert_eq!(
            sent.apply(&current).unwrap_err().code,
            ErrorCode::SettingsInvalid
        );
    }

    #[test]
    fn unsetting_something_that_is_not_a_setting_is_refused() {
        let current = SpaceSettings::default();
        for bad in [
            "max_instances",
            "capacity",
            "capacity.max_instancez",
            "capacity.max_instances.x",
            "nonsense.key",
            "launch.env",
            "launch.env.",
            "launch.env.NOT-A-NAME",
            "",
            ".",
        ] {
            let update = UpdateSpace {
                unset: vec![bad.into()],
                ..UpdateSpace::default()
            };
            let err = update.apply(&current).unwrap_err();
            assert_eq!(err.code, ErrorCode::SettingsInvalid, "{bad}");
        }
        // Unsetting a known setting that has no value is fine.
        let update = UpdateSpace {
            unset: vec!["launch.command".into(), "retention.versions_kept".into()],
            ..UpdateSpace::default()
        };
        assert_eq!(update.apply(&current).unwrap(), current);
    }

    #[test]
    fn the_answer_of_an_update_is_read_by_its_status() {
        let body = space_json().to_string();
        let got = SpaceUpdated::from_response(200, &body).unwrap().unwrap();
        assert_eq!(got, SpaceUpdated::Space(Box::new(space())));
        assert_eq!(got.http_status(), 200);

        let change = Change {
            id: "0193a5b0-0000-7000-8000-000000000020".parse().unwrap(),
            space: "sales-dashboard".parse().unwrap(),
            kind: ChangeKind::Settings,
            state: ChangeState::Starting,
            error: None,
            note: None,
            created_at: ts("2026-11-29T12:00:00Z"),
            finished_at: None,
        };
        let body = serde_json::to_string(&change).unwrap();
        let got = SpaceUpdated::from_response(202, &body).unwrap().unwrap();
        assert_eq!(got.http_status(), 202);
        assert_eq!(got, SpaceUpdated::Change(change));
        assert!(SpaceUpdated::from_response(409, "{}").is_none());
        assert!(SpaceUpdated::from_response(200, "{}").unwrap().is_err());
    }

    #[test]
    fn space_paths_and_queries() {
        assert_eq!(LIST.path, "/api/v1/spaces");
        assert_eq!(
            space_path(&"sales-dashboard".parse().unwrap()),
            "/api/v1/spaces/sales-dashboard"
        );
        assert_eq!(UPDATE.relative(), "/spaces/{name}");
        let q = SpaceListQuery {
            limit: Some(20),
            after: Some("0193".into()),
            content_type: Some("shiny-r".into()),
            owner: Some("alice".into()),
            q: Some("sales & more".into()),
            ..SpaceListQuery::default()
        };
        assert_eq!(
            q.to_query(),
            "?limit=20&after=0193&type=shiny-r&owner=alice&q=sales%20%26%20more"
        );
        round_trip(
            &q,
            json!({"limit": 20, "after": "0193", "type": "shiny-r", "owner": "alice", "q": "sales & more"}),
        );
        refuses_unknown::<SpaceListQuery>(json!({"type": "shiny-r"}));
        let q = SpaceListQuery {
            owner: Some(OWNER_ME.into()),
            role: Some(RoleFilter::Collaborator),
            external: Some(true),
            external_name: Some("a b".into()),
            external_id: Some(7),
            id: Some("0193a5b0-0000-7000-8000-000000000010".parse().unwrap()),
            name: Some("sales".into()),
            ..SpaceListQuery::default()
        };
        assert_eq!(
            q.to_query(),
            "?owner=me&name=sales&role=collaborator&external=true&external_name=a%20b\
             &external_id=7&id=0193a5b0-0000-7000-8000-000000000010"
        );
    }

    #[test]
    fn a_list_takes_four_sorts_and_a_row_carries_the_callers_role() {
        for (text, sort) in [
            ("name", SpaceSort::Name),
            ("-name", SpaceSort::NameDesc),
            ("updated", SpaceSort::Updated),
            ("-updated", SpaceSort::UpdatedDesc),
        ] {
            assert_eq!(text.parse(), Ok(sort));
            assert_eq!(sort.to_string(), text);
            round_trip(&sort, json!(text));
            let q = SpaceListQuery {
                sort: Some(sort),
                ..SpaceListQuery::default()
            };
            assert_eq!(q.to_query(), format!("?sort={text}"));
            round_trip(&q, json!({ "sort": text }));
        }
        assert!("newest".parse::<SpaceSort>().is_err());
        assert!(serde_json::from_value::<SpaceListQuery>(json!({"sort": "role"})).is_err());
        // The role is sent when there is one, and an older Hub's row,
        // which has none, still reads.
        let mut row = json!({
            "id": "0193a5b0-0000-7000-8000-000000000010", "name": "sales", "type": "",
            "kind": "", "title": null, "owner": "alice", "visibility": "private",
            "url": "https://sales.apps.example/", "state": "not_deployed",
            "active_version": null, "updated_at": "2026-11-29T12:00:00.000Z"
        });
        let old: SpaceSummary = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(old.my_role, None);
        row["my_role"] = json!("collaborator");
        let new: SpaceSummary = serde_json::from_value(row).unwrap();
        assert_eq!(new.my_role, Some(SpaceRole::Collaborator));
        assert_eq!(
            serde_json::to_value(&new).unwrap()["my_role"],
            "collaborator"
        );
    }

    #[test]
    fn a_space_without_a_type_has_an_empty_type_and_kind() {
        let mut typeless = space();
        typeless.content_type = String::new();
        typeless.kind = None;
        typeless.external = Some(External {
            name: "My report".into(),
            id: 12,
        });
        let mut json = space_json();
        json["type"] = json!("");
        json["kind"] = json!("");
        json["external"] = json!({"name": "My report", "id": 12});
        round_trip(&typeless, json.clone());
        json["kind"] = json!("other");
        assert!(serde_json::from_value::<Space>(json).is_err());
    }

    #[test]
    fn a_space_may_be_created_without_a_type_and_with_an_external_name() {
        let create: CreateSpace =
            serde_json::from_value(json!({"name": "x", "external": {"name": ""}})).unwrap();
        assert_eq!(create.content_type, "");
        assert_eq!(
            create.external,
            Some(ExternalName {
                name: String::new()
            })
        );
        assert!(create.external.unwrap().check().is_ok());
        let long = ExternalName {
            name: "é".repeat(MAX_EXTERNAL_NAME + 1),
        };
        assert_eq!(long.check().unwrap_err().code, ErrorCode::RequestInvalid);
        let exact = ExternalName {
            name: "é".repeat(MAX_EXTERNAL_NAME),
        };
        assert!(exact.check().is_ok());
        let control = ExternalName {
            name: "a\nb".into(),
        };
        assert!(control.check().is_err());
        refuses_unknown::<ExternalName>(json!({"name": "x"}));
    }
}
