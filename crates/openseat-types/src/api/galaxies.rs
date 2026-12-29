//! The routes and bodies of galaxies, their members and volumes, and of
//! offers of their spaces (design `galaxies.md`, part A §7).

use super::access::AccessRule;
use super::hub_socket::Attachment;
use super::roles::Answered;
use super::sources::Source;
use super::spaces::Space;
use super::{Method, PrincipalKind, Route, Timestamp, path};
use crate::config::BackendKind;
use crate::galaxies::{GalaxyBounds, GalaxyName, VolumeName};
use crate::id::{GalaxyId, SpaceName, VolumeId};
use serde::{Deserialize, Serialize};

/// `GET /galaxies`. `account.read`. Query [`super::PageQuery`]; answers `200`
/// with a page of [`Galaxy`]: those the caller may open, by name.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/galaxies");

/// `POST /galaxies`. `server.galaxies.create`. Body [`CreateGalaxy`]; answers
/// `201` with [`Galaxy`]. A name that a space's name or an alias stands in the
/// way of is `conflict.address_taken`. So is the name of a space or an alias
/// that begins with a galaxy's name and `--`, whoever asks: that answer tells
/// that there is a galaxy of this name, also to who may not open it (GX-77).
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/galaxies");

/// `GET /galaxies/{galaxy}`. `galaxy.open`. Answers `200` with [`Galaxy`].
/// Without the permission the answer of every route of a galaxy is
/// `galaxy.not_found`, as for a name that no galaxy has.
pub const GET: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}");

/// `PATCH /galaxies/{galaxy}`. `galaxy.settings.edit`. Takes `If-Match`. Body
/// [`UpdateGalaxy`]; answers `200` with [`Galaxy`].
pub const UPDATE: Route = Route::new(Method::Patch, "/api/v1/galaxies/{galaxy}").with_if_match();

/// `DELETE /galaxies/{galaxy}`. `galaxy.delete`. Takes `If-Match`. Answers
/// `204`; a galaxy with a space or a volume is `galaxy.not_empty`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/galaxies/{galaxy}").with_if_match();

/// `GET /galaxies/{galaxy}/members`. `galaxy.open`. Answers `200` with a list
/// of [`GalaxyMember`]: the accounts by name, those that are disabled
/// included, then the groups by name. A galaxy has at most 1,000 members, so
/// the list has no pages.
pub const MEMBERS: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}/members");

/// `PUT /galaxies/{galaxy}/members/{kind}/{name}`. `galaxy.members.manage`.
/// Takes `If-Match`: the revision of the member, `0` for who is none. `kind`
/// is `user` or `group`. Body [`PutMember`]; answers `200` with
/// [`GalaxyMember`].
pub const PUT_MEMBER: Route = Route::new(
    Method::Put,
    "/api/v1/galaxies/{galaxy}/members/{kind}/{name}",
)
.with_if_match();

/// `DELETE /galaxies/{galaxy}/members/{kind}/{name}`.
/// `galaxy.members.manage`. Takes `If-Match`: the revision of the member.
/// Answers `204`; who is no member is `request.not_found`.
pub const DELETE_MEMBER: Route = Route::new(
    Method::Delete,
    "/api/v1/galaxies/{galaxy}/members/{kind}/{name}",
)
.with_if_match();

/// `GET /galaxies/{galaxy}/events`. `galaxy.events.read`. Query
/// [`super::logs::HubEventsQuery`]. Answers `200` with a page of
/// [`super::logs::HubEvent`], oldest first: those of this galaxy only. A page
/// may hold fewer events than `limit`, or none, and still have a `next`: the
/// Hub looks through a bounded number of its events for one answer.
pub const EVENTS: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}/events");

/// `PUT /galaxies/{galaxy}/bounds`. `server.galaxies.manage`. Takes
/// `If-Match`. Body [`PutBounds`]; answers `200` with [`Galaxy`]. A bound below
/// what the galaxy has takes nothing away: it refuses what would be new.
pub const PUT_BOUNDS: Route =
    Route::new(Method::Put, "/api/v1/galaxies/{galaxy}/bounds").with_if_match();

