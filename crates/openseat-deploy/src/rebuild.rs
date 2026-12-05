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

use crate::{Deployer, deployment::DeployFrom, locked};
use openseat_store::model::{DeploymentState, RebuildRow, RebuildSpaceRow, Space};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::Timestamp;
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::rebuilds::{
    Rebuild, RebuildRequest, RebuildSpace, RebuildSpaceState, RebuildState,
};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::{RebuildId, UserId};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// What this process knows of rebuilds.
#[derive(Default)]
pub(crate) struct Rebuilds {
    /// Held from the look at a rebuild's state to the start of the
    /// deployment of its next space, and by a cancel: a cancel either
    /// comes before that look, or after the deployment began.
    step: tokio::sync::Mutex<()>,
    /// The rebuild a task of this process drives.
    driven: Mutex<Option<RebuildId>>,
}

/// Why a space with an integration attached as `owner` is skipped.
pub const OWNER_INTEGRATION: &str = "an integration is attached as `owner`: after a rebuild \
     its owner must approve the space again. Rebuild it with --include-owner-integrations";

/// Why a space with no active version is skipped.
pub const NO_ACTIVE_VERSION: &str = "the space has no active version";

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
    /// Starts a rebuild of the named spaces, or with `all` of every space
    /// with an active version, and returns it as stored. The spaces that
    /// are skipped come first, each with its reason; the others follow in
    /// the order asked, or by name for `all`.
    ///
    /// Errors: `request.invalid` for a request with neither or both of
    /// `spaces` and `all`, or with `to_backend` or `allow_weaker` (moves
    /// come later); `request.not_found` for a name that is no space;
    /// `rebuild.in_progress` while a rebuild runs.
    pub async fn start_rebuild(&self, by: UserId, request: RebuildRequest) -> Result<Rebuild> {
        let store = &self.inner.store;
        if request.to_backend.is_some() || request.allow_weaker {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "moving spaces to another backend needs a kind that supports it, and no kind \
                 of this release does; leave out `to_backend` and `allow_weaker`",
            ));
        }
        if request.all == !request.spaces.is_empty() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "name the spaces to rebuild, or ask for all of them; not both",
            ));
        }
        if let Some((running, _)) = store.running_rebuild().await? {
            return Err(in_progress(&running));
        }
        let spaces = if request.all {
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
                named.push(space);
            }
            named
        };

        let now = self.now();
        let id = RebuildId::new();
        let mut skipped = Vec::new();
        let mut rebuilt = Vec::new();
        for space in spaces {
            match self
                .rebuild_skip_reason(&space, request.include_owner_integrations)
                .await?
            {
                Some(reason) => skipped.push((space.id, space.name, Some(reason))),
                None => rebuilt.push((space.id, space.name, None)),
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
            to_backend: None,
            allow_weaker: false,
            include_owner_integrations: request.include_owner_integrations,
        };
        if !store.insert_rebuild(&row, &rows).await? {
            // Another rebuild began meanwhile.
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
        self.rebuild_event("rebuild.started", Some(by), detail);
        // Read before the first space's turn begins: the answer shows the
        // rebuild as it was started.
        let started = self.rebuild(id).await;
        self.drive_rebuild(id);
        started?.ok_or_else(|| not_found(format!("there is no rebuild `{id}`")))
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
    ) -> Result<Option<String>> {
        if space.active_version_id.is_none() {
            return Ok(Some(NO_ACTIVE_VERSION.to_owned()));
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
            let (row, rows) = store.rebuild(id).await?.ok_or_else(missing)?;
            if row.state == RebuildState::Running {
                match store
                    .finish_rebuild(id, RebuildState::Cancelled, self.now())
                    .await
                {
                    Ok(_) => {
                        let mut rows = rows;
                        for space in rows
                            .iter_mut()
                            .filter(|s| s.state == RebuildSpaceState::Waiting)
                        {
                            space.state = RebuildSpaceState::Skipped;
                            space.reason = Some("the rebuild was cancelled".to_owned());
                            self.store_rebuild_space(space).await?;
                        }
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
        self.rebuild(id).await?.ok_or_else(missing)
    }

    /// Takes up the rebuild a stopped Hub left running. Call it once at
    /// start, after [`Deployer::recover`] and adoption: the space whose
    /// deployment was under way takes that deployment's outcome, which
    /// `recover` made `failed` if it was cut off, and the rebuild goes on
    /// with the next space.
    pub async fn resume_rebuild(&self) -> Result<()> {
        let store = &self.inner.store;
        let Some((row, rows)) = store.running_rebuild().await? else {
            return Ok(());
        };
        for mut space in rows
            .into_iter()
            .filter(|s| s.state == RebuildSpaceState::Deploying)
        {
            // A deployment this process drives is the task's to record.
            if space
                .deployment_id
                .is_some_and(|d| locked(&self.inner.running).contains_key(&d))
            {
                continue;
            }
            let ended = match space.deployment_id {
                Some(id) => store.deployment(id).await?,
                None => None,
            };
            match ended {
                Some(deployment) if deployment.state == DeploymentState::Succeeded => {
                    space.state = RebuildSpaceState::Succeeded;
                }
                Some(deployment) if deployment.state.is_terminal() => {
                    space.state = RebuildSpaceState::Failed;
                    space.reason = self.deployment_error(&deployment).map(|e| e.message);
                }
                _ => {
                    space.state = RebuildSpaceState::Failed;
                    space.reason = Some(
                        "the Hub stopped while the space was rebuilt; nothing was activated"
                            .to_owned(),
                    );
                }
            }
            self.store_rebuild_space(&space).await?;
        }
        self.drive_rebuild(row.id);
        Ok(())
    }

    /// Starts the task that takes the rebuild's spaces one at a time,
    /// unless one of this process drives it already.
    fn drive_rebuild(&self, id: RebuildId) {
        {
            let mut driven = locked(&self.inner.rebuilds.driven);
            if driven.is_some() {
                return;
            }
            *driven = Some(id);
        }
        let deployer = self.clone();
        tokio::spawn(async move {
            if let Err(e) = deployer.run_rebuild(id).await {
                tracing::warn!(rebuild = %id, "the rebuild stopped: {}", e.message);
            }
            *locked(&deployer.inner.rebuilds.driven) = None;
        });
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
                let mut finished = rows;
                // A space marked but never begun, if any, did not happen.
                for space in finished
                    .iter_mut()
                    .filter(|s| s.state == RebuildSpaceState::Deploying)
                {
                    space.state = RebuildSpaceState::Failed;
                    space
                        .reason
                        .get_or_insert_with(|| "it did not begin".to_owned());
                    self.store_rebuild_space(space).await?;
                }
                match store
                    .finish_rebuild(id, RebuildState::Finished, self.now())
                    .await
                {
                    Ok(_) | Err(StoreError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
                let mut detail = counts(&finished);
                detail["rebuild"] = json!(id.to_string());
                self.rebuild_event("rebuild.finished", row.requested_by, detail);
                return Ok(());
            };
            // The account that asked for it may have been deleted since.
            let by = match row.requested_by {
                Some(user) if store.user(user).await?.is_some() => user,
                _ => {
                    for space in rows
                        .iter()
                        .filter(|s| s.state == RebuildSpaceState::Waiting)
                    {
                        let mut space = space.clone();
                        space.state = RebuildSpaceState::Skipped;
                        space.reason =
                            Some("the administrator who started the rebuild was deleted".into());
                        self.store_rebuild_space(&space).await?;
                    }
                    continue;
                }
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
            .saturating_add(inner.config.timeouts.queue.as_millis() as u64);
        let mut marked = false;
        let made = loop {
            let step = inner.rebuilds.step.lock().await;
            // Cancelled meanwhile: nothing more starts.
            match inner.store.rebuild(rebuild.id).await? {
                Some((row, _)) if row.state == RebuildState::Running => {}
                _ => return Ok(()),
            }
            let Some(space) = inner.store.space(next.space_id).await? else {
                // Deleted: the deletion marked its row.
                return Ok(());
            };
            if let Some(reason) = self
                .rebuild_skip_reason(&space, rebuild.include_owner_integrations)
                .await?
            {
                next.state = RebuildSpaceState::Skipped;
                next.reason = Some(reason);
                return self.store_rebuild_space(next).await;
            }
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
            let created = self
                .create_deployment_full(
                    space.id,
                    DeployFrom::Bundle(active.bundle_id),
                    by,
                    false,
                    source,
                    DeploymentTrigger::Rebuild,
                    true,
                )
                .await;
            match created {
                Ok(deployment) => {
                    next.deployment_id = Some(deployment.id);
                    self.store_rebuild_space(next).await?;
                    break Ok(deployment);
                }
                // Another deployment of the space is under way: its end
                // is waited for, and the active version read again then.
                Err(e) if e.code == ErrorCode::DeployInProgress && inner.clock.now() < deadline => {
                    drop(step);
                    self.wait_for_space(space.id).await;
                }
                Err(e) => break Err(e),
            }
        };
        match made {
            Ok(deployment) => match self.wait_deployment(deployment.id).await {
                Ok(ended) if ended.state == DeploymentState::Succeeded => {
                    next.state = RebuildSpaceState::Succeeded;
                }
                Ok(ended) => {
                    next.state = RebuildSpaceState::Failed;
                    next.reason = self.deployment_error(&ended).map(|e| e.message);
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

    /// Stores a space's row of a rebuild. A row the store keeps as it is
    /// stays so: that of a space deleted meanwhile, which the deletion
    /// marked, and one that had ended in a rebuild that is over.
    async fn store_rebuild_space(&self, row: &RebuildSpaceRow) -> Result<()> {
        let now = self.now();
        match self.inner.store.update_rebuild_space(row, now).await {
            Ok(()) | Err(StoreError::NotFound | StoreError::Conflict) => Ok(()),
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
    /// one whose bundle it deploys. Asked once it holds the space's gate.
    pub(crate) async fn rebuilt_may_not_go_on(
        &self,
        row: &openseat_store::model::Deployment,
    ) -> Result<Option<Error>> {
        let space = self.space(row.space_id).await?;
        let active = match space.active_version_id {
            Some(id) => self.inner.store.version(id).await?,
            None => None,
        };
        if active.is_some_and(|v| Some(v.bundle_id) == row.bundle_id) {
            return Ok(None);
        }
        Ok(Some(Error::new(
            ErrorCode::DeployCancelled,
            "the space's active version changed while it was rebuilt; the rebuild leaves it as \
             it is",
        )))
    }
}
