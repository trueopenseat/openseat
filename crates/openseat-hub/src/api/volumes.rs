//! The volumes of a galaxy and their mounts (galaxies design, §5 and §7,
//! GX-24 to GX-33). What an act does is the deployer's; here it is asked who
//! may, and answered with what is stored after it.
//!
//! Who may open the galaxy sees its volumes and their mounts, with the name
//! of each space that has one, also of a space they may not open (design,
//! §3: that is what `galaxy.open` gives).

use super::changes::change_out;
use super::reviews::another_object;
use super::route_table::MEASURE_NOW;
use super::route_table::check::{Granted, GrantedGalaxy};
use super::{ApiResult, Caller, IfMatch, Json, Query, accepted, created, invalid, no_content, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_deploy::{By, NewMount, NewVolume, VolumeChange};
use openseat_store::model;
use openseat_store::repo::{SpaceRepo, VolumeRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::galaxies::{
    CreateVolume, Mount, NoFields, PutMount, UpdateVolume, Volume, VolumeQuery,
};
use openseat_types::config::BackendKind;
use openseat_types::galaxies::VolumeName;
use openseat_types::id::{GalaxyId, SpaceId, SpaceName, VolumeId};
use openseat_types::permissions::Perm;
use openseat_types::spec::check_mount_target;
use openseat_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many volumes of one backend this node counts at once because somebody
/// asked. The scans of the Hub itself do not count.
pub const MAX_MEASURES: usize = 2;

/// How long a request waits for its count. A backend that does not answer
/// keeps its own places and that of the galaxy, and nothing else.
const MEASURE_LIMIT: Duration = Duration::from_secs(15 * 60);

/// The counts that somebody asked for and that go on: one of each galaxy,
/// and [`MAX_MEASURES`] of each backend.
#[derive(Debug)]
pub struct Measures {
    going: Mutex<Vec<(GalaxyId, String)>>,
    limit: Mutex<Duration>,
}

impl Default for Measures {
    fn default() -> Self {
        Self {
            going: Mutex::default(),
            limit: Mutex::new(MEASURE_LIMIT),
        }
    }
}

fn locked<T>(what: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    what.lock().unwrap_or_else(|e| e.into_inner())
}

impl Measures {
    /// A place for a count of the galaxy on the backend, until it is dropped;
    /// or why there is none now.
    pub fn begin(self: &Arc<Self>, galaxy: GalaxyId, backend: &str) -> Result<Place, String> {
        let mut going = locked(&self.going);
        if going.iter().any(|(id, _)| *id == galaxy) {
            return Err("A volume of this galaxy is being counted already.".to_owned());
        }
        if going.iter().filter(|(_, on)| on == backend).count() >= MAX_MEASURES {
            return Err(format!(
                "This Hub counts {MAX_MEASURES} volumes of the same backend already, and no more \
                 at once."
            ));
        }
        let of = (galaxy, backend.to_owned());
        going.push(of.clone());
        Ok(Place(Arc::clone(self), of))
    }

    /// How many counts go on.
    pub fn going(&self) -> usize {
        locked(&self.going).len()
    }

    /// How long a request waits for its count, for a test.
    pub fn set_limit(&self, limit: Duration) {
        *locked(&self.limit) = limit;
    }
}

/// A place among the [`Measures`].
#[derive(Debug)]
pub struct Place(Arc<Measures>, (GalaxyId, String));

impl Drop for Place {
    fn drop(&mut self) {
        // A galaxy has one place at most.
        locked(&self.0.going).retain(|of| *of != self.1);
    }
}

/// What a review noted of a volume, for the handler to compare with what it
/// reads; the routes note nothing. The mounts of a volume do not move its
/// revision, so they are noted beside it.
#[derive(Debug)]
pub(super) struct NotedVolume<'a> {
    /// The ids of the galaxy and of the volume.
    pub galaxy: &'a str,
    pub volume: &'a str,
    pub mounts: &'a [NotedMount],
    /// When the files of a deleted volume are to be removed.
    pub delete_after: Option<i64>,
    /// The revision of the volume, where the handler takes none.
    pub revision: Option<i64>,
    /// The revision of the space of a mount.
    pub space_revision: Option<i64>,
}

/// A mount of a volume, as a review noted it: the id of the space, the path
/// and whether the space only reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotedMount {
    pub space: String,
    pub path: String,
    pub read_only: bool,
}