/// `GET /galaxies/{galaxy}/spaces`. `galaxy.open`. Query
/// [`super::spaces::SpaceListQuery`] without `galaxy`; answers `200` with a
/// page of [`super::spaces::SpaceSummary`]: the spaces of the galaxy that the
/// caller may open.
pub const SPACES: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}/spaces");

/// `POST /galaxies/{galaxy}/spaces`. `galaxy.spaces.create`. Body
/// [`super::spaces::CreateSpace`]; answers `201` with [`Space`]. The galaxy
/// owns the space. The caller gets the role `collaborator` in it, by a rule
/// that counts while the caller is a member of the galaxy. A galaxy that has
/// as many spaces as it may is `galaxy.at_limit`.
pub const CREATE_SPACE: Route = Route::new(Method::Post, "/api/v1/galaxies/{galaxy}/spaces");

/// `POST /galaxies/{galaxy}/spaces/{space}/adopt`. `galaxy.spaces.create`, and
/// `space.delete` in the space. Body [`NoFields`]; answers `200` with
/// [`Space`]. Moves a personal space into the galaxy: only the account that
/// owns it, or an administrator, does. That account keeps the role
/// `collaborator`, by a rule that counts while it is a member of the galaxy.
/// The owner's approval and the viewers' consent end, and the space's
/// notification is suspended. A space that does not exist, or that the caller
/// may not open, is `galaxy.space_not_in`; one that a galaxy owns already is
/// `space.galaxy_owned`; one with an integration attached as its owner's is
/// `galaxy.owner_attachment`; one with a deployment or a change under way is
/// `deploy.in_progress`.
pub const ADOPT: Route = Route::new(
    Method::Post,
    "/api/v1/galaxies/{galaxy}/spaces/{space}/adopt",
);

/// `PUT /galaxies/{galaxy}/spaces/{space}/offer`. `galaxy.spaces.transfer`, and
/// every permission in the space. Body [`PutOffer`]; answers `200` with
/// [`Offer`]. The account may accept within seven days. A space has one offer:
/// another one while it is live is `conflict.revision`. A space that is not in
/// the galaxy, or that the caller may not open, is `galaxy.space_not_in`.
pub const PUT_OFFER: Route = Route::new(
    Method::Put,
    "/api/v1/galaxies/{galaxy}/spaces/{space}/offer",
);

/// `DELETE /galaxies/{galaxy}/spaces/{space}/offer`. `galaxy.spaces.transfer`.
/// Withdraws the offer, whoever made it. Answers `204`; without an offer
/// `offer.not_found`.
pub const DELETE_OFFER: Route = Route::new(
    Method::Delete,
    "/api/v1/galaxies/{galaxy}/spaces/{space}/offer",
);

/// `GET /galaxies/{galaxy}/offers`. `galaxy.spaces.transfer`. Answers `200`
/// with a list of [`Offer`]: the live offers of the galaxy's spaces that the
/// caller may open, the oldest first. How much comes with a space is told only
/// to the account it is offered to.
pub const SPACE_OFFERS: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}/offers");

/// `GET /offers`. `account.read`. Answers `200` with a list of [`Offer`]: the
/// live offers to the caller, the oldest first.
pub const OFFERS: Route = Route::new(Method::Get, "/api/v1/offers");

/// `POST /spaces/{name}/accept`. The account that the offer names, with
/// `server.spaces.create`. Body [`NoFields`]; answers `200` with
/// [`Accepted`]. The account owns the space from then on. The rules that
/// count for members of the galaxy and the mounts of its volumes end, and so
/// do the viewers' consent and the notification. To every other account, and
/// where the account that made the offer may not make it any more, the answer
/// is `offer.not_found`; past its time `offer.expired`.
pub const ACCEPT: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/accept");

