//! Rebuilding spaces (stage 4, C41, C58): a deployment of each space's
//! active version again, against the platform the Hub has now, one space
//! after another, by an administrator.
//!
//! A rebuild is stored with its spaces in order. A task of this process
//! takes them one at a time: it marks the space `deploying`, starts a
//! deployment of the active version's bundle with the space's settings
//! kept and the trigger `rebuild`, waits for it, and records how it
//! ended. A deployment that fails leaves its space as it was; the rebuild
//! goes on with the next one. At most one rebuild runs (`409`
//! `rebuild.in_progress`).
//!
//! A rebuild's deployment is an ordinary deployment otherwise: a new
//! version, the readiness check and the switch. It names the source the
//! active version came from, so that a space that follows a branch goes on
//! following it and the next push deploys (C58). An administrator started
//! it, so it approves nothing for the owner: a space with an integration
//! attached as `owner` is skipped unless the request includes them, and
//! its owner then approves again. It sends no mail.
//!
//! A Hub stopped during a rebuild goes on at its next start
//! ([`Deployer::resume_rebuild`]): the space whose deployment was cut off
//! is `failed`, the spaces before it keep their outcome, and the rebuild
//! goes on with the next one. No space is deployed twice.
//!
//! One task of this process drives the stored rebuilds: the running one,
//! and the spaces of a rebuild that is over whose end was not recorded.
//! A start, a cancel, a look at a rebuild that is not settled, and the
//! Hub's start wake it. When the store fails, the task tries again after
//! a pause; after the last try it ends the rebuild with the reason, and
//! the next wake takes up what is left.

use crate::{Asked, Deployer, deployment::DeployFrom, locked};
use openseat_store::model::{DeploymentState, RebuildRow, RebuildSpaceRow, ServerRole, Space};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::Timestamp;
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::rebuilds::{
    Rebuild, RebuildRequest, RebuildSpace, RebuildSpaceState, RebuildState,
};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::{DeploymentId, RebuildId, SpaceId, SpaceName, UserId};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Whether the credential that asks covers one permission (the one the
/// parameter is named for) in the space of this name.
pub type InScope<'a> = &'a (dyn Fn(&SpaceName) -> bool + Send + Sync);

/// What this process knows of rebuilds.
#[derive(Default)]
pub(crate) struct Rebuilds {
    /// Held from the look at a rebuild's state to the start of the
    /// deployment of its next space, and by a cancel: a cancel either
    /// comes before that look, or after the deployment began.
    step: tokio::sync::Mutex<()>,
    /// Whether the task that drives rebuilds runs, and whether it was
    /// woken since it last looked at the store.
    driver: Mutex<Driver>,
    /// Whether the rebuild whose deployment is under way includes spaces
    /// with an integration attached as `owner`. One rebuild deployment
    /// at most is under way in this process.
    including: AtomicBool,
    /// How many times a space's end, or a rebuild's, was stored: the task
    /// counts the store's failures in a row, from the last progress.
    progress: AtomicU64,
    /// The deployment each space's turn made, kept until the space's end
    /// is stored: a failed write of the row does not lose it.
    begun: Mutex<HashMap<(RebuildId, SpaceId), DeploymentId>>,
    /// The image of each rebuild by image this process started (C141(6)):
    /// each space is looked at again before its turn. Not stored: a Hub
    /// that restarts during a rebuild by image goes on without the second
    /// look (the deployment of a space already on the current id builds
    /// nothing new and only adds a version).
    images: Mutex<HashMap<RebuildId, String>>,
}

#[derive(Default)]
struct Driver {
    driving: bool,
    woken: bool,
}

/// How often the task tries again after the store failed in a row, with
/// no space's end stored in between, and the pause before each try.
pub(crate) const PAUSES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
];

/// Why a space still waiting when a rebuild is cancelled is skipped.
pub const CANCELLED: &str = "the rebuild was cancelled";

/// Whether an account may still rebuild: it exists, is enabled, and holds
/// the permission `server.rebuilds.manage` by its roles now. `None` when
/// the database or the roles cannot be read.
///
/// With a space, it also asks for the space: a rebuild is a deployment, so the
/// account must hold `space.deploy` in each space it rebuilds.
pub trait MayRebuild: Send + Sync {
    fn may_rebuild(
        &self,
        user: UserId,
        space: Option<SpaceId>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<RebuildMay>> + Send + '_>>;
}

/// What a [`MayRebuild`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildMay {
    /// The account may rebuild (in the space, when one was asked).
    Yes,
    /// The account is gone or disabled, or holds no role that rebuilds.
    NotAtAll,
    /// The account may rebuild, but may not deploy to the space.
    NoDeploy,
    /// The account may not even open the space, so the space is not named.
    CannotOpen,
}

/// Why a space is skipped when the account that started the rebuild may not
/// deploy to it.
pub const NO_DEPLOY_HERE: &str = "the account that started the rebuild may not deploy to this \
     space";

/// Why a space is skipped once the account that started the rebuild may no
/// longer rebuild.
pub const NO_LONGER_ADMIN: &str = "the account that started the rebuild is no longer allowed \
     to rebuild: it was deleted or disabled, or no role of it gives the permission any more";

/// Why a space with an integration attached as `owner` is skipped.
pub const OWNER_INTEGRATION: &str = "an integration is attached as `owner`: after a rebuild \
     its owner must approve the space again. Rebuild it with --include-owner-integrations";

/// Why a space with no active version is skipped.
pub const NO_ACTIVE_VERSION: &str = "the space has no active version";

/// Why a space whose owner this release cannot read is skipped.
pub const OWNER_NOT_KNOWN: &str = "the space has an owner this release cannot read; rebuild it \
     on a node of the newer release";

/// Why a rebuild's deployment does not change what a space runs once an
/// integration was attached to it as `owner` during the deployment.
pub const OWNER_ATTACHED_MEANWHILE: &str = "an integration was attached as `owner` while the \
     space was rebuilt; the rebuild leaves the space as it is. Rebuild it with \
     --include-owner-integrations";

fn not_found(what: String) -> Error {
    Error::new(ErrorCode::RequestNotFound, what)
}

fn in_progress(running: &RebuildRow) -> Error {
    Error::new(
        ErrorCode::RebuildInProgress,
        format!(
            "rebuild {} is running; only one runs at a time. Follow it with `openseat admin \
             rebuilds {}`, or cancel it with --cancel",
            running.id, running.id
        ),
    )
    .with_detail(json!({ "rebuild": running.id.to_string() }))
}

/// How many spaces of a rebuild are in each state, for its events.
fn counts(spaces: &[RebuildSpaceRow]) -> serde_json::Value {
    let count = |state: RebuildSpaceState| spaces.iter().filter(|s| s.state == state).count();
    json!({
        "spaces": spaces.len(),
        "succeeded": count(RebuildSpaceState::Succeeded),
        "failed": count(RebuildSpaceState::Failed),
        "skipped": count(RebuildSpaceState::Skipped),
        "waiting": count(RebuildSpaceState::Waiting),
        "deploying": count(RebuildSpaceState::Deploying),
    })
}