/// The mounts of the volume, by the ids of the spaces.
pub(super) async fn noted_mounts(app: &App, volume: VolumeId) -> Result<Vec<NotedMount>, Error> {
    let mounts = app.store.mounts_of_volume(volume).await?;
    let noted = mounts.into_iter().map(|mount| NotedMount {
        space: mount.space_id.to_string(),
        path: mount.path,
        read_only: mount.read_only,
    });
    let mut noted: Vec<_> = noted.collect();
    noted.sort_by(|a, b| a.space.cmp(&b.space));
    Ok(noted)
}

/// Refuses a volume that is another one, or stands otherwise, than the review
/// noted.
async fn as_noted(
    app: &App,
    noted: Option<&NotedVolume<'_>>,
    volume: &model::Volume,
) -> ApiResult<()> {
    let Some(noted) = noted else {
        return Ok(());
    };
    if noted.galaxy != volume.galaxy_id.to_string()
        || noted.volume != volume.id.to_string()
        || noted
            .delete_after
            .is_some_and(|at| volume.delete_after != Some(at))
        || noted.revision.is_some_and(|at| at != volume.revision)
        || noted.mounts != noted_mounts(app, volume.id).await?
    {
        return Err(another_object().into());
    }
    Ok(())
}

fn by(caller: &Caller) -> By {
    By {
        user: caller.user_id(),
        client: Some(caller.ctx.client),
    }
}

fn broken(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DeployInterrupted, message)
}

/// The words of the text that are paths. The host may keep volumes below
/// `/mnt` too, so a path there is one like any other.
fn paths_in(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "`'\"(),;:=".contains(c))
        .filter(|word| word.len() > 1 && word.starts_with('/'))
}

/// The text without what names a path of the host, or `None` when nothing
/// does. What stands before the reason is kept: it says what was done.
pub(super) fn without_paths(text: &str) -> Option<String> {
    const ASK: &str = "ask an administrator, who finds the reason in the log of the Hub and in \
                       `openseat admin status`";
    let first = paths_in(text).next()?;
    // The path is a part of the text.
    let at = first.as_ptr() as usize - text.as_ptr() as usize;
    Some(match text[..at].rfind(": ") {
        Some(end) => format!("{}: {ASK}", &text[..end]),
        None => format!("the backend cannot do this for a volume now; {ASK}"),
    })
}

/// What a backend says of its volumes, for this caller: where the host keeps
/// them is for who may read the status of the server. Everybody else is told
/// who can say more, and the log has the whole text.
pub(super) fn said_to(caller: &Caller, text: String) -> String {
    let Some(shown) = without_paths(&text) else {
        return text;
    };
    if caller.holds(Perm::ServerStatusRead) {
        return text;
    }
    tracing::warn!("a backend said of its volumes: {text}");
    shown
}

/// An error of the deployer, as this caller is told it.
pub(super) fn told(caller: &Caller) -> impl FnOnce(Error) -> Error {
    move |mut error| {
        error.message = said_to(caller, error.message);
        error
    }
}

/// The refusal of a mount, as this caller is told it. It may name where the
/// space mounts its volumes, which the caller knows, and no other path.
pub(super) async fn mount_refused(
    app: &App,
    caller: &Caller,
    space: SpaceId,
    path: &str,
    mut error: Error,
) -> Error {
    if caller.holds(Perm::ServerStatusRead) {
        return error;
    }
    let mut known = vec![path.to_owned(), "/mnt".to_owned()];
    // Where they cannot be read, less is told.
    let mounts = app.store.mounts_of_space(space).await.unwrap_or_default();
    known.extend(mounts.into_iter().map(|(mount, _)| mount.path));
    // One that is no path for a mount was only compared with the rules.
    let of_the_rules = check_mount_target(std::path::Path::new(path)).is_err();
    if of_the_rules || paths_in(&error.message).all(|named| known.iter().any(|k| k == named)) {
        return error;
    }
    error.message = if error.code == ErrorCode::VolumePathInvalid {
        tracing::warn!("a mount was refused: {}", error.message);
        format!(
            "the mount path `{path}` meets a directory that the Hub or a program uses; choose \
             another path under `/mnt`"
        )
    } else {
        said_to(caller, error.message)
    };
    error
}