/// `POST /spaces/{name}/decline`. As [`ACCEPT`], and ends the offer. Body
/// [`NoFields`]; answers `204`.
pub const DECLINE: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/decline");

/// `GET /galaxies/{galaxy}/volumes`. `galaxy.open`. Answers `200` with a list
/// of [`Volume`], by name: those of every state, the deleted ones that can
/// still be restored included.
pub const VOLUMES: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}/volumes");

/// `GET /galaxies/{galaxy}/volumes/{volume}`. `galaxy.open`. Query
/// [`VolumeQuery`]; answers `200` with [`Volume`]. With `measure=true` the
/// Hub counts now what the volume holds, which can take minutes: that needs
/// `galaxy.volumes.manage`. A Hub node counts two volumes at a time for this
/// route; one more is `deploy.in_progress`. A name that no volume of the
/// galaxy has is `volume.not_found`, on every route of a volume.
pub const VOLUME: Route = Route::new(Method::Get, "/api/v1/galaxies/{galaxy}/volumes/{volume}");

/// `POST /galaxies/{galaxy}/volumes`. `galaxy.volumes.manage`. Body
/// [`CreateVolume`]; answers `201` with [`Volume`] when its storage is made.
/// Until then the volume is listed as `creating`. When the storage cannot be
/// made, the answer has the reason, and so has the galaxy's event
/// `volume.create_failed`; the volume goes away. The `detail` of the error
/// then has `made: false`. Without it nobody knows: look for the volume
/// before you ask again.
pub const CREATE_VOLUME: Route = Route::new(Method::Post, "/api/v1/galaxies/{galaxy}/volumes");

/// `PATCH /galaxies/{galaxy}/volumes/{volume}`. `galaxy.volumes.manage`. Takes
/// `If-Match`. Body [`UpdateVolume`]; answers `200` with [`Volume`]. The
/// quota is stored before the writers are changed. When the writers are
/// refused after it, the `detail` of the error has `quota_made: true`: the
/// new quota stays, and the volume has a new revision.
pub const UPDATE_VOLUME: Route =
    Route::new(Method::Patch, "/api/v1/galaxies/{galaxy}/volumes/{volume}").with_if_match();

/// `DELETE /galaxies/{galaxy}/volumes/{volume}`. `galaxy.volumes.manage`.
/// Takes `If-Match`. Answers `200` with [`Volume`], whose `delete_after` says
/// until when it can be restored. A volume that a space mounts is
/// `volume.in_use`.
pub const DELETE_VOLUME: Route =
    Route::new(Method::Delete, "/api/v1/galaxies/{galaxy}/volumes/{volume}").with_if_match();

/// `POST /galaxies/{galaxy}/volumes/{volume}/restore`.
/// `server.galaxies.manage`. Body [`NoFields`]; answers `200` with
/// [`Volume`]. Brings back a deleted volume whose data is not removed yet.
pub const RESTORE_VOLUME: Route = Route::new(
    Method::Post,
    "/api/v1/galaxies/{galaxy}/volumes/{volume}/restore",
);

/// `PUT /galaxies/{galaxy}/volumes/{volume}/mounts/{space}`.
/// `galaxy.volumes.manage`, and `space.settings.edit` in the space. Body
/// [`PutMount`]; answers `202` with the [`super::changes::Change`] that
/// replaces the instances of the space, or `200` with [`Volume`] when it runs
/// none. A space that is not in the galaxy, or that the caller may not open,
/// is `galaxy.space_not_in`.
pub const PUT_MOUNT: Route = Route::new(
    Method::Put,
    "/api/v1/galaxies/{galaxy}/volumes/{volume}/mounts/{space}",
);

/// `DELETE /galaxies/{galaxy}/volumes/{volume}/mounts/{space}`. As
/// [`PUT_MOUNT`], with no body: takes the volume from the space. Its data
/// stays.
pub const DELETE_MOUNT: Route = Route::new(
    Method::Delete,
    "/api/v1/galaxies/{galaxy}/volumes/{volume}/mounts/{space}",
);

