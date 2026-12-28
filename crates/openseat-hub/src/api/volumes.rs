//! The volumes of a galaxy and their mounts (galaxies design, §5 and §7,
//! GX-24 to GX-33). What an act does is the deployer's; here it is asked who
//! may, and answered with what is stored after it.
//!
//! Who may open the galaxy sees its volumes and their mounts, with the name
//! of each space that has one, also of a space they may not open (design,
//! §3: that is what `galaxy.open` gives).

use super::changes::change_out;
use super::route_table::MEASURE_NOW;
use super::route_table::check::{Granted, GrantedGalaxy};
use super::{ApiResult, Caller, IfMatch, Json, Query, accepted, created, invalid, ok};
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
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// How many volumes this node counts at once because somebody asked. The
/// scans of the Hub itself do not count.
pub const MAX_MEASURES: usize = 2;

/// How long a request waits for its count. A backend that does not answer
/// keeps its place among the [`MAX_MEASURES`], and nothing else.
const MEASURE_LIMIT: Duration = Duration::from_secs(15 * 60);

fn by(caller: &Caller) -> By {
    By {
        user: caller.user_id(),
        client: Some(caller.ctx.client),
    }
}

fn broken(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DeployInterrupted, message)
}

/// Whether the text names a path of the host. Where a space sees a volume,
/// below `/mnt`, is none.
fn names_a_path(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || "`'\"(),;:=".contains(c))
        .any(|word| word.len() > 1 && word.starts_with('/') && !word.starts_with("/mnt/"))
}

/// What a backend says of its volumes, for this caller: where the host keeps
/// them is for who may read the status of the server. Everybody else is told
/// who can say more, and the log has the whole text.
fn said_to(caller: &Caller, text: String) -> String {
    if !names_a_path(&text) || caller.holds(Perm::ServerStatusRead) {
        return text;
    }
    tracing::warn!("a backend said of its volumes: {text}");
    "The backend cannot do this for a volume now. Ask an administrator: `openseat admin status` \
     and the log of the Hub say why."
        .to_owned()
}

/// An error of the deployer, as this caller is told it.
fn told(caller: &Caller) -> impl FnOnce(Error) -> Error {
    move |mut error| {
        error.message = said_to(caller, error.message);
        error
    }
}

/// The volume with this name in the galaxy. A text that is no volume's name
/// has the answer of a name that no volume has.
async fn volume_named(app: &App, galaxy: GalaxyId, name: &str) -> ApiResult<model::Volume> {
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
    let place = Arc::clone(&app.measures).try_acquire_owned().map_err(|_| {
        busy(format!(
            "This Hub counts {MAX_MEASURES} volumes already, and no more at once. Try again when \
             one of them has ended; without `measure` the answer is the last count."
        ))
    })?;
    let (deployer, id): (_, VolumeId) = (app.deployer.clone(), volume.id);
    let counting = tokio::spawn(async move {
        let counted = deployer.measure_volume(id).await;
        drop(place);
        counted
    });
    match tokio::time::timeout(MEASURE_LIMIT, counting).await {
        Ok(Ok(counted)) => {
            counted.map_err(told(caller))?;
            Ok(())
        }
        Ok(Err(e)) => Err(broken(format!("the count stopped: {e}")).into()),
        Err(_) => Err(busy(format!(
            "The volume `{}` is still being counted after {} minutes. Look at it again later: \
             the count is stored when it ends.",
            volume.name,
            MEASURE_LIMIT.as_secs() / 60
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
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    app.auth.require_galaxies_everywhere(&caller.p).await?;
    let new = NewVolume {
        galaxy: galaxy.id,
        name: body.name,
        kind: body.kind,
        backend: body.backend,
        quota: body.quota,
        shared_writers: body.shared_writers,
    };
    let made = app.deployer.create_volume(new, by(&caller)).await;
    let made = made.map_err(told(&caller))?;
    Ok(created(&changed(&app, made, Vec::new()).await?))
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateVolume>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    let volume = volume_named(&app, galaxy.id, &volume).await?;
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
        .resize_volume(volume.id, revision, change, by(&caller))
        .await
        .map_err(told(&caller))?;
    let warnings = warnings.into_iter().map(|w| said_to(&caller, w)).collect();
    Ok(ok(&changed(&app, volume, warnings).await?))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    IfMatch(revision): IfMatch,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.galaxy(&app, &name).await?;
    let volume = volume_named(&app, galaxy.id, &volume).await?;
    let deleted = app
        .deployer
        .delete_volume(volume.id, revision, by(&caller))
        .await?;
    Ok(ok(&changed(&app, deleted, Vec::new()).await?))
}

pub async fn restore(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume)): Path<(String, String)>,
    Json(NoFields {}): Json<NoFields>,
) -> ApiResult<Response> {
    let GrantedGalaxy { galaxy, .. } = caller.any_galaxy(&app, &name).await?;
    let volume = volume_named(&app, galaxy.id, &volume).await?;
    let restored = app
        .deployer
        .restore_volume(volume.id, volume.revision, by(&caller))
        .await?;
    Ok(ok(&changed(&app, restored, Vec::new()).await?))
}

/// The answer to a change of a mount: the change that replaces the instances
/// of the space, or the volume when it runs none.
async fn mounted(
    app: &App,
    volume: &model::Volume,
    space: &model::Space,
    change: Option<model::Change>,
    warnings: Vec<String>,
) -> ApiResult<Response> {
    let Some(change) = change else {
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

pub async fn put_mount(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume, space)): Path<(String, String, String)>,
    Json(body): Json<PutMount>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, Granted { space, .. }) =
        caller.galaxy_space(&app, &name, &space).await?;
    app.auth.require_galaxies_everywhere(&caller.p).await?;
    let volume = volume_named(&app, galaxy.id, &volume).await?;
    // The revision of the space that the caller was checked against: one that
    // left the galaxy since, or whose access changed, is refused.
    let mount = NewMount {
        volume: volume.id,
        space: space.id,
        revision: space.revision,
        path: body.path,
        read_only: body.read_only,
    };
    let done = app.deployer.mount(mount, by(&caller)).await;
    // On every outcome: an error does not say that nothing was stored.
    app.space_changed(&space);
    let (change, warnings) = done?;
    mounted(&app, &volume, &space, change, warnings).await
}

pub async fn delete_mount(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, volume, space)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    let (GrantedGalaxy { galaxy, .. }, Granted { space, .. }) =
        caller.galaxy_space(&app, &name, &space).await?;
    let volume = volume_named(&app, galaxy.id, &volume).await?;
    let done = app
        .deployer
        .unmount(volume.id, space.id, space.revision, by(&caller))
        .await;
    app.space_changed(&space);
    mounted(&app, &volume, &space, done?, Vec::new()).await
}

#[cfg(test)]
mod tests {
    use super::names_a_path;

    #[test]
    fn a_path_of_the_host_is_told_from_other_words() {
        for text in [
            "`/data/volumes` has no hard quotas",
            "cannot read (/proc/self/mountinfo)",
            "volumes_dir=/data",
        ] {
            assert!(names_a_path(text), "{text}");
        }
        for text in [
            "read and/or write",
            "`/mnt/shared` is no place",
            "`openseat-hub` / helper",
            "set `storage.measured_quotas = true`",
        ] {
            assert!(!names_a_path(text), "{text}");
        }
    }
}
