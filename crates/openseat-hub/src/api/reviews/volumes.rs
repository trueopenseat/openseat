//! The changes of a galaxy's volumes in a review (GX5; galaxies design, part A
//! §5 and §7): a volume that is made, changed, deleted or restored, and the
//! mount of one in a space.
//!
//! As the other changes of galaxies ([`super::galaxies`]): the check of the
//! route's row for the person, the refusals of the deployer that come before
//! its first write, and at the agreement the handler of the route. A review
//! notes the ids, the revision and the mounts of the volume. The limits of the
//! galaxy are looked at when the review is prepared too; the room on the disk,
//! and what is under way in a space, with the write alone.

use super::galaxies::{changed, galaxy_who, listed, person_for, refusal};
use super::{
    ApiResult, App, Caller, Ctx, Done, Error, Principal, ReviewChange, Route, Row, Stored, Who,
    bad, done_of, error_of, types, visible,
};
use crate::api::route_table::check::{Granted, GrantedGalaxy, holds_here, of_person};
use crate::api::volumes::{
    NotedMount, NotedVolume, create_noting, delete_mount_noting, delete_noting, mount_refused,
    noted_mounts, put_mount_noting, restore_noting, told, update_noting, volume_named,
};
use axum::response::Response;
use openseat_deploy::volumes::WITHOUT_SEPARATION;
use openseat_deploy::{NewMount, NewVolume, VolumeChange};
use openseat_store::model::{Galaxy, Space, SpaceKind, Volume};
use openseat_store::repo::{AccessRepo, GalaxyRepo, SpaceRepo, StoreError, VolumeRepo};
use openseat_types::api::Timestamp;
use openseat_types::api::galaxies::{CreateVolume, PutMount, QuotaMethod, UpdateVolume};
use openseat_types::permissions::Perm;
use openseat_types::project::Visibility;
use openseat_types::units::{ByteSize, Duration};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// What happens to a volume, as the review noted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Act {
    Create(CreateVolume),
    Update(UpdateVolume),
    Delete,
    /// The time from which the files are removed names the deletion.
    Restore {
        delete_after: Option<i64>,
    },
}

/// A volume as the review noted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Of {
    pub volume: Who,
    pub revision: i64,
    pub mounts: Vec<NotedMount>,
}

impl Of {
    async fn volume(app: &App, volume: &Volume) -> Result<Self, Error> {
        Ok(Self {
            volume: Who {
                name: volume.name.clone(),
                id: volume.id.to_string(),
            },
            revision: volume.revision,
            mounts: noted_mounts(app, volume.id).await?,
        })
    }

    fn noted<'a>(&'a self, galaxy: &'a Who) -> NotedVolume<'a> {
        NotedVolume {
            galaxy: &galaxy.id,
            volume: &self.volume.id,
            mounts: &self.mounts,
            delete_after: None,
            revision: None,
            space_revision: None,
        }
    }
}

pub(super) fn asked_route(change: &ReviewChange) -> Option<&'static Route> {
    Some(match change {
        ReviewChange::VolumeCreate { .. } => &types::galaxies::CREATE_VOLUME,
        ReviewChange::VolumeUpdate { .. } => &types::galaxies::UPDATE_VOLUME,
        ReviewChange::VolumeDelete { .. } => &types::galaxies::DELETE_VOLUME,
        ReviewChange::VolumeRestore { .. } => &types::galaxies::RESTORE_VOLUME,
        ReviewChange::VolumeMount { mount, .. } => mount_route(mount.is_some()),
        _ => return None,
    })
}

pub(super) fn act_route(act: &Act) -> &'static Route {
    match act {
        Act::Create(_) => &types::galaxies::CREATE_VOLUME,
        Act::Update(_) => &types::galaxies::UPDATE_VOLUME,
        Act::Delete => &types::galaxies::DELETE_VOLUME,
        Act::Restore { .. } => &types::galaxies::RESTORE_VOLUME,
    }
}

pub(super) fn mount_route(mounts: bool) -> &'static Route {
    if mounts {
        &types::galaxies::PUT_MOUNT
    } else {
        &types::galaxies::DELETE_MOUNT
    }
}

fn size(bytes: i64) -> ByteSize {
    ByteSize::from_bytes(u64::try_from(bytes).unwrap_or(0))
}

/// A warning of the deployer as a sentence.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let first: String = chars
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .collect();
    let end = if text.ends_with('.') { "" } else { "." };
    format!("{first}{}{end}", chars.as_str())
}