/// The path of the volumes of a galaxy.
pub fn volumes_path(galaxy: &GalaxyName) -> String {
    path(&VOLUMES, &[galaxy.as_str()])
}

/// The path of one volume.
pub fn volume_path(galaxy: &GalaxyName, volume: &VolumeName) -> String {
    path(&VOLUME, &[galaxy.as_str(), volume.as_str()])
}

/// The path that restores a volume.
pub fn restore_volume_path(galaxy: &GalaxyName, volume: &VolumeName) -> String {
    path(&RESTORE_VOLUME, &[galaxy.as_str(), volume.as_str()])
}

/// The path of the mount of a volume in a space.
pub fn mount_path(galaxy: &GalaxyName, volume: &VolumeName, space: &SpaceName) -> String {
    let names = [galaxy.as_str(), volume.as_str(), space.as_str()];
    path(&PUT_MOUNT, &names)
}

/// The path of the bounds of a galaxy.
pub fn bounds_path(galaxy: &GalaxyName) -> String {
    path(&PUT_BOUNDS, &[galaxy.as_str()])
}

/// The path of the spaces of a galaxy.
pub fn spaces_path(galaxy: &GalaxyName) -> String {
    path(&SPACES, &[galaxy.as_str()])
}

/// The path that moves a space into a galaxy.
pub fn adopt_path(galaxy: &GalaxyName, space: &SpaceName) -> String {
    path(&ADOPT, &[galaxy.as_str(), space.as_str()])
}

/// The path of the offer of a galaxy's space.
pub fn offer_path(galaxy: &GalaxyName, space: &SpaceName) -> String {
    path(&PUT_OFFER, &[galaxy.as_str(), space.as_str()])
}

/// The path of the offers of a galaxy's spaces.
pub fn space_offers_path(galaxy: &GalaxyName) -> String {
    path(&SPACE_OFFERS, &[galaxy.as_str()])
}

/// The path that accepts the offer of a space.
pub fn accept_path(space: &SpaceName) -> String {
    path(&ACCEPT, &[space.as_str()])
}

/// The path that declines the offer of a space.
pub fn decline_path(space: &SpaceName) -> String {
    path(&DECLINE, &[space.as_str()])
}

/// The path of one galaxy.
pub fn galaxy_path(galaxy: &GalaxyName) -> String {
    path(&GET, &[galaxy.as_str()])
}

/// The path of the members of a galaxy.
pub fn members_path(galaxy: &GalaxyName) -> String {
    path(&MEMBERS, &[galaxy.as_str()])
}

/// The path of the events of a galaxy.
pub fn events_path(galaxy: &GalaxyName) -> String {
    path(&EVENTS, &[galaxy.as_str()])
}

/// The path of one member of a galaxy.
pub fn member_path(galaxy: &GalaxyName, kind: PrincipalKind, name: &str) -> String {
    let kind = match kind {
        PrincipalKind::User => "user",
        PrincipalKind::Group => "group",
    };
    path(&PUT_MEMBER, &[galaxy.as_str(), kind, name])
}

/// The galaxies that an act on an account left with no owner who can sign
/// in. The act is made all the same; an administrator gives each a new owner.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerlessGalaxies {
    /// The names of those that the caller may open, sorted.
    #[serde(default)]
    pub named: Vec<GalaxyName>,
    /// How many more there are.
    #[serde(default)]
    pub others: u64,
}

impl OwnerlessGalaxies {
    pub fn is_empty(&self) -> bool {
        self.named.is_empty() && self.others == 0
    }
}

/// A galaxy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Galaxy {
    pub id: GalaxyId,
    pub name: GalaxyName,
    pub title: String,
    pub description: String,
    pub revision: i64,
    pub created_at: Timestamp,
    pub bounds: GalaxyBounds,
    pub counts: GalaxyCounts,
    /// The caller's permissions in this galaxy, sorted.
    #[serde(default)]
    pub my_galaxy_permissions: Vec<String>,
}