/// The volume with this name in the galaxy. A text that is no volume's name
/// has the answer of a name that no volume has.
pub(super) async fn volume_named(
    app: &App,
    galaxy: GalaxyId,
    name: &str,
) -> ApiResult<model::Volume> {
    let found = match name.parse::<VolumeName>() {
        Ok(name) => app.store.volume_by_name(galaxy, name.as_str()).await?,
        Err(_) => None,
    };
    found.ok_or_else(|| {
        Error::new(
            ErrorCode::VolumeNotFound,
            "The galaxy has no volume with this name. `openseat galaxy volume list` shows those \
             it has.",
        )
        .into()
    })
}

/// The volumes as the API shows them, in this order.
async fn volumes_out(app: &App, volumes: Vec<model::Volume>) -> ApiResult<Vec<Volume>> {
    // A space may mount several of them.
    let mut spaces: HashMap<SpaceId, Option<SpaceName>> = HashMap::new();
    let mut shown = Vec::with_capacity(volumes.len());
    for volume in volumes {
        let mut mounts = Vec::new();
        for mount in app.store.mounts_of_volume(volume.id).await? {
            let space = match spaces.get(&mount.space_id) {
                Some(known) => known.clone(),
                None => {
                    let found = app.store.space(mount.space_id).await?.map(|s| s.name);
                    spaces.insert(mount.space_id, found.clone());
                    found
                }
            };
            // One that was deleted in between has no mounts any more.
            if let Some(space) = space {
                mounts.push(Mount {
                    space,
                    path: mount.path,
                    read_only: mount.read_only,
                });
            }
        }
        mounts.sort_by(|a, b| a.space.as_str().cmp(b.space.as_str()));
        shown.push(volume_out(volume, mounts)?);
    }
    Ok(shown)
}

fn volume_out(volume: model::Volume, mounts: Vec<Mount>) -> ApiResult<Volume> {
    let unreadable = |what: &str| {
        broken(format!(
            "the {what} of the volume `{}` is not one this release knows; ask a node of the \
             newer release",
            volume.id
        ))
    };
    let kind: BackendKind =
        serde_json::from_value(volume.kind.as_str().into()).map_err(|_| unreadable("kind"))?;
    let name = volume.name.parse().map_err(|_| unreadable("name"))?;
    let size = |bytes: i64| u64::try_from(bytes).unwrap_or(0);
    Ok(Volume {
        id: volume.id,
        name,
        kind,
        backend: volume.backend,
        quota: size(volume.quota_bytes),
        method: volume.method,
        used: volume.used_bytes.map(size),
        measured_at: volume.measured_at.map(Timestamp::from_millis),
        state: volume.state,
        shared_writers: volume.shared_writers,
        unshared_files: volume.unshared_files.map(size),
        revision: volume.revision,
        mounts,
        // Of one that is not `deleting` it is of the past, or of nothing.
        delete_after: volume
            .delete_after
            .filter(|_| volume.state == model::VolumeState::Deleting)
            .map(Timestamp::from_millis),
        warnings: Vec::new(),
    })
}

/// One volume after a change of it, with what the change warns of.
async fn changed(app: &App, volume: model::Volume, warnings: Vec<String>) -> ApiResult<Volume> {
    let shown = volumes_out(app, vec![volume]).await?.pop();
    let mut shown = shown.ok_or_else(|| broken("a volume was not shown"))?;
    shown.warnings = warnings;
    Ok(shown)
}