/// Said of the kind that keeps no program from the files of a volume.
fn separates_nothing(kind: &str) -> Option<String> {
    (kind == WITHOUT_SEPARATION).then(|| {
        "This kind is for testing: it separates nothing, and the programs of every space on it can \
         read and write the files."
            .to_owned()
    })
}

/// Who may open a space of a galaxy.
fn audience(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Public => "the public",
        Visibility::AllUsers => "everyone with an account",
        Visibility::Private => {
            "the people its rules name, and the members of the galaxy by their roles"
        }
    }
}

/// The volumes that a space mounts, for a page: how many, and their names and
/// paths only to who reads the settings of the space, as its page does, with
/// a token whose scope covers that. `None` for a space that mounts none.
pub(super) async fn mounted_by(
    app: &App,
    caller: &Caller,
    space: &Space,
) -> Result<Option<String>, Error> {
    let mounts = app.store.mounts_of_space(space.id).await?;
    let many = match mounts.len() {
        0 => return Ok(None),
        1 => "1 volume of its galaxy".to_owned(),
        many => format!("{many} volumes of its galaxy"),
    };
    let rules = app.store.list_access_rules(space.id).await?;
    if !holds_here(&caller.p, space, &rules, Perm::SpaceSettingsRead, app.now()) {
        return Ok(Some(many));
    }
    let named = mounts
        .iter()
        .map(|(mount, volume)| format!("{} at {}", visible(&volume.name), visible(&mount.path)));
    let named: Vec<String> = named.collect();
    Ok(Some(format!("{many}: {}", listed(&named))))
}

/// What more people may see of the volumes that a space mounts, once they may
/// open it.
pub(super) async fn shown_to_more(
    app: &App,
    caller: &Caller,
    space: &Space,
    visibility: Visibility,
) -> Result<Option<String>, Error> {
    let Some(which) = mounted_by(app, caller, space).await? else {
        return Ok(None);
    };
    Ok(Some(format!(
        "The space mounts {which}. What its program shows of their files, everyone sees who may \
         open it: from then on {}.",
        audience(visibility)
    )))
}

/// Which spaces have the volume, and how: whoever sees the galaxy sees that
/// too, also of a space they may not open.
async fn used_by(
    app: &App,
    mounts: &[NotedMount],
    but: Option<&Space>,
) -> Result<Option<String>, Error> {
    let mut named = Vec::new();
    for mount in mounts {
        if but.is_some_and(|space| space.id.to_string() == mount.space) {
            continue;
        }
        let space = match mount.space.parse() {
            Ok(id) => app.store.space(id).await?,
            Err(_) => None,
        };
        if let Some(space) = space {
            let how = if mount.read_only { "reads" } else { "writes" };
            named.push(format!("{} ({how})", space.name));
        }
    }
    named.sort();
    Ok((!named.is_empty()).then(|| named.join(", ")))
}

fn holds(volume: &Volume) -> String {
    match volume.used_bytes {
        Some(used) => format!("It held {} when it was last counted.", size(used)),
        None => "What it holds was not counted yet.".to_owned(),
    }
}

/// What a quota of this method means.
fn quota_words(method: QuotaMethod, or_measured: bool) -> String {
    let counted = "what the volume holds is counted now and then, and a write above the quota is \
                   not stopped";
    match method {
        QuotaMethod::Hard if or_measured => format!(
            "The file system stops a write above the quota. Where it takes no such quota, {counted}."
        ),
        QuotaMethod::Hard => "The file system stops a write above the quota.".to_owned(),
        _ => sentence(counted),
    }
}