/// What a galaxy has now, beside its bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalaxyCounts {
    pub spaces: u64,
    pub volumes: u64,
    /// The sum of the quotas of its volumes, in bytes.
    pub quota_used: u64,
}

/// The body that makes a galaxy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateGalaxy {
    pub name: GalaxyName,
    /// At most 100 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// At most 1000 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The user name of the first owner; the caller when absent (GX-6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// The body that changes a galaxy: a field that is absent is kept. The name
/// never changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateGalaxy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The body that sets the bounds of a galaxy: one that is absent is kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutBounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_spaces: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_volumes: Option<u32>,
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_quota: Option<u64>,
}

/// An account or a group that is a member of a galaxy, and its galaxy role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalaxyMember {
    pub kind: Answered<PrincipalKind>,
    /// The user name or group name.
    pub name: String,
    /// The name of a galaxy role.
    pub role: String,
    /// What a change or a removal of the member sends as `If-Match`; `0`
    /// makes a member, and is refused when there is one.
    pub revision: i64,
}

/// The body that gives a member its role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutMember {
    /// The name of a galaxy role.
    pub role: String,
}

/// Where a volume is in its life (design, §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeState {
    Creating,
    Ready,
    /// A measured volume that holds more than its quota.
    OverQuota,
    /// Deleted, and can still be restored.
    Deleting,
    /// Its data is being removed.
    Removing,
    /// A state this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// How a volume's quota is kept (GX-29).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaMethod {
    /// The file system stops a write above the quota.
    Hard,
    /// The use is counted now and then; a write is not stopped.
    Measured,
    /// A method this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

/// A volume of a galaxy. Sizes are in bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub id: VolumeId,
    pub name: VolumeName,
    pub kind: BackendKind,
    /// The backend entry of a `podman` volume.
    pub backend: Option<String>,
    pub quota: u64,
    pub method: QuotaMethod,
    /// What it held when it was last measured.
    pub used: Option<u64>,
    pub measured_at: Option<Timestamp>,
    pub state: VolumeState,
    /// Whether more than one space may mount it to write.
    pub shared_writers: bool,
    /// The files in it that other spaces cannot use, at the last measurement.
    pub unshared_files: Option<u64>,
    pub revision: i64,
    pub mounts: Vec<Mount>,
    /// Until when a deleted volume can be restored; absent for another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<Timestamp>,
    /// What the answer to a change warns of, each a sentence; absent when
    /// there is nothing, and in the answer to a read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The query of [`VOLUME`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeQuery {
    /// Whether to count now what the volume holds, instead of answering with
    /// the last measurement.
    #[serde(default)]
    pub measure: bool,
}

/// The body that makes a volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateVolume {
    pub name: VolumeName,
    pub kind: BackendKind,
    /// The backend entry, for a `podman` volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// In bytes.
    pub quota: u64,
    #[serde(default)]
    pub shared_writers: bool,
}

/// The body that changes a volume: a field that is absent is kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateVolume {
    /// In bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_writers: Option<bool>,
}

/// A mount, as a [`Volume`] lists it: the space that has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    pub space: SpaceName,
    /// Where the space sees the volume, under `/mnt`.
    pub path: String,
    pub read_only: bool,
}

/// A mount, as a [`Space`](super::spaces::Space) lists it: the volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceMount {
    pub volume: VolumeName,
    pub path: String,
    pub read_only: bool,
}

/// The body that mounts a volume in a space. Both fields are required: a
/// forgotten `read_only` must not let a space write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutMount {
    pub path: String,
    pub read_only: bool,
}