/// The answer to a change that was made, for the route or, with `noted`, for
/// a review: that has no use for the volume, and a volume that cannot be read
/// afterwards is no refusal of the change.
async fn answered(
    app: &App,
    volume: model::Volume,
    warnings: Vec<String>,
    noted: bool,
    how: fn(&Volume) -> Response,
) -> ApiResult<Response> {
    if noted {
        return Ok(ok(&serde_json::json!({ "warnings": warnings })));
    }
    Ok(how(&changed(app, volume, warnings).await?))
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    let volumes = app.store.volumes_of(galaxy.id).await?;
    Ok(ok(&volumes_out(&app, volumes).await?))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    Query(query): Query<VolumeQuery>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = if query.measure {
        caller.galaxy_case(&app, &name, MEASURE_NOW).await?
    } else {
        caller.galaxy(&app, &name).await?
    };
    let mut volume = volume_named(&app, galaxy.id, &volume).await?;
    if query.measure {
        measure(&app, &caller, &volume).await?;
        volume = volume_named(&app, galaxy.id, &volume.name).await?;
    }
    Ok(ok(&changed(&app, volume, Vec::new()).await?))
}

/// Counts what the volume holds, and stores it. The count is a task of its
/// own, which keeps its place until it has ended: neither a client that goes
/// away nor the end of the wait lets one more begin beside a backend that
/// hangs.
async fn measure(app: &Arc<App>, caller: &Caller, volume: &model::Volume) -> ApiResult<()> {
    let busy = |message: String| Error::new(ErrorCode::DeployInProgress, message);
    let backend = volume.backend.as_deref().unwrap_or(&volume.kind);
    let place = app.measures.begin(volume.galaxy_id, backend);
    let place = place.map_err(|why| {
        busy(format!(
            "{why} Try again when that has ended; without `measure` the answer is the last count."
        ))
    })?;
    let limit = *locked(&app.measures.limit);
    let (deployer, id): (_, VolumeId) = (app.deployer.clone(), volume.id);
    let counting = tokio::spawn(async move {
        let counted = deployer.measure_volume(id).await;
        drop(place);
        counted
    });
    match tokio::time::timeout(limit, counting).await {
        Ok(Ok(counted)) => {
            counted.map_err(told(caller))?;
            Ok(())
        }
        Ok(Err(e)) => Err(broken(format!("the count stopped: {e}")).into()),
        Err(_) => Err(busy(format!(
            "The volume `{}` is still being counted after {} minutes. Look at it again later: \
             the count is stored when it ends.",
            volume.name,
            limit.as_secs() / 60
        ))
        .into()),
    }
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<CreateVolume>,
) -> ApiResult<Response> {
    create_noting(&app, &caller, &name, body, None).await
}

/// [`create`], in the galaxy of this id only.
pub(super) async fn create_noting(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    body: CreateVolume,
    noted: Option<&str>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(app, name).await?;
    if noted.is_some_and(|id| id != galaxy.id.to_string()) {
        return Err(another_object().into());
    }
    app.auth.require_galaxies_everywhere(&caller.p).await?;
    let new = NewVolume {
        galaxy: galaxy.id,
        name: body.name,
        kind: body.kind,
        backend: body.backend,
        quota: body.quota,
        shared_writers: body.shared_writers,
    };
    let made = app.deployer.create_volume(new, by(caller)).await;
    let made = made.map_err(told(caller))?;
    answered(app, made, Vec::new(), noted.is_some(), created).await
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateVolume>,
) -> ApiResult<Response> {
    update_noting(&app, &caller, (&name, &volume), revision, body, None).await
}