/// A change of a volume, with the volume's name and its revision.
pub(super) async fn prepare(
    app: &Arc<App>,
    caller: &Caller,
    change: &ReviewChange,
) -> ApiResult<(Stored, String, i64)> {
    let Some(route) = asked_route(change) else {
        return Err(bad("this is no change of a volume").into());
    };
    let person = person_for(app, caller, route)?;
    let (galaxy, volume) = match change {
        ReviewChange::VolumeCreate { galaxy, volume } => {
            let GrantedGalaxy { galaxy, .. } = person.galaxy(app, galaxy).await?;
            return prepare_creation(app, &person, &galaxy, volume).await;
        }
        ReviewChange::VolumeUpdate { galaxy, volume, .. }
        | ReviewChange::VolumeDelete { galaxy, volume } => {
            (person.galaxy(app, galaxy).await?.galaxy, volume)
        }
        // The permission on the server was asked with the row.
        ReviewChange::VolumeRestore { galaxy, volume } => {
            (person.any_galaxy(app, galaxy).await?.galaxy, volume)
        }
        _ => return Err(bad("this is no change of a volume").into()),
    };
    let volume = volume_named(app, galaxy.id, volume).await?;
    let of = Of::volume(app, &volume).await?;
    let (name, at) = (visible(&volume.name), &galaxy.name);
    let deployer = &app.deployer;
    let mut shown = Vec::new();
    let act = match change {
        ReviewChange::VolumeUpdate { update, .. } => {
            let asked = VolumeChange {
                quota: update.quota,
                shared_writers: update.shared_writers,
            };
            let (changes, warnings) = deployer
                .check_volume_change(&volume, asked)
                .await
                .map_err(told(&person))?;
            if !changes {
                let none = format!("This changes nothing of the volume {name}.");
                return Err(bad(none).into());
            }
            shown.push(format!("The volume {name} of the galaxy {at} changes."));
            if let Some(quota) = update.quota.and_then(|quota| i64::try_from(quota).ok())
                && quota != volume.quota_bytes
            {
                refuse_growth(app, &galaxy, quota - volume.quota_bytes).await?;
                shown.push(format!(
                    "Its quota changes from {} to {}. {}",
                    size(volume.quota_bytes),
                    size(quota),
                    holds(&volume)
                ));
                shown.push(quota_words(volume.method, false));
            }
            match update
                .shared_writers
                .filter(|on| *on != volume.shared_writers)
            {
                Some(true) => {
                    shown.push("Several spaces may write to it at once from then on.".to_owned());
                }
                Some(false) => {
                    shown.push(
                        "Only one space at a time may mount it to write from then on.".to_owned(),
                    );
                    shown.extend(separates_nothing(&volume.kind));
                }
                None => {}
            }
            shown.extend(warnings.iter().map(|w| sentence(w)));
            shown.push(match used_by(app, &of.mounts, None).await? {
                Some(spaces) => format!("These spaces mount it: {spaces}."),
                None => "No space mounts it.".to_owned(),
            });
            Act::Update(*update)
        }
        ReviewChange::VolumeDelete { .. } => {
            let checked = deployer.check_volume_deletion(&volume).await;
            checked.map_err(told(&person))?;
            let hold = u64::try_from(deployer.volume_hold().as_millis()).unwrap_or(u64::MAX);
            shown.push(format!(
                "The volume {name} of the galaxy {at} is deleted. No space mounts it. {}",
                holds(&volume)
            ));
            shown.push(format!(
                "Its files stay for {}: for as long an administrator of the galaxies can restore \
                 it. After that they are removed, and nobody can bring them back.",
                Duration::from_millis(hold)
            ));
            Act::Delete
        }
        _ => {
            deployer
                .check_volume_restoration(&volume)
                .map_err(told(&person))?;
            shown.push(format!(
                "The volume {name} of the galaxy {at} is restored with its files, and can be \
                 mounted again. {}",
                holds(&volume)
            ));
            if let Some(until) = volume.delete_after {
                shown.push(format!(
                    "Without this its files are removed after {}.",
                    Timestamp::from_millis(until)
                ));
            }
            Act::Restore {
                delete_after: volume.delete_after,
            }
        }
    };
    let (named, revision) = (volume.name.clone(), volume.revision);
    let stored = Stored::Volume {
        galaxy: galaxy_who(&galaxy),
        act,
        of: Some(of),
        shown,
    };
    Ok((stored, named, revision))
}

/// Refuses quotas above what the galaxy may have, as the write would.
async fn refuse_growth(app: &App, galaxy: &Galaxy, more: i64) -> Result<(), Error> {
    let has = app.store.galaxy_counts(galaxy.id).await?;
    let max = galaxy.bounds.volume_quota;
    if i128::from(has.quota_used) + i128::from(more) > i128::from(max) {
        let bound = "volume_quota";
        return Err(StoreError::AtLimit { bound, max }.into());
    }
    Ok(())
}