/// An offer of a galaxy's space to an account (GX-18).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub space: SpaceName,
    /// The galaxy that owns the space.
    pub galaxy: GalaxyName,
    /// The user name of the account that may accept it.
    pub to_user: String,
    /// The user name of the account that made it.
    pub by_user: String,
    pub expires_at: Timestamp,
    /// How many secrets come with the space. This and the three that follow
    /// are told to the account the space is offered to, in the list of its
    /// offers, so that it can ask before it accepts; what they are, it is
    /// told when it has accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_count: Option<u64>,
    /// How many integrations are attached to the space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_count: Option<u64>,
    /// How many rules of access the space keeps. Those that are bound to the
    /// galaxy end with the move and are not counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_count: Option<u64>,
    /// Whether the space has a Git source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_source: Option<bool>,
}

/// The body that offers a space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutOffer {
    /// A user name.
    pub to_user: String,
}

/// The body `{}` of an act that needs nothing said.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoFields {}

/// The answer to an accepted offer: the space, and what came with it. The
/// caller owns the space then, whatever is absent here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Accepted {
    /// Absent when the space could not be read after it moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<Space>,
    pub stays: Stays,
}

/// What stayed with a space that moved out of a galaxy. The new owner looks
/// through it: people of the galaxy set it up. What the caller's credential
/// may not read is absent, and so is what could not be read after the move.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stays {
    /// How many secrets the space has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_count: Option<u64>,
    /// The names of the secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<String>>,
    /// The integrations attached to the space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,
    /// Whether the space has a Git source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_source: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Who opens the space by its own rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<AccessRule>>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::{Value, json};

    const ID: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
    const AT: &str = "2026-12-24T12:00:00.000Z";

    fn at() -> Timestamp {
        AT.parse().unwrap()
    }

    #[test]
    fn the_paths_are_as_written() {
        let galaxy: GalaxyName = "analytics".parse().unwrap();
        assert_eq!(galaxy_path(&galaxy), "/api/v1/galaxies/analytics");
        assert_eq!(members_path(&galaxy), "/api/v1/galaxies/analytics/members");
        assert_eq!(events_path(&galaxy), "/api/v1/galaxies/analytics/events");
        assert_eq!(bounds_path(&galaxy), "/api/v1/galaxies/analytics/bounds");
        assert_eq!(spaces_path(&galaxy), "/api/v1/galaxies/analytics/spaces");
        let space: SpaceName = "board".parse().unwrap();
        let one = "/api/v1/galaxies/analytics/spaces/board";
        assert_eq!(adopt_path(&galaxy, &space), format!("{one}/adopt"));
        assert_eq!(offer_path(&galaxy, &space), format!("{one}/offer"));
        assert_eq!(
            space_offers_path(&galaxy),
            "/api/v1/galaxies/analytics/offers"
        );
        assert_eq!(accept_path(&space), "/api/v1/spaces/board/accept");
        assert_eq!(decline_path(&space), "/api/v1/spaces/board/decline");
        assert_eq!(
            member_path(&galaxy, PrincipalKind::Group, "data team"),
            "/api/v1/galaxies/analytics/members/group/data%20team"
        );
        let volume: VolumeName = "shared".parse().unwrap();
        let one = "/api/v1/galaxies/analytics/volumes";
        assert_eq!(volumes_path(&galaxy), one);
        assert_eq!(volume_path(&galaxy, &volume), format!("{one}/shared"));
        assert_eq!(
            restore_volume_path(&galaxy, &volume),
            format!("{one}/shared/restore")
        );
        assert_eq!(
            mount_path(&galaxy, &volume, &space),
            format!("{one}/shared/mounts/board")
        );
        for route in [
            UPDATE,
            DELETE,
            PUT_MEMBER,
            DELETE_MEMBER,
            PUT_BOUNDS,
            UPDATE_VOLUME,
            DELETE_VOLUME,
        ] {
            assert!(route.if_match, "{}", route.path);
        }
    }

    #[test]
    fn the_note_of_galaxies_without_an_owner_round_trips() {
        let note = OwnerlessGalaxies {
            named: vec!["analytics".parse().unwrap()],
            others: 2,
        };
        assert!(!note.is_empty());
        round_trip(&note, json!({"named": ["analytics"], "others": 2}));
        assert!(OwnerlessGalaxies::default().is_empty());
    }

    /// The three answers of the design's section 7.
    #[test]
    fn the_answers_are_those_of_the_design() {
        round_trip(
            &Galaxy {
                id: ID.parse().unwrap(),
                name: "analytics".parse().unwrap(),
                title: "Analytics".into(),
                description: String::new(),
                revision: 3,
                created_at: at(),
                bounds: GalaxyBounds {
                    volume_quota: 214_748_364_800,
                    ..GalaxyBounds::default()
                },
                counts: GalaxyCounts {
                    spaces: 2,
                    volumes: 1,
                    quota_used: 53_687_091_200,
                },
                my_galaxy_permissions: vec!["galaxy.open".into(), "galaxy.volumes.manage".into()],
            },
            json!({
                "id": ID, "name": "analytics", "title": "Analytics", "description": "",
                "revision": 3, "created_at": AT,
                "bounds": {"max_spaces": 100, "max_volumes": 10, "volume_quota": 214_748_364_800_u64},
                "counts": {"spaces": 2, "volumes": 1, "quota_used": 53_687_091_200_u64},
                "my_galaxy_permissions": ["galaxy.open", "galaxy.volumes.manage"]
            }),
        );
        let mut volume = Volume {
            id: ID.parse().unwrap(),
            name: "shared".parse().unwrap(),
            kind: BackendKind::Systemd,
            backend: None,
            quota: 53_687_091_200,
            method: QuotaMethod::Hard,
            used: Some(1_073_741_824),
            measured_at: Some(at()),
            state: VolumeState::Ready,
            shared_writers: false,
            unshared_files: Some(0),
            revision: 2,
            mounts: vec![Mount {
                space: "ingest".parse().unwrap(),
                path: "/mnt/shared".into(),
                read_only: false,
            }],
            delete_after: None,
            warnings: Vec::new(),
        };
        let mut said = json!({
            "id": ID, "name": "shared", "kind": "systemd", "backend": null,
            "quota": 53_687_091_200_u64, "method": "hard", "used": 1_073_741_824,
            "measured_at": AT, "state": "ready", "shared_writers": false,
            "unshared_files": 0, "revision": 2,
            "mounts": [{"space": "ingest", "path": "/mnt/shared", "read_only": false}]
        });
        round_trip(&volume, said.clone());
        // What there is nothing to say of is absent.
        volume.delete_after = Some(at());
        volume.warnings = vec!["Look at it.".into()];
        said["delete_after"] = json!(AT);
        said["warnings"] = json!(["Look at it."]);
        round_trip(&volume, said);
        let mut offer = Offer {
            space: "board".parse().unwrap(),
            galaxy: "analytics".parse().unwrap(),
            to_user: "someone".into(),
            by_user: "team-lead".into(),
            expires_at: at(),
            secret_count: None,
            attachment_count: None,
            rule_count: None,
            has_source: None,
        };
        let mut said = json!({"space": "board", "galaxy": "analytics", "to_user": "someone", "by_user": "team-lead", "expires_at": AT});
        round_trip(&offer, said.clone());
        // To the account it is made to.
        offer.secret_count = Some(2);
        offer.attachment_count = Some(1);
        offer.rule_count = Some(0);
        offer.has_source = Some(true);
        said["secret_count"] = json!(2);
        said["attachment_count"] = json!(1);
        said["rule_count"] = json!(0);
        said["has_source"] = json!(true);
        round_trip(&offer, said);
        round_trip(
            &GalaxyMember {
                kind: PrincipalKind::Group.into(),
                name: "team".into(),
                role: "member".into(),
                revision: 2,
            },
            json!({"kind": "group", "name": "team", "role": "member", "revision": 2}),
        );
        round_trip(
            &SpaceMount {
                volume: "shared".parse().unwrap(),
                path: "/mnt/shared".into(),
                read_only: true,
            },
            json!({"volume": "shared", "path": "/mnt/shared", "read_only": true}),
        );
    }

    #[test]
    fn the_bodies_refuse_unknown_fields_and_keep_what_is_absent() {
        refuses_unknown::<CreateGalaxy>(json!({"name": "analytics"}));
        refuses_unknown::<UpdateGalaxy>(json!({}));
        refuses_unknown::<PutBounds>(json!({}));
        refuses_unknown::<PutMember>(json!({"role": "member"}));
        refuses_unknown::<CreateVolume>(json!({"name": "shared", "kind": "systemd", "quota": 1}));
        refuses_unknown::<UpdateVolume>(json!({}));
        refuses_unknown::<VolumeQuery>(json!({}));
        refuses_unknown::<PutMount>(json!({"path": "/mnt/shared", "read_only": true}));
        refuses_unknown::<PutOffer>(json!({"to_user": "someone"}));

        let bounds: PutBounds = serde_json::from_value(json!({"volume_quota": 5})).unwrap();
        assert_eq!((bounds.max_spaces, bounds.max_volumes), (None, None));
        assert_eq!(
            serde_json::to_value(bounds).unwrap(),
            json!({"volume_quota": 5})
        );
        let made: CreateVolume =
            serde_json::from_value(json!({"name": "shared", "kind": "podman", "quota": 1}))
                .unwrap();
        assert!(!made.shared_writers && made.backend.is_none());
        // A mount says whether it writes.
        assert!(serde_json::from_value::<PutMount>(json!({"path": "/mnt/shared"})).is_err());
        // Names are checked where the body is read.
        assert!(serde_json::from_value::<CreateGalaxy>(json!({"name": "a--b"})).is_err());
        assert!(
            serde_json::from_value::<CreateVolume>(
                json!({"name": "../x", "kind": "systemd", "quota": 1})
            )
            .is_err()
        );
    }

    #[test]
    fn an_answer_of_a_newer_hub_is_read() {
        let read = |text: &str| serde_json::from_value::<VolumeState>(Value::from(text)).unwrap();
        for (state, text) in [
            (VolumeState::Creating, "creating"),
            (VolumeState::Ready, "ready"),
            (VolumeState::OverQuota, "over_quota"),
            (VolumeState::Deleting, "deleting"),
            (VolumeState::Removing, "removing"),
            (VolumeState::Unknown, "frozen"),
        ] {
            assert_eq!(read(text), state);
        }
        assert_eq!(
            serde_json::from_value::<QuotaMethod>(json!("soft")).unwrap(),
            QuotaMethod::Unknown
        );
        // A kind of member of a later release keeps its word.
        let robot = json!({"kind": "robot", "name": "r2", "role": "member", "revision": 1});
        let member: GalaxyMember = serde_json::from_value(robot.clone()).unwrap();
        assert_eq!(member.kind, Answered::Unknown("robot".into()));
        assert_eq!(serde_json::to_value(&member).unwrap(), robot);
        let offer: Offer = serde_json::from_value(json!({
            "space": "board", "galaxy": "analytics", "to_user": "a", "by_user": "b",
            "expires_at": AT, "why": "x"
        }))
        .unwrap();
        assert_eq!(offer.to_user, "a");
        round_trip(&NoFields {}, json!({}));
        assert!(serde_json::from_value::<NoFields>(json!({"force": true})).is_err());
        // What the credential may not read is absent, and the numbers stay.
        let mut stays = Stays {
            secret_count: Some(2),
            secrets: None,
            attachments: None,
            has_source: Some(true),
            source: None,
            rules: Some(Vec::new()),
        };
        round_trip(
            &stays,
            json!({"secret_count": 2, "has_source": true, "rules": []}),
        );
        stays.secret_count = None;
        stays.has_source = None;
        round_trip(&stays, json!({"rules": []}));
        round_trip(
            &Accepted { space: None, stays },
            json!({"stays": {"rules": []}}),
        );
    }
}