/// [`update`], on the volume as a review noted it.
pub(super) async fn update_noting(
    app: &Arc<App>,
    caller: &Caller,
    (name, volume): (&str, &str),
    revision: i64,
    body: UpdateVolume,
    noted: Option<&NotedVolume<'_>>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(app, name).await?;
    let volume = volume_named(app, galaxy.id, volume).await?;
    as_noted(app, noted, &volume).await?;
    if body == UpdateVolume::default() {
        return Err(invalid(
            "The request changes nothing: give `quota`, `shared_writers` or both.",
        ));
    }
    let change = VolumeChange {
        quota: body.quota,
        shared_writers: body.shared_writers,
    };
    let (volume, warnings) = app
        .deployer
        .resize_volume(volume.id, revision, change, by(caller))
        .await
        .map_err(told(caller))?;
    let warnings = warnings.into_iter().map(|w| said_to(caller, w)).collect();
    answered(app, volume, warnings, noted.is_some(), ok).await
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    IfMatch(revision): IfMatch,
) -> ApiResult<Response> {
    delete_noting(&app, &caller, (&name, &volume), revision, None).await
}

/// [`delete`], of the volume as a review noted it.
pub(super) async fn delete_noting(
    app: &Arc<App>,
    caller: &Caller,
    (name, volume): (&str, &str),
    revision: i64,
    noted: Option<&NotedVolume<'_>>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(app, name).await?;
    let volume = volume_named(app, galaxy.id, volume).await?;
    as_noted(app, noted, &volume).await?;
    let deleted = app
        .deployer
        .delete_volume(volume.id, revision, by(caller))
        .await
        .map_err(told(caller))?;
    answered(app, deleted, Vec::new(), noted.is_some(), ok).await
}

pub async fn restore(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    restore_noting(&app, &caller, (&name, &volume), None).await
}

/// [`restore`], of the volume as a review noted it. The route takes no
/// revision: the review notes the deletion by the time it ends the files.
pub(super) async fn restore_noting(
    app: &Arc<App>,
    caller: &Caller,
    (name, volume): (&str, &str),
    noted: Option<&NotedVolume<'_>>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.any_galaxy(app, name).await?;
    let volume = volume_named(app, galaxy.id, volume).await?;
    as_noted(app, noted, &volume).await?;
    let restored = app
        .deployer
        .restore_volume(volume.id, volume.revision, by(caller))
        .await
        .map_err(told(caller))?;
    answered(app, restored, Vec::new(), noted.is_some(), ok).await
}

/// The answer to a change of a mount: the change that replaces the instances
/// of the space, or the volume when it runs none.
async fn mounted(
    app: &App,
    volume: &model::Volume,
    space: &model::Space,
    change: Option<model::Change>,
    warnings: Vec<String>,
    noted: bool,
) -> ApiResult<Response> {
    let Some(change) = change else {
        if noted {
            return Ok(no_content());
        }
        // As it is now; one that went meanwhile is answered as it was.
        let now = app.store.volume(volume.id).await?;
        let now = now.unwrap_or_else(|| volume.clone());
        return Ok(ok(&changed(app, now, warnings).await?));
    };
    let mut shown = change_out(app, change, &space.name);
    let said: Vec<String> = shown.note.take().into_iter().chain(warnings).collect();
    shown.note = (!said.is_empty()).then(|| said.join("; "));
    Ok(accepted(&shown))
}

/// Runs a change of the space's mounts to its end, also when the client goes
/// away, and forgets then what this Hub keeps of the space. That on every
/// outcome: an error does not say that nothing was stored.
async fn whole<T: Send + 'static>(
    app: &Arc<App>,
    space: &model::Space,
    act: impl Future<Output = Result<T, Error>> + Send + 'static,
) -> Result<T, Error> {
    let (app, space) = (Arc::clone(app), space.clone());
    let acting = tokio::spawn(async move {
        let done = act.await;
        app.space_changed(&space);
        done
    });
    acting
        .await
        .unwrap_or_else(|e| Err(broken(format!("the change of the mount stopped: {e}"))))
}

pub async fn put_mount(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume, space)): Path<(String, String, String)>,
    Json(body): Json<PutMount>,
) -> ApiResult<Response> {
    put_mount_noting(&app, &caller, (&name, &volume, &space), body, None).await
}