async fn prepare_creation(
    app: &Arc<App>,
    person: &Caller,
    galaxy: &Galaxy,
    asked: &CreateVolume,
) -> ApiResult<(Stored, String, i64)> {
    app.auth.require_galaxies_everywhere(&person.p).await?;
    let new = NewVolume {
        galaxy: galaxy.id,
        name: asked.name.clone(),
        kind: asked.kind,
        backend: asked.backend.clone(),
        quota: asked.quota,
        shared_writers: asked.shared_writers,
    };
    let kept = app.deployer.check_new_volume(&new).await;
    let kept = kept.map_err(told(person))?;
    let name = asked.name.as_str();
    if app.store.volume_by_name(galaxy.id, name).await?.is_some() {
        return Err(StoreError::NameTaken.into());
    }
    let max = u64::from(galaxy.bounds.max_volumes);
    if app.store.galaxy_counts(galaxy.id).await?.volumes >= max {
        let bound = "max_volumes";
        return Err(StoreError::AtLimit { bound, max }.into());
    }
    refuse_growth(app, galaxy, i64::try_from(asked.quota).unwrap_or(i64::MAX)).await?;
    let by = match &asked.backend {
        Some(backend) => format!("by the backend {}", visible(backend)),
        None => format!("by backends of the kind {}", asked.kind.as_str()),
    };
    let mut shown = vec![
        format!(
            "The galaxy {} gets the volume {name} with a quota of {}, kept {by}.",
            galaxy.name,
            ByteSize::from_bytes(asked.quota)
        ),
        quota_words(kept.method, kept.or_measured),
    ];
    if asked.shared_writers {
        shown.push("Several spaces may write to it at once.".to_owned());
        let warnings = app.deployer.several_writers().await;
        shown.extend(warnings.iter().map(|w| sentence(w)));
    } else {
        shown.push("Only one space at a time may mount it to write.".to_owned());
    }
    shown.push(
        separates_nothing(asked.kind.as_str())
            .unwrap_or_else(|| "No space has it until one mounts it.".to_owned()),
    );
    shown.push("Who may open the galaxy sees it and which spaces mount it.".to_owned());
    shown.push(
        "To make its storage can take minutes. Agree once: the Hub goes on with it when you \
         close the page."
            .to_owned(),
    );
    let stored = Stored::Volume {
        galaxy: galaxy_who(galaxy),
        act: Act::Create(asked.clone()),
        of: None,
        shown,
    };
    Ok((stored, name.to_owned(), 0))
}

/// The mount of a volume in a space, or its end, with the space as it was
/// read.
pub(super) async fn prepare_mount(
    app: &Arc<App>,
    caller: &Caller,
    space: &str,
    (galaxy, volume): (&str, &str),
    mount: Option<&PutMount>,
) -> ApiResult<(Stored, Space)> {
    let person = person_for(app, caller, mount_route(mount.is_some()))?;
    let (GrantedGalaxy { galaxy, .. }, Granted { space, .. }) =
        person.galaxy_space(app, galaxy, space).await?;
    if mount.is_some() {
        app.auth.require_galaxies_everywhere(&person.p).await?;
    }
    let volume = volume_named(app, galaxy.id, volume).await?;
    let of = Of::volume(app, &volume).await?;
    let id = space.id.to_string();
    let was = of.mounts.iter().find(|mount| mount.space == id);
    let (name, at) = (visible(&volume.name), &galaxy.name);
    let how = |read_only: bool| {
        if read_only {
            "to read"
        } else {
            "to read and write"
        }
    };
    let mut shown = Vec::new();
    match (mount, was) {
        (None, None) => {
            return Err(Error::new(
                super::ErrorCode::VolumeNotFound,
                format!("space `{}` does not mount the volume `{name}`", space.name),
            )
            .into());
        }
        (None, Some(was)) => {
            shown.push(format!(
                "The space {} no longer mounts the volume {name} of the galaxy {at}, which it has \
                 at {} {}.",
                space.name,
                visible(&was.path),
                how(was.read_only)
            ));
            shown.push("The files stay in the volume.".to_owned());
        }
        (Some(new), _) => {
            let asked = NewMount {
                volume: volume.id,
                space: space.id,
                revision: space.revision,
                path: new.path.clone(),
                read_only: new.read_only,
            };
            let warnings = match app.deployer.check_mount(&asked).await {
                Ok(warnings) => warnings,
                Err(e) => {
                    let refused = mount_refused(app, &person, space.id, &new.path, e);
                    return Err(refused.await.into());
                }
            };
            if was.is_some_and(|was| was.path == new.path && was.read_only == new.read_only) {
                let none = format!("The space {} has this mount already.", space.name);
                return Err(bad(none).into());
            }
            shown.push(format!(
                "The space {} mounts the volume {name} of the galaxy {at} at {} {}.",
                space.name,
                visible(&new.path),
                how(new.read_only)
            ));
            if let Some(was) = was {
                shown.push(format!(
                    "Now it has it at {} {}.",
                    visible(&was.path),
                    how(was.read_only)
                ));
            }
            shown.push(format!(
                "The code of the space, and so whoever may deploy it, can read every file in the \
                 volume{}.",
                if new.read_only {
                    ""
                } else {
                    ", change it and delete it"
                }
            ));
            shown.push(format!(
                "What the program shows of the files, everyone sees who may open the space: now \
                 {}.",
                audience(space.visibility)
            ));
            shown.extend(separates_nothing(&volume.kind));
            shown.extend(warnings.iter().map(|w| sentence(w)));
        }
    }
    shown.push(match used_by(app, &of.mounts, Some(&space)).await? {
        Some(spaces) if mount.is_some() => format!(
            "Other spaces mount the volume too: {spaces}. What one space writes, the programs of \
             the others can read."
        ),
        Some(spaces) => format!("Other spaces mount the volume too: {spaces}."),
        None => "No other space mounts the volume.".to_owned(),
    });
    shown.push(if space.kind == SpaceKind::Job {
        "A run that is going keeps what it began with; the next one has the change.".to_owned()
    } else {
        "The instances of the space that run are replaced.".to_owned()
    });
    let stored = Stored::VolumeMount {
        galaxy: galaxy_who(&galaxy),
        of,
        mount: mount.cloned(),
        shown,
    };
    Ok((stored, space))
}