impl<S: Store + 'static> Deployer<S> {
    /// Starts a rebuild of the named spaces, with `all` of every space
    /// with an active version, or with `image` of every space whose active
    /// version runs on an older id of that configured image
    /// ([`Deployer::spaces_on_older_image`], piece 4.3-I), and returns it
    /// as stored. The spaces that
    /// are skipped come first, each with its reason; the others follow in
    /// the order asked, or by name for `all`.
    ///
    /// With `to_backend` the spaces are moved there ([`crate::moving`]);
    /// with `all`, those on it already are left out. A space that may not
    /// be moved refuses the request, with the refusal of
    /// [`Deployer::move_refusal`].
    ///
    /// `in_scope` answers whether the credential opens a space: one it does
    /// not open is not named. `deploys` answers whether it covers
    /// `space.deploy` there: where it does not, the space is skipped with
    /// [`NO_DEPLOY_HERE`]. `binaries` answers whether it covers
    /// `space.deploy_binary` there: where it does not, a space that serves
    /// an uploaded program is skipped with the reason.
    ///
    /// Errors: `request.invalid` for a request with none or more than one
    /// of `spaces`, `all` and `image`, with `image` and `to_backend`, or
    /// with `allow_weaker` and no `to_backend`; the errors of a rebuild by
    /// image;
    /// `request.not_found` for a name that is no space;
    /// `rebuild.in_progress` while a rebuild runs; and the refusals of a
    /// move.
    pub async fn start_rebuild(
        &self,
        by: UserId,
        request: RebuildRequest,
        in_scope: InScope<'_>,
        deploys: InScope<'_>,
        binaries: InScope<'_>,
    ) -> Result<Rebuild> {
        let store = &self.inner.store;
        if request.allow_weaker && request.to_backend.is_none() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "`allow_weaker` applies only to a move; name the backend with `to_backend`",
            ));
        }
        let selections = usize::from(!request.spaces.is_empty())
            + usize::from(request.all)
            + usize::from(request.image.is_some());
        if selections != 1 {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "name the spaces to rebuild, ask for all of them, or name an image (`image`): \
                 exactly one of the three",
            ));
        }
        if request.image.is_some() && request.to_backend.is_some() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "a rebuild by image rebuilds the spaces on the backend they are on; leave out \
                 `to_backend`, or name the spaces to move",
            ));
        }
        if let Some((running, _)) = store.running_rebuild().await? {
            // A rebuild left without a driver is taken up again.
            self.drive_rebuild();
            return Err(in_progress(&running));
        }
        let spaces = if let Some(image) = request.image.as_deref() {
            self.spaces_on_older_image(image).await?
        } else if request.all {
            let mut all: Vec<Space> = store
                .list_spaces()
                .await?
                .into_iter()
                .filter(|s| s.active_version_id.is_some())
                .collect();
            all.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
            all
        } else {
            let mut named = Vec::new();
            let mut seen = BTreeSet::new();
            for name in &request.spaces {
                if !seen.insert(name.as_str()) {
                    continue;
                }
                let space = store
                    .space_by_name(name.as_str())
                    .await?
                    .ok_or_else(|| not_found(format!("there is no space `{name}`")))?;
                // A space the account cannot open is as good as absent,
                // and so is one its credential does not open.
                if !in_scope(&space.name)
                    || matches!(self.inner.may_rebuild.get(), Some(check)
                        if check.may_rebuild(by, Some(space.id)).await
                            == Some(RebuildMay::CannotOpen))
                {
                    return Err(not_found(format!("there is no space `{name}`")));
                }
                named.push(space);
            }
            named
        };

        let now = self.now();
        let id = RebuildId::new();
        let mut skipped = Vec::new();
        let mut rebuilt = Vec::new();
        for space in spaces {
            // The list of a rebuild names no space the account or its
            // credential cannot open. It is decided now, when the rebuild
            // starts.
            if !in_scope(&space.name) {
                continue;
            }
            if let Some(check) = self.inner.may_rebuild.get()
                && check.may_rebuild(by, Some(space.id)).await == Some(RebuildMay::CannotOpen)
            {
                continue;
            }
            if let Some(to) = request.to_backend.as_deref()
                && request.all
                && store.space_backend(space.id).await?.as_deref() == Some(to)
            {
                continue;
            }
            let reason = if deploys(&space.name) {
                let asked = Asked {
                    deploys_binary: binaries(&space.name),
                    ..Asked::by_the_hub()
                };
                self.rebuild_skip_reason(&space, request.include_owner_integrations, by, &asked)
                    .await?
            } else {
                Some(NO_DEPLOY_HERE.to_owned())
            };
            match reason {
                Some(reason) => skipped.push((space.id, space.name, Some(reason))),
                None => {
                    if let Some(to) = request.to_backend.as_deref()
                        && let Some(refused) = self
                            .move_refusal(&space, to, request.allow_weaker, Some(by))
                            .await?
                    {
                        // Which space it is of, for who tells a person more.
                        return Err(match refused.code {
                            ErrorCode::VolumeBackendMismatch => {
                                refused.with_detail(json!({ "space": space.name }))
                            }
                            _ => refused,
                        });
                    }
                    rebuilt.push((space.id, space.name, None));
                }
            }
        }
        let rows: Vec<RebuildSpaceRow> = skipped
            .into_iter()
            .chain(rebuilt)
            .enumerate()
            .map(
                |(position, (space_id, space_name, reason))| RebuildSpaceRow {
                    rebuild_id: id,
                    space_id,
                    space_name,
                    position: i64::try_from(position).unwrap_or(i64::MAX),
                    state: if reason.is_some() {
                        RebuildSpaceState::Skipped
                    } else {
                        RebuildSpaceState::Waiting
                    },
                    phase: None,
                    deployment_id: None,
                    reason,
                    held_since: None,
                    from_backend: None,
                },
            )
            .collect();
        let row = RebuildRow {
            id,
            created_at: now,
            updated_at: now,
            revision: 1,
            requested_by: Some(by),
            state: RebuildState::Running,
            to_backend: request.to_backend.clone(),
            allow_weaker: request.allow_weaker,
            include_owner_integrations: request.include_owner_integrations,
        };
        if let Some(image) = &request.image {
            self.inner
                .rebuilds
                .images
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, image.clone());
        }
        if !store.insert_rebuild(&row, &rows).await? {
            // Another rebuild began meanwhile.
            self.drive_rebuild();
            return match store.running_rebuild().await? {
                Some((running, _)) => Err(in_progress(&running)),
                None => Err(Error::new(
                    ErrorCode::RebuildInProgress,
                    "another rebuild was running a moment ago; try again",
                )),
            };
        }
        let mut detail = counts(&rows);
        detail["rebuild"] = json!(id.to_string());
        detail["include_owner_integrations"] = json!(request.include_owner_integrations);
        if let Some(image) = &request.image {
            detail["image"] = json!(image);
        }
        if let Some(to) = &request.to_backend {
            detail["to_backend"] = json!(to);
            detail["allow_weaker"] = json!(request.allow_weaker);
        }
        self.rebuild_event("rebuild.started", Some(by), detail);
        // Read before the first space's turn begins: the answer shows the
        // rebuild as it was started.
        let started = self.rebuild(id).await;
        self.drive_rebuild();
        started?.ok_or_else(|| not_found(format!("there is no rebuild `{id}`")))
    }

    /// The spaces a rebuild by image takes (§5, piece 4.3-I), by name:
    /// each space whose active version runs on an image id the Hub
    /// recorded under the configured name `image`, other than the id the
    /// name resolves to now, on each backend with an image of that name.
    /// A space that named its image keeps the name at its deployment; one
    /// that did not is given the image §4's rule chooses, as at any
    /// deployment.
    ///
    /// Errors: `backend.image_unknown` when no backend has an image of
    /// that name; `backend.image_missing` or `backend.image_unusable` when
    /// the name's current image cannot be deployed to, since every space's
    /// deployment would fail; a backend that cannot list its images
    /// refuses the request with its error: a space on an older id is never
    /// left out because its backend did not answer.
    async fn spaces_on_older_image(&self, image: &str) -> Result<Vec<Space>> {
        use openseat_types::api::images::ImageState;
        let store = &self.inner.store;
        let mut known = Vec::new();
        let mut names = BTreeSet::new();
        let mut older = BTreeSet::new();
        for (backend, found) in self.inner.backends.images().await {
            let found = found?;
            names.extend(found.iter().map(|f| f.name.clone()));
            let Some(now) = found.iter().find(|f| f.name == image) else {
                continue;
            };
            known.push(backend.clone());
            let Some(current) = now.id.clone() else {
                return Err(Error::new(
                    ErrorCode::BackendImageMissing,
                    format!(
                        "the image `{image}` (`{}`) of the backend `{backend}` is not in the \
                         runtime user's storage, so no space can be rebuilt onto it. Load or \
                         build it as the runtime user and restart the Hub, then rebuild",
                        now.reference
                    ),
                ));
            };
            if now.state != ImageState::Usable || now.undecided {
                return Err(crate::images::unusable(
                    &backend,
                    image,
                    now.reason.as_deref(),
                ));
            }
            for row in store.images(&backend).await? {
                if row.name == image && row.image_id != current {
                    older.insert((backend.clone(), row.image_id));
                }
            }
        }
        if known.is_empty() {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            return Err(Error::new(
                ErrorCode::BackendImageUnknown,
                format!(
                    "no backend has an image named `{}`; the images are: {}",
                    image.escape_default(),
                    if names.is_empty() {
                        "none".to_owned()
                    } else {
                        names.join(", ")
                    }
                ),
            ));
        }
        let mut on = Vec::new();
        for space in store.list_spaces().await? {
            if let Some(at) = self.image_of_active(&space).await?
                && older.contains(&at)
            {
                on.push(space);
            }
        }
        on.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
        Ok(on)
    }

    /// The `(backend, image id)` the space's active version runs on.
    async fn image_of_active(&self, space: &Space) -> Result<Option<(String, String)>> {
        let Some(version_id) = space.active_version_id else {
            return Ok(None);
        };
        let Some(version) = self.inner.store.version(version_id).await? else {
            return Ok(None);
        };
        Ok(version.backend.zip(version.image_id))
    }

    /// Whether the space's active version still runs on an older id of
    /// `image` (C141(6)): an id recorded under that name other than the
    /// one the name resolves to now. The look starts no container.
    async fn still_on_older_image(&self, space: &Space, image: &str) -> Result<bool> {
        let Some((backend, id)) = self.image_of_active(space).await? else {
            return Ok(false);
        };
        let Some(row) = self.inner.store.image(&backend, &id).await? else {
            return Ok(false);
        };
        if row.name != image {
            return Ok(false);
        }
        for (named, found) in self.inner.backends.images_listed().await {
            if named != backend {
                continue;
            }
            let current = found?
                .into_iter()
                .find(|f| f.name == image)
                .and_then(|f| f.id);
            return Ok(current.as_deref() != Some(id.as_str()));
        }
        Ok(true)
    }

    /// The backends of the spaces a rebuild by image would take now, for
    /// the protections the API checks first (C141(6)).
    /// Only spaces `by` may open count: a space it cannot open is as good as
    /// absent.
    pub async fn backends_of_image_rebuild(
        &self,
        image: &str,
        by: UserId,
        in_scope: InScope<'_>,
    ) -> Result<BTreeSet<String>> {
        let mut on = BTreeSet::new();
        for space in self.spaces_on_older_image(image).await? {
            if !self.rebuild_may_name(by, &space, in_scope).await? {
                continue;
            }
            if let Some((backend, _)) = self.image_of_active(&space).await? {
                on.insert(backend);
            }
        }
        Ok(on)
    }

    /// Whether a rebuild by `by` may name the space: false when the account
    /// or the credential cannot open it, and then the space must answer as one that does not
    /// exist. Without a check set, every space may be named.
    pub async fn rebuild_may_name(
        &self,
        by: UserId,
        space: &Space,
        in_scope: InScope<'_>,
    ) -> Result<bool> {
        if !in_scope(&space.name) {
            return Ok(false);
        }
        let Some(check) = self.inner.may_rebuild.get() else {
            return Ok(true);
        };
        match check.may_rebuild(by, Some(space.id)).await {
            Some(RebuildMay::CannotOpen) => Ok(false),
            Some(_) => Ok(true),
            None => Err(StoreError::Unavailable("the roles cannot be read".to_owned()).into()),
        }
    }

    /// Why a space is not rebuilt, if it is not. Asked when the rebuild
    /// is started and again just before the space's turn, so that a space
    /// that changed meanwhile is skipped with the reason it has then.
    ///
    /// This is the rebuild's skip rule. A space on a stopped backend, or
    /// on one that is no longer configured, is skipped with the reason
    /// and the way out (C59, C32).
    pub(crate) async fn rebuild_skip_reason(
        &self,
        space: &Space,
        include_owner_integrations: bool,
        by: UserId,
        asked: &Asked,
    ) -> Result<Option<String>> {
        // A rebuild is a deployment: the account must hold `space.deploy`.
        if let Some(check) = self.inner.may_rebuild.get() {
            match check.may_rebuild(by, Some(space.id)).await {
                Some(RebuildMay::Yes) => {}
                // Not named to an account that cannot open it.
                Some(RebuildMay::NotAtAll) => return Ok(Some(NO_LONGER_ADMIN.to_owned())),
                Some(RebuildMay::NoDeploy | RebuildMay::CannotOpen) => {
                    return Ok(Some(NO_DEPLOY_HERE.to_owned()));
                }
                None => {
                    return Err(
                        StoreError::Unavailable("the roles cannot be read".to_owned()).into(),
                    );
                }
            }
        }
        // Such a space is skipped, and the others are rebuilt.
        // Asked before anything that refuses the request as a whole.
        if self.runs_here(space).is_err() {
            return Ok(Some(OWNER_NOT_KNOWN.to_owned()));
        }
        let Some(active) = space.active_version_id else {
            return Ok(Some(NO_ACTIVE_VERSION.to_owned()));
        };
        // A version of a newer release, whose plan, settings or parameters
        // this release cannot read, is not built again from them (C13,
        // §7): the space is skipped, and the node says so.
        let version = self.inner.store.version(active).await?;
        if let Some(version) = &version
            && version.not_understood.is_some()
        {
            let reason = crate::backends::not_understood(version, space.name.as_str()).message;
            self.event(
                "node.version_unavailable",
                space.id,
                None,
                None,
                serde_json::json!({
                    "version_id": version.id,
                    "version": version.number,
                    "lacks": "understanding",
                    "not_understood": version.not_understood,
                    "during": "rebuild",
                }),
            );
            return Ok(Some(reason));
        }
        // Nor is a version with an uploaded program that no Hub checked,
        // which nothing here starts.
        if let Some(version) = &version
            && let Err(refused) = self.check_uploaded(version).await
        {
            if refused.code != ErrorCode::PlanToolUnavailable {
                return Err(refused);
            }
            return Ok(Some(format!(
                "version {}: {}",
                version.number, refused.message
            )));
        }
        // A rebuild puts the program into service again: the account that
        // started it is asked, and not the space's owner (RS-38). The
        // deployment's plan asks once more.
        if let Some(version) = &version
            && crate::uploaded::is_uploaded(&version.plan)
            && let Err(refused) = self.may_put_in_service(space, by, asked).await
        {
            return Ok(Some(refused.message));
        }
        if let Some(reason) = self.backend_skip_reason(space).await? {
            return Ok(Some(reason));
        }
        if !include_owner_integrations
            && self
                .inner
                .store
                .attachments(space.id)
                .await?
                .iter()
                .any(|a| a.attached_as == AttachedAs::Owner)
        {
            return Ok(Some(OWNER_INTEGRATION.to_owned()));
        }
        Ok(None)
    }

    /// A rebuild with its spaces, as the API shows it. `None` for an id
    /// that is no rebuild.
    pub async fn rebuild(&self, id: RebuildId) -> Result<Option<Rebuild>> {
        let store = &self.inner.store;
        let Some((row, rows)) = store.rebuild(id).await? else {
            return Ok(None);
        };
        let requested_by = match row.requested_by {
            Some(user) => store.user(user).await?.map(|u| u.name),
            None => None,
        };
        // One that is not settled is taken up, should no task drive it.
        if row.state == RebuildState::Running
            || rows.iter().any(|s| {
                matches!(
                    s.state,
                    RebuildSpaceState::Waiting | RebuildSpaceState::Deploying
                )
            })
        {
            self.drive_rebuild();
        }
        let mut spaces = Vec::with_capacity(rows.len());
        for space in rows {
            // A deleted space keeps its row, under the name it had.
            let name = match store.space(space.space_id).await? {
                Some(found) => found.name,
                None => space.space_name,
            };
            spaces.push(RebuildSpace {
                space: name,
                state: space.state,
                phase: space.phase,
                deployment_id: space.deployment_id,
                reason: space.reason,
            });
        }
        Ok(Some(Rebuild {
            id: row.id,
            state: row.state,
            requested_by,
            to_backend: row.to_backend,
            allow_weaker: row.allow_weaker,
            include_owner_integrations: row.include_owner_integrations,
            spaces,
            created_at: Timestamp::from_millis(row.created_at),
            updated_at: Timestamp::from_millis(row.updated_at),
        }))
    }

    /// Stops a rebuild after the deployment under way, which ends as it
    /// would have; no other space's deployment starts. The spaces still
    /// waiting are skipped. A rebuild that has ended is returned as it is.
    pub async fn cancel_rebuild(&self, id: RebuildId, by: UserId) -> Result<Rebuild> {
        let store = &self.inner.store;
        let missing = || not_found(format!("there is no rebuild `{id}`"));
        {
            let _step = self.inner.rebuilds.step.lock().await;
            let (row, _) = store.rebuild(id).await?.ok_or_else(missing)?;
            if row.state == RebuildState::Running {
                // The rebuild ends and its waiting spaces with it, in one
                // step: a Hub that stops meanwhile leaves neither half.
                match store
                    .end_rebuild(
                        id,
                        RebuildState::Cancelled,
                        RebuildSpaceState::Skipped,
                        CANCELLED,
                        self.now(),
                    )
                    .await
                {
                    Ok((_, rows)) => {
                        let mut detail = counts(&rows);
                        detail["rebuild"] = json!(id.to_string());
                        self.rebuild_event("rebuild.cancelled", Some(by), detail);
                    }
                    // It ended meanwhile.
                    Err(StoreError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        // The task records the end of the deployment under way, if any,
        // and takes up a rebuild started next.
        self.drive_rebuild();
        self.rebuild(id).await?.ok_or_else(missing)
    }

    /// Takes up what a stopped Hub left of rebuilds. Call it once at
    /// start, after [`Deployer::recover`] and adoption: a space whose
    /// deployment was under way takes that deployment's outcome, which
    /// `recover` made `failed` if it was cut off; a space of a rebuild that
    /// is over takes its end; and the running rebuild goes on with the
    /// next space.
    pub async fn resume_rebuild(&self) -> Result<()> {
        let settled = self.settle_rebuilds(true).await;
        // What deletions and moves still have to remove is tried again at
        // once, by a task of its own: the start waits for none of it
        // (C126(4)).
        let deployer = self.clone();
        tokio::spawn(async move {
            match deployer.remains_pass().await {
                Ok(pass) => {
                    for error in pass.errors {
                        tracing::warn!("{error}; the housekeeping tries again");
                    }
                }
                Err(e) => tracing::warn!("the rows of remains could not be read: {}", e.message),
            }
        });
        // Driven in any case: the task tries again what failed here.
        self.drive_rebuild();
        settled
    }

    /// For tests that store a rebuild row themselves. The task that
    /// drives the stored rebuilds takes up any row that is `running`,
    /// whoever stored it, and every start or look that finds one wakes it
    /// (order 009): a row the test stores is the task's to end. This
    /// holds the task: it is waited for until it is idle, and none is
    /// started until [`Deployer::release_rebuild_driver`]. Whether it
    /// was idle in time.
    #[doc(hidden)]
    pub async fn hold_rebuild_driver(&self) -> bool {
        for _ in 0..500 {
            {
                let mut driver = locked(&self.inner.rebuilds.driver);
                if !driver.driving {
                    driver.driving = true;
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// Lets the task go again after [`Deployer::hold_rebuild_driver`],
    /// and wakes it.
    #[doc(hidden)]
    pub fn release_rebuild_driver(&self) {
        locked(&self.inner.rebuilds.driver).driving = false;
        self.drive_rebuild();
    }

    /// Wakes the task that drives the stored rebuilds, and starts it
    /// unless it runs. A task that is woken while it works looks at the
    /// store again before it ends, so a rebuild stored before this call
    /// is always taken up.
    fn drive_rebuild(&self) {
        {
            let mut driver = locked(&self.inner.rebuilds.driver);
            driver.woken = true;
            if driver.driving {
                return;
            }
            driver.driving = true;
        }
        let deployer = self.clone();
        tokio::spawn(async move {
            let mut running = Running {
                deployer: &deployer,
                armed: true,
            };
            deployer.drive_rebuilds().await;
            running.armed = false;
        });
    }

    async fn drive_rebuilds(&self) {
        let progress = &self.inner.rebuilds.progress;
        let mut failures = 0;
        let mut seen = progress.load(Ordering::SeqCst);
        loop {
            locked(&self.inner.rebuilds.driver).woken = false;
            match self.drive_rebuilds_once().await {
                Ok(()) => failures = 0,
                Err((id, e)) => {
                    tracing::warn!(rebuild = ?id, "the rebuild could not go on: {}", e.message);
                    // Failures are counted in a row: a pass that stored a
                    // space's end since the last failure starts again.
                    let now = progress.load(Ordering::SeqCst);
                    if now != seen {
                        seen = now;
                        failures = 0;
                    }
                    if let Some(pause) = PAUSES.get(failures) {
                        failures += 1;
                        self.inner.clock.sleep(*pause).await;
                        continue;
                    }
                    failures = 0;
                    if let Some(id) = id {
                        self.give_up_rebuild(id, &e).await;
                    }
                }
            }
            let mut driver = locked(&self.inner.rebuilds.driver);
            if driver.woken {
                continue;
            }
            driver.driving = false;
            return;
        }
    }

    /// One look at the store: the spaces whose end was not recorded, then
    /// the running rebuild, to its end. The error names the rebuild it
    /// stopped, if one.
    async fn drive_rebuilds_once(&self) -> std::result::Result<(), (Option<RebuildId>, Error)> {
        self.settle_ended().await.map_err(|e| (None, e))?;
        let running = self
            .inner
            .store
            .running_rebuild()
            .await
            .map_err(|e| (None, e.into()))?;
        if let Some((row, _)) = running {
            let id = row.id;
            async {
                self.settle_running(id).await?;
                self.run_rebuild(id).await
            }
            .await
            .map_err(|e| (Some(id), e))?;
        }
        Ok(())
    }

    /// Ends a rebuild the store kept failing for: the spaces still waiting
    /// fail with the reason. If even that fails, the rebuild stays
    /// running, and the next wake of the task takes it up.
    async fn give_up_rebuild(&self, id: RebuildId, error: &Error) {
        let reason = format!(
            "the Hub could not go on with the rebuild: {}",
            error.message
        );
        match self
            .inner
            .store
            .end_rebuild(
                id,
                RebuildState::Finished,
                RebuildSpaceState::Failed,
                &reason,
                self.now(),
            )
            .await
        {
            Ok((row, rows)) => {
                let mut detail = counts(&rows);
                detail["rebuild"] = json!(id.to_string());
                detail["error"] = json!(reason);
                self.rebuild_event("rebuild.finished", row.requested_by, detail);
            }
            Err(StoreError::Conflict) => {}
            Err(e) => {
                tracing::warn!(rebuild = %id, "the rebuild could not be ended: {e}");
            }
        }
    }

    /// Gives their end to the spaces of rebuilds that are over and still
    /// `waiting` or `deploying`, and records the outcome of a deployment
    /// of the running rebuild that no task waits for.
    /// A move that cannot be finished or undone yet fails neither the
    /// Hub's start nor a later settle: the space stays held, and a task of
    /// its own tries again (C114). At a Hub's start (`at_start`) a move's
    /// space is only held, and its undo or finish goes to that task at
    /// once, so that the start waits for no operation of a move (C119).
    async fn settle_rebuilds(&self, at_start: bool) -> Result<()> {
        self.settle_ended_with(at_start).await?;
        if let Some((row, _)) = self.inner.store.running_rebuild().await? {
            self.settle_running_with(row.id, at_start).await?;
        }
        Ok(())
    }

    /// Gives their end to the spaces of rebuilds that are over and still
    /// `waiting` or `deploying`.
    async fn settle_ended(&self) -> Result<()> {
        self.settle_ended_with(false).await
    }

    async fn settle_ended_with(&self, at_start: bool) -> Result<()> {
        for (row, rows) in self.inner.store.unsettled_rebuilds().await? {
            for mut space in rows {
                if matches!(
                    space.state,
                    RebuildSpaceState::Waiting | RebuildSpaceState::Deploying
                ) {
                    self.settle_space(&row, &mut space, at_start).await?;
                }
            }
        }
        Ok(())
    }

    /// Records the outcome of each deployment of a running rebuild that no
    /// turn waits for: the space's turn ended without recording it.
    async fn settle_running(&self, id: RebuildId) -> Result<()> {
        self.settle_running_with(id, false).await
    }

    async fn settle_running_with(&self, id: RebuildId, at_start: bool) -> Result<()> {
        let Some((row, rows)) = self.inner.store.rebuild(id).await? else {
            return Ok(());
        };
        if row.state != RebuildState::Running {
            return Ok(());
        }
        for mut space in rows
            .into_iter()
            .filter(|s| s.state == RebuildSpaceState::Deploying)
        {
            self.settle_space(&row, &mut space, at_start).await?;
        }
        Ok(())
    }

    /// Records the end of a space no turn is under way for: one
    /// `deploying` takes its deployment's outcome, waited for if this
    /// process runs it; one `waiting` in a rebuild that is over is
    /// skipped.
    async fn settle_space(
        &self,
        rebuild: &RebuildRow,
        space: &mut RebuildSpaceRow,
        at_start: bool,
    ) -> Result<()> {
        let store = &self.inner.store;
        let over = (rebuild.state != RebuildState::Running).then_some(rebuild.state);
        // A move a stopped Hub left, or one whose data could not be given
        // back: it finishes or is undone by its phase (C57).
        if space.state == RebuildSpaceState::Deploying
            && let Some(to) = rebuild.to_backend.as_deref()
            && (space.phase.is_some() || self.is_moving(space.space_id))
        {
            // A move that a stopped Hub left of a space this release does
            // not run: its row and its data stay as they are, for a node of
            // the newer release. One this process began still ends.
            if !self.is_moving(space.space_id)
                && matches!(self.left_to_newer(space.space_id).await, Ok(true))
            {
                tracing::info!(
                    space = %space.space_name,
                    "a move of a space whose owner this release cannot read is left as it is \
                     for a node of the newer release"
                );
                return Ok(());
            }
            // A task of its own tries it again (C114).
            if self.retrying_move(space.space_id) {
                return Ok(());
            }
            // At a start the space is held at once, and every operation of
            // the move is that task's: the start waits for none (C119).
            if at_start && space.phase.is_some() {
                self.hold_move(space, to, rebuild.requested_by).await;
                self.retry_move(space.clone(), to, rebuild.requested_by, true);
                return Ok(());
            }
            // Its deployment ends first, if this process still drives it.
            if let Some(id) = space.deployment_id
                && locked(&self.inner.running).contains_key(&id)
            {
                let _ = self.wait_deployment(id).await;
            }
            match self.settle_move(space, to, rebuild.requested_by).await {
                Ok(Some(end)) => return self.end_move_row(space, end).await,
                Ok(None) => self.forget_move(space.space_id),
                // Tried again without end; the other spaces and later
                // rebuilds do not wait for it (C114).
                Err(e) => {
                    tracing::warn!(space = %space.space_name, "a move cannot be finished or undone yet: {}; the Hub tries again", e.message);
                    self.note_failed_try(space.space_id, &e).await;
                    self.retry_move(space.clone(), to, rebuild.requested_by, false);
                    return Ok(());
                }
            }
        }
        if space.state == RebuildSpaceState::Waiting {
            if over.is_none() {
                return Ok(());
            }
            space.state = RebuildSpaceState::Skipped;
            space.reason = Some(match over {
                Some(RebuildState::Cancelled) => CANCELLED.to_owned(),
                _ => "the rebuild ended before the space's turn".to_owned(),
            });
            return self.store_rebuild_space(space).await;
        }
        // A deployment whose id could not be stored: kept in memory by this
        // process, or found by its space, trigger and time.
        if space.deployment_id.is_none() {
            space.deployment_id = match self.begun_deployment(rebuild, space.space_id) {
                Some(id) => Some(id),
                None => self.rebuild_deployment_of(rebuild, space.space_id).await?,
            };
        }
        let ended = match space.deployment_id {
            Some(id) if locked(&self.inner.running).contains_key(&id) => {
                match self.wait_deployment(id).await {
                    Ok(ended) => Some(ended),
                    Err(_) => store.deployment(id).await?,
                }
            }
            Some(id) => store.deployment(id).await?,
            None => None,
        };
        match ended {
            Some(deployment) if deployment.state == DeploymentState::Succeeded => {
                space.state = RebuildSpaceState::Succeeded;
            }
            Some(deployment) if deployment.state.is_terminal() => {
                space.state = RebuildSpaceState::Failed;
                space.reason = self.error_of(&deployment).await.map(|e| e.message);
            }
            // None began, and the rebuild was cancelled before.
            None if space.deployment_id.is_none() && over == Some(RebuildState::Cancelled) => {
                space.state = RebuildSpaceState::Skipped;
                space.reason = Some(CANCELLED.to_owned());
            }
            _ => {
                space.state = RebuildSpaceState::Failed;
                space.reason = Some(
                    "the Hub stopped while the space was rebuilt; nothing was activated".to_owned(),
                );
            }
        }
        self.store_rebuild_space(space).await
    }

    /// The deployment a space's turn of `rebuild` made, as this process
    /// keeps it.
    fn begun_deployment(&self, rebuild: &RebuildRow, space: SpaceId) -> Option<DeploymentId> {
        locked(&self.inner.rebuilds.begun)
            .get(&(rebuild.id, space))
            .copied()
    }

    /// The deployment of `space` that `rebuild` made, found in the store:
    /// the first with the trigger `rebuild` made after the rebuild and
    /// before the next rebuild, in the order of their ids. One rebuild
    /// deploys at a time and a space once, a space is marked before its
    /// deployment is created, and a rebuild starts only once the one
    /// before it has ended; so no other deployment fits, and a later
    /// rebuild's deployment of the space comes after it.
    ///
    /// Ids, not times: ids are UUIDv7 values that one process makes in the
    /// order it makes them, also in the same millisecond and when the wall
    /// clock steps back, so the rebuild's own deployment is always found.
    /// What is left is a Hub that restarted after the clock stepped back
    /// and whose rebuild made no deployment: it may then be given a later
    /// rebuild's. That only labels the history of the space in the
    /// rebuild; what is active is the space's own.
    async fn rebuild_deployment_of(
        &self,
        rebuild: &RebuildRow,
        space: SpaceId,
    ) -> Result<Option<DeploymentId>> {
        let store = &self.inner.store;
        let after = rebuild.id.as_uuid();
        // The next rebuild, by time; one made earlier, as a clock that
        // stepped back can show it, bounds nothing.
        let until = store
            .next_rebuild(rebuild)
            .await?
            .map(|next| next.id.as_uuid())
            .filter(|until| *until > after);
        let mut first = None::<DeploymentId>;
        let mut before = None;
        loop {
            // Newest first, by id.
            let page = store.list_deployments(space, before, 50).await?;
            let Some(last) = page.last() else {
                break;
            };
            before = Some(last.id);
            for d in &page {
                let id = d.id.as_uuid();
                if d.trigger == DeploymentTrigger::Rebuild
                    && id > after
                    && until.is_none_or(|until| id < until)
                {
                    first = Some(d.id);
                }
            }
            if last.id.as_uuid() < after || page.len() < 50 {
                break;
            }
        }
        Ok(first)
    }

    async fn run_rebuild(&self, id: RebuildId) -> Result<()> {
        let store = &self.inner.store;
        loop {
            let step = self.inner.rebuilds.step.lock().await;
            let Some((row, rows)) = store.rebuild(id).await? else {
                return Ok(());
            };
            if row.state != RebuildState::Running {
                return Ok(());
            }
            let Some(mut next) = rows
                .iter()
                .find(|s| s.state == RebuildSpaceState::Waiting)
                .cloned()
            else {
                // A space still `deploying` here has no turn under way.
                drop(step);
                self.settle_running(id).await?;
                let _step = self.inner.rebuilds.step.lock().await;
                let finished = match store
                    .finish_rebuild(id, RebuildState::Finished, self.now())
                    .await
                {
                    Ok(_) => {
                        self.inner.rebuilds.progress.fetch_add(1, Ordering::SeqCst);
                        store.rebuild(id).await?.map(|(_, rows)| rows)
                    }
                    // Cancelled meanwhile.
                    Err(StoreError::Conflict) => None,
                    Err(e) => return Err(e.into()),
                };
                if let Some(finished) = finished {
                    let mut detail = counts(&finished);
                    detail["rebuild"] = json!(id.to_string());
                    self.rebuild_event("rebuild.finished", row.requested_by, detail);
                }
                return Ok(());
            };
            // The account that asked for it must still be enabled and hold
            // the permission to rebuild. A Hub gives the check
            // ([`Deployer::set_may_rebuild`]); without one, an enabled
            // administrator is the account that may.
            let by = match row.requested_by {
                Some(user) => match self.inner.may_rebuild.get() {
                    Some(check) => match check.may_rebuild(user, None).await {
                        Some(RebuildMay::Yes) => Some(user),
                        Some(_) => None,
                        None => {
                            return Err(StoreError::Unavailable(
                                "the roles cannot be read".to_owned(),
                            )
                            .into());
                        }
                    },
                    None => store
                        .user(user)
                        .await?
                        .filter(|u| u.role == ServerRole::Admin && !u.disabled)
                        .map(|u| u.id),
                },
                None => None,
            };
            let Some(by) = by else {
                match store
                    .end_rebuild(
                        id,
                        RebuildState::Finished,
                        RebuildSpaceState::Skipped,
                        NO_LONGER_ADMIN,
                        self.now(),
                    )
                    .await
                {
                    Ok((_, rows)) => {
                        self.inner.rebuilds.progress.fetch_add(1, Ordering::SeqCst);
                        let mut detail = counts(&rows);
                        detail["rebuild"] = json!(id.to_string());
                        self.rebuild_event("rebuild.finished", row.requested_by, detail);
                    }
                    Err(StoreError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
                return Ok(());
            };
            drop(step);
            self.rebuild_space(&row, &mut next, by).await?;
        }
    }

    /// The turn of one space: its deployment, waited for, and its outcome.
    async fn rebuild_space(
        &self,
        rebuild: &RebuildRow,
        next: &mut RebuildSpaceRow,
        by: UserId,
    ) -> Result<()> {
        let inner = &self.inner;
        let deadline = inner
            .clock
            .now()
            .saturating_add(inner.config.timeouts.behind_another().as_millis() as u64);
        let mut marked = false;
        let made = loop {
            let step = inner.rebuilds.step.lock().await;
            // Cancelled meanwhile: nothing more starts. A space marked
            // while it waited for another deployment has none.
            match inner.store.rebuild(rebuild.id).await? {
                Some((row, _)) if row.state == RebuildState::Running => {}
                _ => {
                    if marked {
                        next.state = RebuildSpaceState::Skipped;
                        next.reason = Some(CANCELLED.to_owned());
                        return self.store_rebuild_space(next).await;
                    }
                    return Ok(());
                }
            }
            let Some(space) = inner.store.space(next.space_id).await? else {
                // Deleted: the deletion marked its row.
                return Ok(());
            };
            if let Some(reason) = self
                .rebuild_skip_reason(
                    &space,
                    rebuild.include_owner_integrations,
                    by,
                    // The credential is asked once, when the rebuild starts:
                    // it is not kept. The account is asked at each turn.
                    &Asked::by_the_hub(),
                )
                .await?
            {
                next.state = RebuildSpaceState::Skipped;
                next.reason = Some(reason);
                return self.store_rebuild_space(next).await;
            }
            // A rebuild by image: the space is looked at again, and one
            // already on the image's current id is skipped (C141(6)).
            let image = inner
                .rebuilds
                .images
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&rebuild.id)
                .cloned();
            if let Some(image) = image
                && !self.still_on_older_image(&space, &image).await?
            {
                next.state = RebuildSpaceState::Skipped;
                next.reason = Some(format!(
                    "it no longer runs on an older id of the image `{image}`"
                ));
                return self.store_rebuild_space(next).await;
            }
            // An earlier move of the space that is not ended yet holds it.
            if self.is_moving(space.id) {
                next.state = RebuildSpaceState::Skipped;
                next.reason = Some(crate::moving::NOT_ENDED.to_owned());
                return self.store_rebuild_space(next).await;
            }
            // A move is checked again: nothing has stopped yet.
            let from = match rebuild.to_backend.as_deref() {
                Some(to) => {
                    if inner.store.space_backend(space.id).await?.as_deref() == Some(to) {
                        next.state = RebuildSpaceState::Skipped;
                        next.reason = Some(crate::moving::already_on(to));
                        return self.store_rebuild_space(next).await;
                    }
                    if let Some(refused) = self
                        .move_refusal(&space, to, rebuild.allow_weaker, Some(by))
                        .await?
                    {
                        next.state = RebuildSpaceState::Skipped;
                        next.reason = Some(refused.message);
                        return self.store_rebuild_space(next).await;
                    }
                    inner.store.space_backend(space.id).await?
                }
                None => None,
            };
            let Some(active) = (match space.active_version_id {
                Some(version) => inner.store.version(version).await?,
                None => None,
            }) else {
                next.state = RebuildSpaceState::Skipped;
                next.reason = Some(NO_ACTIVE_VERSION.to_owned());
                return self.store_rebuild_space(next).await;
            };
            // Marked before the deployment exists: a Hub that stops in
            // between finds it `deploying` and does not deploy it again.
            if !marked {
                next.state = RebuildSpaceState::Deploying;
                self.store_rebuild_space(next).await?;
                marked = true;
            }
            // The source the active version came from, so that following
            // sees the commit it deployed (C58).
            let source = inner.store.version_source(active.id).await?;
            inner
                .rebuilds
                .including
                .store(rebuild.include_owner_integrations, Ordering::SeqCst);
            if let (Some(to), Some(from)) = (rebuild.to_backend.as_deref(), from.as_deref()) {
                self.begin_move(rebuild.id, next, from, to, by, rebuild.allow_weaker);
            }
            let created = self
                .create_deployment_full(
                    space.id,
                    DeployFrom::Bundle(active.bundle_id),
                    by,
                    false,
                    source,
                    DeploymentTrigger::Rebuild,
                    true,
                    // As above: the plan asks the account alone.
                    Asked {
                        owner: Some(space.owner),
                        ..Asked::by_the_hub()
                    },
                )
                .await;
            // The space was looked at before the deployment was made, and
            // a person's deployment may have ended in between: the space
            // then has another active version than the one read above,
            // and this deployment would put the older bundle over it.
            // From here on no other deployment of the space can begin, so
            // the space is read once more. When its active version is
            // another one, this deployment is asked to stop. A rebuild in
            // place then looks at the space again, as after a wait for a
            // deployment; a move takes the end of its cancelled deployment
            // as it takes any other.
            //
            // A read that fails cannot tell, and is taken as another
            // active version: the deployment is asked to stop on the same
            // path. Nothing here leaves this function before the
            // deployment is recorded below, or waited for (C156(3)).
            if let Ok(deployment) = &created {
                let same = match inner.store.space(space.id).await {
                    Ok(now) => now.and_then(|space| space.active_version_id) == Some(active.id),
                    Err(e) => {
                        tracing::warn!(
                            rebuild = %rebuild.id,
                            space = %space.name,
                            "the space could not be read again once the rebuild's deployment \
                             was made: {e}"
                        );
                        false
                    }
                };
                if !same {
                    tracing::info!(
                        rebuild = %rebuild.id,
                        space = %space.name,
                        deployment = %deployment.id,
                        "the rebuild cancels its deployment: another version of the space \
                         became active meanwhile, or the space could not be read again"
                    );
                    if let Err(e) = self.cancel_deployment(deployment.id).await {
                        tracing::warn!(
                            rebuild = %rebuild.id,
                            deployment = %deployment.id,
                            "the rebuild's deployment could not be asked to stop: {}",
                            e.message
                        );
                    }
                    if !self.is_moving(space.id) {
                        drop(step);
                        match self.wait_deployment(deployment.id).await {
                            // Asked too late: the deployment is the
                            // space's, and the row says so.
                            Ok(ended) if ended.state == DeploymentState::Succeeded => {
                                next.deployment_id = Some(deployment.id);
                                next.state = RebuildSpaceState::Succeeded;
                                return self.store_rebuild_space(next).await;
                            }
                            _ => continue,
                        }
                    }
                }
            }
            match created {
                Ok(deployment) => {
                    next.deployment_id = Some(deployment.id);
                    locked(&inner.rebuilds.begun)
                        .insert((rebuild.id, next.space_id), deployment.id);
                    // Recorded again with its end: a failure here does not
                    // leave the deployment unwatched. A move's row is
                    // written through the move, which writes its phases.
                    let recorded = if self.is_moving(space.id) {
                        self.move_deployment(space.id, deployment.id).await
                    } else {
                        self.store_rebuild_space(next).await
                    };
                    if let Err(e) = recorded {
                        tracing::warn!(rebuild = %rebuild.id, "a rebuild's deployment could not be recorded: {}", e.message);
                    }
                    break Ok(deployment);
                }
                // Another deployment of the space is under way: its end
                // is waited for, and the active version read again then.
                Err(e) if e.code == ErrorCode::DeployInProgress && inner.clock.now() < deadline => {
                    self.forget_move(space.id);
                    drop(step);
                    self.wait_for_space(space.id).await;
                }
                Err(e) => {
                    self.forget_move(space.id);
                    break Err(e);
                }
            }
        };
        if let (Ok(deployment), Some(to)) = (&made, rebuild.to_backend.as_deref()) {
            return self.end_move_turn(next, deployment.id, to, by).await;
        }
        match made {
            Ok(deployment) => match self.wait_deployment(deployment.id).await {
                Ok(ended) if ended.state == DeploymentState::Succeeded => {
                    next.state = RebuildSpaceState::Succeeded;
                }
                Ok(ended) => {
                    next.state = RebuildSpaceState::Failed;
                    next.reason = self.error_of(&ended).await.map(|e| e.message);
                }
                // The space was deleted, and its deployment with it.
                Err(_) if inner.store.space(next.space_id).await?.is_none() => return Ok(()),
                Err(e) => {
                    next.state = RebuildSpaceState::Failed;
                    next.reason = Some(e.message);
                }
            },
            Err(e) if e.code == ErrorCode::RequestNotFound => {
                // The space or its bundle went meanwhile.
                if inner.store.space(next.space_id).await?.is_none() {
                    return Ok(());
                }
                next.state = RebuildSpaceState::Failed;
                next.reason = Some(e.message);
            }
            Err(e) => {
                next.state = RebuildSpaceState::Failed;
                next.reason = Some(e.message);
            }
        }
        self.store_rebuild_space(next).await
    }

    /// The end of a move's turn: its deployment is waited for, then the
    /// move finishes or is undone, and the row takes the outcome.
    async fn end_move_turn(
        &self,
        next: &mut RebuildSpaceRow,
        deployment: openseat_types::id::DeploymentId,
        to: &str,
        by: UserId,
    ) -> Result<()> {
        let ended = self.wait_deployment(deployment).await;
        if let Some(row) = self.move_row(next.space_id).await {
            *next = row;
        }
        let end = match self.settle_move(next, to, Some(by)).await {
            Ok(end) => end,
            // The space stays held, and a task of its own tries again; the
            // rebuild goes on with the next space (C114).
            Err(e) => {
                tracing::warn!(space = %next.space_name, "a move cannot be finished or undone yet: {}; the Hub tries again", e.message);
                self.note_failed_try(next.space_id, &e).await;
                self.retry_move(next.clone(), to, Some(by), false);
                return Ok(());
            }
        };
        match end {
            Some(end) => {
                // The deployment's own error says best why it was undone.
                let end = match (&end, &ended) {
                    (crate::moving::MoveEnd::Undone(_), Ok(ended))
                        if ended.state != DeploymentState::Succeeded =>
                    {
                        crate::moving::MoveEnd::Undone(
                            self.error_of(ended)
                                .await
                                .map(|e| format!("the move was undone: {}", e.message))
                                .unwrap_or_else(|| next.reason.clone().unwrap_or_default()),
                        )
                    }
                    _ => end,
                };
                self.end_move_row(next, end).await
            }
            None => {
                self.forget_move(next.space_id);
                match ended {
                    Ok(ended) if ended.state == DeploymentState::Succeeded => {
                        next.state = RebuildSpaceState::Succeeded;
                    }
                    Ok(ended) => {
                        next.state = RebuildSpaceState::Failed;
                        next.reason = self.error_of(&ended).await.map(|e| e.message);
                    }
                    Err(_) if self.inner.store.space(next.space_id).await?.is_none() => {
                        return Ok(());
                    }
                    Err(e) => {
                        next.state = RebuildSpaceState::Failed;
                        next.reason = Some(e.message);
                    }
                }
                next.phase = None;
                self.store_rebuild_space(next).await
            }
        }
    }

    /// Stores how a move ended in its row, which then has no phase, and
    /// lets the move go.
    pub(crate) async fn end_move_row(
        &self,
        row: &mut RebuildSpaceRow,
        end: crate::moving::MoveEnd,
    ) -> Result<()> {
        match end {
            crate::moving::MoveEnd::Moved => {
                row.state = RebuildSpaceState::Succeeded;
                row.reason = None;
            }
            crate::moving::MoveEnd::Undone(reason) => {
                row.state = RebuildSpaceState::Failed;
                row.reason = Some(reason);
            }
        }
        row.phase = None;
        row.held_since = None;
        self.store_rebuild_space(row).await?;
        self.forget_move(row.space_id);
        Ok(())
    }

    /// Stores a space's row of a rebuild. A row the store keeps as it is
    /// stays so: that of a space deleted meanwhile, which the deletion
    /// marked, and one that had ended in a rebuild that is over.
    async fn store_rebuild_space(&self, row: &RebuildSpaceRow) -> Result<()> {
        let now = self.now();
        match self.inner.store.update_rebuild_space(row, now).await {
            Ok(()) | Err(StoreError::NotFound | StoreError::Conflict) => {
                if matches!(
                    row.state,
                    RebuildSpaceState::Succeeded
                        | RebuildSpaceState::Failed
                        | RebuildSpaceState::Skipped
                ) {
                    locked(&self.inner.rebuilds.begun).remove(&(row.rebuild_id, row.space_id));
                    self.inner.rebuilds.progress.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    fn rebuild_event(&self, kind: &str, actor: Option<UserId>, detail: serde_json::Value) {
        let mut event = Event::new(kind, self.now()).detail(detail);
        if let Some(actor) = actor {
            event = event.actor(actor, None);
        }
        self.inner.events.record(event);
    }

    /// The line a rebuild's deployment begins its log with.
    pub(crate) async fn rebuild_line(&self, space: &Space, by: UserId) -> String {
        let store = &self.inner.store;
        let number = match space.active_version_id {
            Some(id) => store.version(id).await.ok().flatten().map(|v| v.number),
            None => None,
        };
        let name = store
            .user(by)
            .await
            .ok()
            .flatten()
            .map_or_else(|| by.to_string(), |u| u.name);
        match number {
            Some(n) => format!("rebuild of version {n} by {name}"),
            None => format!("rebuild by {name}"),
        }
    }

    /// Why a rebuild's deployment may no longer change what the space
    /// runs, if it may not: the space's active version is no longer the
    /// one whose bundle it deploys, or an integration was attached to it
    /// as `owner` meanwhile and the rebuild does not include such spaces.
    /// Asked once it holds the space's gate.
    pub(crate) async fn rebuilt_may_not_go_on(
        &self,
        row: &openseat_store::model::Deployment,
    ) -> Result<Option<Error>> {
        let space = self.space(row.space_id).await?;
        let active = match space.active_version_id {
            Some(id) => self.inner.store.version(id).await?,
            None => None,
        };
        if !active.is_some_and(|v| Some(v.bundle_id) == row.bundle_id) {
            return Ok(Some(Error::new(
                ErrorCode::DeployCancelled,
                "the space's active version changed while it was rebuilt; the rebuild leaves it \
                 as it is",
            )));
        }
        // Checked again here: an owner who attached an integration during
        // the build would lose the approval the rebuild was meant to keep.
        if !self.inner.rebuilds.including.load(Ordering::SeqCst)
            && self
                .inner
                .store
                .attachments(space.id)
                .await?
                .iter()
                .any(|a| a.attached_as == AttachedAs::Owner)
        {
            return Ok(Some(Error::new(
                ErrorCode::DeployCancelled,
                OWNER_ATTACHED_MEANWHILE,
            )));
        }
        Ok(None)
    }
}

/// Marks the task that drives rebuilds as ended when it ends without
/// returning (a panic), so that the next wake starts another.
struct Running<'a, S: Store + 'static> {
    deployer: &'a Deployer<S>,
    armed: bool,
}

impl<S: Store + 'static> Drop for Running<'_, S> {
    fn drop(&mut self) {
        if self.armed {
            locked(&self.deployer.inner.rebuilds.driver).driving = false;
        }
    }
}