/// [`put_mount`], of the volume and the space as a review noted them.
pub(super) async fn put_mount_noting(
    app: &Arc<App>,
    caller: &Caller,
    (name, volume, space): (&str, &str, &str),
    body: PutMount,
    noted: Option<&NotedVolume<'_>>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, Granted { space, .. }) =
        caller.galaxy_space(app, name, space).await?;
    app.auth.require_galaxies_everywhere(&caller.p).await?;
    let volume = volume_named(app, galaxy.id, volume).await?;
    as_noted(app, noted, &volume).await?;
    // The revision of the space that the caller was checked against: one that
    // left the galaxy since, or whose access changed, is refused.
    let mount = NewMount {
        volume: volume.id,
        space: space.id,
        revision: noted
            .and_then(|noted| noted.space_revision)
            .unwrap_or(space.revision),
        path: body.path.clone(),
        read_only: body.read_only,
    };
    let (deployer, by) = (app.deployer.clone(), by(caller));
    let done = whole(app, &space, async move { deployer.mount(mount, by).await }).await;
    let (change, warnings) = match done {
        Ok(done) => done,
        Err(e) => {
            return Err(mount_refused(app, caller, space.id, &body.path, e)
                .await
                .into());
        }
    };
    mounted(app, &volume, &space, change, warnings, noted.is_some()).await
}

pub async fn delete_mount(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume, space)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    delete_mount_noting(&app, &caller, (&name, &volume, &space), None).await
}

/// [`delete_mount`], of the volume and the space as a review noted them.
pub(super) async fn delete_mount_noting(
    app: &Arc<App>,
    caller: &Caller,
    (name, volume, space): (&str, &str, &str),
    noted: Option<&NotedVolume<'_>>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, Granted { space, .. }) =
        caller.galaxy_space(app, name, space).await?;
    let volume = volume_named(app, galaxy.id, volume).await?;
    as_noted(app, noted, &volume).await?;
    let (deployer, by) = (app.deployer.clone(), by(caller));
    let revision = noted.and_then(|noted| noted.space_revision);
    let (of, at) = (volume.id, space.id);
    let revision = revision.unwrap_or(space.revision);
    let done = whole(app, &space, async move {
        deployer.unmount(of, at, revision, by).await
    });
    let change = done.await.map_err(told(caller))?;
    mounted(app, &volume, &space, change, Vec::new(), noted.is_some()).await
}

#[cfg(test)]
mod tests {
    use super::{Measures, without_paths};
    use openseat_types::id::GalaxyId;
    use std::sync::Arc;

    #[test]
    fn a_path_of_the_host_is_left_out_with_its_reason_only() {
        for (text, kept) in [
            ("`/data/volumes` has no hard quotas", "the backend cannot"),
            ("volumes_dir=/data", "the backend cannot"),
            (
                "cannot measure: read (/proc/self)",
                "cannot measure: ask an",
            ),
            (
                "the new quota is stored, and is tried again: `/mnt/pool/x`: full",
                "the new quota is stored, and is tried again: ask an administrator",
            ),
        ] {
            let shown = without_paths(text).expect(text);
            assert!(shown.starts_with(kept), "{shown}");
            assert!(!shown.contains('/'), "{shown}");
        }
        for text in [
            "read and/or write",
            "`openseat-hub` / helper",
            "set `storage.measured_quotas = true`",
        ] {
            assert_eq!(without_paths(text), None, "{text}");
        }
    }

    /// One of each galaxy, so that none holds every place, and two of each
    /// backend, so that one that hangs holds back no other.
    #[test]
    fn the_places_are_of_the_galaxy_and_of_the_backend() {
        let measures = Arc::new(Measures::default());
        let [a, b, c] = [(); 3].map(|()| GalaxyId::new());
        let first = measures.begin(a, "one").unwrap();
        assert!(measures.begin(a, "two").unwrap_err().contains("galaxy"));
        let _second = measures.begin(b, "one").unwrap();
        assert!(measures.begin(c, "one").unwrap_err().contains("backend"));
        drop(measures.begin(c, "two").unwrap());
        assert_eq!(measures.going(), 2);
        drop(first);
        measures.begin(c, "one").unwrap();
    }
}