/// Makes the change of a volume, as the person, by the handler of its route.
pub(super) async fn perform(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    (galaxy, act, of): (&Who, &Act, Option<&Of>),
) -> Result<Done, Error> {
    let caller = of_person(&app.config.galaxies, person, ctx, act_route(act)).map_err(error_of)?;
    let at = galaxy.name.as_str();
    let what = match of {
        Some(of) => format!(
            "The volume {}, who mounts it or the galaxy {}",
            visible(&of.volume.name),
            visible(at)
        ),
        None => format!("The galaxy {}", visible(at)),
    };
    let done = match (act, of) {
        (Act::Create(new), _) => {
            create_noting(app, &caller, at, new.clone(), Some(&galaxy.id)).await
        }
        (_, None) => return Err(changed(&what)),
        (Act::Update(update), Some(of)) => {
            let (named, noted) = ((at, of.volume.name.as_str()), of.noted(galaxy));
            update_noting(app, &caller, named, of.revision, *update, Some(&noted)).await
        }
        (Act::Delete, Some(of)) => {
            let (named, noted) = ((at, of.volume.name.as_str()), of.noted(galaxy));
            delete_noting(app, &caller, named, of.revision, Some(&noted)).await
        }
        (Act::Restore { delete_after }, Some(of)) => {
            let mut noted = of.noted(galaxy);
            noted.delete_after = *delete_after;
            restore_noting(app, &caller, (at, &of.volume.name), Some(&noted)).await
        }
    };
    match done {
        Ok(response) if response.status() == axum::http::StatusCode::ACCEPTED => {
            Ok(done_of(response).await)
        }
        Ok(response) => {
            let mut warnings = warnings_of(response).await;
            // What the page said already is not said again.
            if let Act::Update(update) = act
                && update.shared_writers == Some(true)
            {
                let said = app.deployer.several_writers().await;
                warnings.retain(|warning| !said.contains(warning));
            }
            Ok(if warnings.is_empty() {
                Done::Made
            } else {
                Done::Warned(warnings.iter().map(|w| sentence(w)).collect())
            })
        }
        Err(error) => Err(refusal(app, error_of(error), &what, galaxy).await),
    }
}

/// What the answer of a handler warns of.
async fn warnings_of(response: Response) -> Vec<String> {
    const MOST: usize = 1 << 20;
    let Ok(body) = axum::body::to_bytes(response.into_body(), MOST).await else {
        return Vec::new();
    };
    let answer: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    serde_json::from_value(answer["warnings"].clone()).unwrap_or_default()
}

/// Mounts the volume in the space of the review, or ends the mount, as the
/// person, by the handler of the route.
pub(super) async fn perform_mount(
    app: &Arc<App>,
    caller: &Caller,
    row: &Row,
    (galaxy, of, mount): (&Who, &Of, Option<&PutMount>),
) -> Result<Response, Error> {
    let mut noted = of.noted(galaxy);
    noted.space_revision = Some(row.space_revision);
    // Who ends a mount needs to know nothing of the volume.
    noted.revision = mount.map(|_| of.revision);
    let named = (
        galaxy.name.as_str(),
        of.volume.name.as_str(),
        row.space_name.as_str(),
    );
    let done = match mount {
        Some(new) => put_mount_noting(app, caller, named, new.clone(), Some(&noted)).await,
        None => delete_mount_noting(app, caller, named, Some(&noted)).await,
    };
    match done {
        Ok(response) => Ok(response),
        Err(error) => {
            let what = format!(
                "The space {}, the volume {} or who mounts it",
                visible(&row.space_name),
                visible(&of.volume.name)
            );
            Err(refusal(app, error_of(error), &what, galaxy).await)
        }
    }
}
