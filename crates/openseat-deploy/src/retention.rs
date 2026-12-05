//! Bounded disk use: the hourly clean-up of the database and the data
//! directory, and the deletion of a space.

use crate::util::remove_tree;
use crate::{Deployer, locked};
use openseat_exec::ReplaceCheck;
use openseat_store::model::{EnvironmentState, Millis, Space};
use openseat_store::repo::{Store, StoreError};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{SpaceId, UserId};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// What one clean-up removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub sessions: u64,
    pub content_sessions: u64,
    pub auth_codes: u64,
    pub tokens: u64,
    pub login_attempts: u64,
    pub events: u64,
    pub versions: u64,
    /// Bundles whose files were removed.
    pub bundles: u64,
    pub environments: u64,
    /// Published outputs of jobs beyond `outputs_kept`.
    pub outputs: u64,
    pub log_files: u64,
    /// Hourly mail counts older than a day.
    pub mail_counts: u64,
    /// Held foreign bundles an hour old (stage 3b).
    pub held: u64,
    /// Files under `held/` that no row named, left by a crash (stage 3b).
    pub held_files: u64,
    /// Spaces without a type, made by another program, that nothing was
    /// uploaded or deployed to for a day (stage 3b).
    pub typeless_spaces: u64,
    /// Variants that left their settings seven days ago, whose outputs and
    /// mail settings were deleted (stage 3d).
    pub variants: u64,
    /// Deleted spaces whose data a deletion could not remove everywhere,
    /// now removed (C122).
    pub deleted_data: u64,
    /// What could not be done, as text for the Hub's log. The rest of the
    /// clean-up went on.
    pub errors: Vec<String>,
}

/// How long a space without a type that another program made is kept
/// after its last upload or deployment: a day.
const TYPELESS_KEPT_MS: Millis = 24 * 60 * 60 * 1000;

fn millis(duration: Duration) -> Millis {
    Millis::try_from(duration.as_millis()).unwrap_or(Millis::MAX)
}

/// Removes the files of a directory tree that were last written before
/// `cutoff`. Returns how many.
fn remove_old_files(dir: &Path, cutoff: SystemTime) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            removed += remove_old_files(&path, cutoff);
        } else if meta.modified().is_ok_and(|at| at < cutoff) && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

impl<S: Store + 'static> Deployer<S> {
    /// How many versions the space keeps.
    async fn versions_kept(&self, space: &Space) -> Result<usize> {
        let defaults = match space.active_version_id {
            Some(id) => self
                .inner
                .store
                .version(id)
                .await?
                .map(|version| version.plan.defaults().clone()),
            None => None,
        };
        let kept = space
            .settings
            .retention
            .versions_kept
            .or(defaults.and_then(|d| d.retention.versions_kept))
            .unwrap_or(5);
        Ok(usize::try_from(kept).unwrap_or(usize::MAX).max(1))
    }

    /// Deletes the versions of a space beyond its `versions_kept` newest.
    /// The active version is never deleted, however old. Returns how many
    /// were deleted.
    /// Outputs and run records of a job-kind space beyond what its
    /// settings keep.
    async fn prune_job_of(&self, space: &Space, now: Millis) -> Result<u64> {
        let defaults = match space.active_version_id {
            Some(id) => self
                .inner
                .store
                .version(id)
                .await?
                .map(|version| version.plan.defaults().clone()),
            None => None,
        };
        let retention = space
            .settings
            .clone()
            .or(&defaults.unwrap_or_default())
            .retention;
        self.prune_job(
            space.id,
            retention.outputs_kept.unwrap_or(5),
            retention.runs_kept.unwrap_or(50),
            now,
        )
        .await
    }

    pub(crate) async fn prune_versions(&self, space: SpaceId) -> Result<u64> {
        let inner = &self.inner;
        let space = self.space(space).await?;
        let kept = self.versions_kept(&space).await?;
        let versions = inner.store.list_versions(space.id).await?;
        let mut deleted = 0;
        for version in versions.into_iter().skip(kept) {
            if space.active_version_id == Some(version.id) {
                continue;
            }
            match inner.store.delete_version(version.id, self.now()).await {
                Ok(()) => {
                    deleted += 1;
                    self.event(
                        "version.deleted",
                        space.id,
                        None,
                        None,
                        json!({ "version": version.number }),
                    );
                }
                // It became the active version meanwhile.
                Err(StoreError::InUse) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(deleted)
    }

    /// Removes the bundles of a space that no kept version uses and no
    /// deployment in progress needs. The record of a bundle that a past
    /// deployment names stays; its files go, and an upload of the same
    /// content brings them back.
    async fn prune_bundles(&self, space: SpaceId, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        let mut needed: HashSet<_> = inner
            .store
            .list_versions(space)
            .await?
            .into_iter()
            .map(|version| version.bundle_id)
            .collect();
        for deployment in inner.store.list_unfinished_deployments().await? {
            needed.extend(deployment.bundle_id);
        }
        let grace = millis(inner.config.retention.unused_bundle);
        let mut removed = 0;
        for bundle in inner.store.list_bundles(space).await? {
            let last_upload = inner
                .bundles
                .uploaded_at(bundle.id)
                .unwrap_or(bundle.created_at)
                .max(bundle.created_at);
            if needed.contains(&bundle.id) || last_upload > now.saturating_sub(grace) {
                continue;
            }
            match inner.store.delete_bundle(bundle.id).await {
                Ok(()) | Err(StoreError::InUse) => {}
                Err(e) => return Err(e.into()),
            }
            let dir = inner.layout.bundle(space, bundle.id);
            if dir.exists() {
                tokio::task::spawn_blocking(move || remove_tree(&dir))
                    .await
                    .map_err(|e| crate::util::internal(e.to_string()))?
                    .map_err(|e| crate::util::io_error("cannot remove a bundle", &e))?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Deletes the spaces without a type that another program made (they
    /// have an external number) and that nothing was uploaded or deployed
    /// to for a day. A space without a type that a person made, without an
    /// external number, is kept (stage 3b). Each space is looked at again
    /// under its gate and `holding`, and kept while a deployment of it is
    /// not over, an archive it holds has not expired or is claimed, or an
    /// upload to it is under way. A space that fails is reported, and the
    /// others are still looked at. Returns how many were deleted and the
    /// errors.
    async fn prune_typeless_spaces(&self, now: Millis) -> (u64, Vec<String>) {
        let cutoff = now.saturating_sub(TYPELESS_KEPT_MS);
        let spaces = match self.inner.store.list_spaces().await {
            Ok(spaces) => spaces,
            Err(e) => return (0, vec![format!("spaces without a type: {e}")]),
        };
        let mut deleted = 0;
        let mut errors = Vec::new();
        for space in spaces {
            if space.has_type() || space.external.is_none() {
                continue;
            }
            match self.prune_typeless_space(space.id, cutoff, now).await {
                Ok(true) => {
                    tracing::info!(
                        space = %space.name,
                        "deleted a space without a type that nothing was deployed to for a day"
                    );
                    deleted += 1;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(space = %space.name, "a space without a type was not deleted: {e}");
                    errors.push(format!("space without a type `{}`: {e}", space.name));
                }
            }
        }
        (deleted, errors)
    }

    /// Deletes one space without a type if it is still unused. Returns
    /// whether it was deleted.
    async fn prune_typeless_space(&self, id: SpaceId, cutoff: Millis, now: Millis) -> Result<bool> {
        let inner = &self.inner;
        let store = &inner.store;
        let gate = self.gate(id).lock_owned().await;
        let holding = inner.holding.lock().await;
        let Some(space) = store.space(id).await? else {
            return Ok(false);
        };
        if space.has_type() || space.external.is_none() || inner.held_uploads.contains(&id) {
            return Ok(false);
        }
        let newest = store.list_deployments(id, None, 1).await?;
        if store
            .list_unfinished_deployments()
            .await?
            .iter()
            .any(|d| d.space_id == id)
        {
            return Ok(false);
        }
        // The space's `updated_at` is at least the time of its last upload
        // of a foreign bundle, which outlives the bundle.
        let mut last = space.created_at.max(space.updated_at);
        last = last.max(newest.first().map_or(last, |d| d.created_at));
        if let Some(bundle) = store.list_bundles(id).await?.first() {
            last = last.max(bundle.created_at);
        }
        for held in store.held_foreign_bundles(id).await? {
            if held.expires_at > now || inner.claimed.contains(&held.id) {
                return Ok(false);
            }
            last = last.max(held.created_at);
        }
        if last > cutoff {
            return Ok(false);
        }
        self.delete_space_locked(space, None, Box::new(gate), Some(holding), false)
            .await?;
        Ok(true)
    }

    /// Deletes the environments that no version refers to and that have
    /// not been used for `retention.env_unused`.
    async fn prune_environments(&self, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        let cutoff = now.saturating_sub(millis(inner.config.retention.env_unused));
        let mut removed = 0;
        for environment in inner.store.list_environments_unused_since(cutoff).await? {
            // An environment recorded on no backend (a row of an upgraded
            // installation) has a directory that nothing names: removing
            // nothing and deleting the row would leave it on disk for good.
            // The row is kept until a backend is recorded for it.
            if environment.backend.is_none() {
                tracing::warn!(
                    environment = %environment.key,
                    "not removed: no backend is recorded for it, so its directory cannot be \
                     removed; it is kept until one is"
                );
                continue;
            }
            let marked = match inner
                .store
                .set_environment_state(
                    environment.id,
                    environment.revision,
                    EnvironmentState::Deleting,
                    environment.size,
                    self.now(),
                )
                .await
            {
                Ok(marked) => marked,
                // A deployment took it up just now.
                Err(StoreError::Conflict | StoreError::NotFound) => continue,
                Err(e) => return Err(e.into()),
            };
            // On the backend recorded for it, and nowhere else. One whose
            // backend is not configured waits, marked, for it to be back.
            // Whether it is still unused is read under the key's lock, which
            // a deployment that takes it up reads under too (C129(2)).
            let taken_up = Arc::new(AtomicBool::new(false));
            let still_unused = {
                let (store, taken_up) = (Arc::clone(&inner.store), Arc::clone(&taken_up));
                let (id, revision) = (marked.id, marked.revision);
                ReplaceCheck::new(move || {
                    let (store, taken_up) = (Arc::clone(&store), Arc::clone(&taken_up));
                    Box::pin(async move {
                        match store.environment(id).await? {
                            Some(row)
                                if row.revision == revision
                                    && row.state == EnvironmentState::Deleting =>
                            {
                                Ok(())
                            }
                            _ => {
                                taken_up.store(true, Ordering::SeqCst);
                                Err(Error::new(
                                    ErrorCode::ConflictRevision,
                                    "a deployment took the environment up",
                                ))
                            }
                        }
                    })
                })
            };
            if let Err(e) = inner
                .backends
                .remove_environment(&environment.key, Some(still_unused))
                .await
            {
                if taken_up.load(Ordering::SeqCst) {
                    continue;
                }
                // The others are pruned all the same (C129(3)); this one
                // stays marked, and is tried again at the next clean-up.
                tracing::warn!(
                    environment = %environment.key,
                    code = %e.code,
                    "not removed: {}",
                    e.message
                );
                continue;
            }
            match inner
                .store
                .delete_environment(marked.id, marked.revision)
                .await
            {
                Ok(()) => removed += 1,
                // A version refers to it again; its next deployment
                // builds it anew.
                Err(StoreError::InUse | StoreError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(removed)
    }

    /// One clean-up. The Hub calls it every hour with the present time.
    ///
    /// Deletes expired sessions, content sessions, codes and tokens,
    /// login-attempt counts whose delay has passed, events older than
    /// `retention.events` and log files older than `retention.logs`; and
    /// applies version, bundle and environment retention. A part that
    /// fails is reported and does not stop the others.
    pub async fn run_once(&self, now: Millis) -> RetentionReport {
        let inner = &self.inner;
        let store = &inner.store;
        let mut report = RetentionReport::default();
        macro_rules! part {
            ($field:ident, $what:literal, $work:expr) => {
                match $work {
                    Ok(n) => report.$field += n,
                    Err(e) => report.errors.push(format!("{}: {}", $what, Error::from(e))),
                }
            };
        }
        part!(
            sessions,
            "expired sessions",
            store.delete_expired_sessions(now).await
        );
        part!(
            content_sessions,
            "expired content sessions",
            store.delete_expired_content_sessions(now).await
        );
        part!(
            auth_codes,
            "expired codes",
            store.delete_expired_auth_codes(now).await
        );
        part!(
            tokens,
            "expired tokens",
            store.delete_expired_tokens(now).await
        );
        part!(
            login_attempts,
            "login attempts",
            // Kept for an hour after the delay has passed, as the sign-in
            // code keeps them: deleting a count at once would reset the
            // growing delay of a client that keeps guessing.
            store
                .delete_passed_login_attempts(now.saturating_sub(3_600_000))
                .await
        );
        let events_cutoff = now.saturating_sub(millis(inner.config.retention.events));
        part!(
            events,
            "old events",
            store.delete_events_before(events_cutoff).await
        );

        part!(
            mail_counts,
            "mail counts",
            // A count is read only in its own hour; a day is plenty.
            store
                .delete_mail_counts_before(now.saturating_sub(86_400_000))
                .await
        );

        match store.list_spaces().await {
            Ok(spaces) => {
                for space in spaces {
                    part!(versions, "versions", self.prune_versions(space.id).await);
                    part!(bundles, "bundles", self.prune_bundles(space.id, now).await);
                    if space.kind == openseat_store::model::SpaceKind::Job {
                        part!(outputs, "outputs", self.prune_job_of(&space, now).await);
                    }
                }
            }
            Err(e) => report.errors.push(format!("spaces: {e}")),
        }
        part!(
            held,
            "held archives",
            self.expire_held(now).await.map(|n| n as u64)
        );
        part!(
            held_files,
            "files under held/",
            self.sweep_held(crate::foreign::UNNAMED_KEPT).await
        );
        part!(
            variants,
            "removed variants",
            self.purge_gone_variants(now).await
        );
        let (typeless, errors) = self.prune_typeless_spaces(now).await;
        report.typeless_spaces += typeless;
        report.errors.extend(errors);
        part!(
            environments,
            "environments",
            self.prune_environments(now).await
        );
        part!(
            deleted_data,
            "what deleted spaces left",
            self.retry_left_data().await
        );

        let layout = inner.layout.clone();
        let keep = inner.config.retention.logs;
        report.log_files = tokio::task::spawn_blocking(move || {
            let Some(cutoff) = SystemTime::now().checked_sub(keep) else {
                return 0;
            };
            [
                layout.deployment_logs(),
                layout.build_logs(),
                layout.instance_logs(),
                layout.run_logs(),
            ]
            .iter()
            .map(|dir| remove_old_files(dir, cutoff))
            .sum()
        })
        .await
        .unwrap_or(0);
        inner.bundles.forget_uploads_before(
            now.saturating_sub(millis(inner.config.retention.unused_bundle)),
        );
        report
    }

    /// Deletes a space: its deployment in progress is cancelled, its
    /// instances are stopped, its records are deleted, and its data
    /// directory, bundles, private environments and deployment logs are
    /// removed. Events are kept. Safe to repeat.
    pub async fn delete_space(&self, space_id: SpaceId, actor: Option<UserId>) -> Result<()> {
        let inner = &self.inner;
        let Some(space) = inner.store.space(space_id).await? else {
            // Deleted before: what that deletion could not remove is tried
            // again, and what is still left is said (C122).
            self.find_left_of(space_id).await?;
            return self.retry_left_of(space_id).await.unwrap_or(Ok(()));
        };
        // A deployment in progress would start instances of a space that
        // is going away. A move's own deployment is not cancelled before
        // the deletion holds the space's gate (C122): it is waited for.
        let mut moves = Vec::new();
        let running: Vec<_> = locked(&inner.running)
            .iter()
            .filter(|(_, running)| running.space == space_id)
            .filter_map(|(id, running)| {
                if running.moving {
                    moves.push((*id, running.done.clone()));
                    return None;
                }
                let _ = running.cancel.send(true);
                Some(running.done.clone())
            })
            .collect();
        for mut done in running {
            let ended = done.wait_for(|done| *done);
            if tokio::time::timeout(Duration::from_secs(60), ended)
                .await
                .is_err()
            {
                return Err(Error::new(
                    ErrorCode::DeployInProgress,
                    format!(
                        "a deployment of space `{}` did not stop; cancel it, then delete the \
                         space again",
                        space.name
                    ),
                ));
            }
        }
        // The move's deployment ends by itself, or, while it has not
        // stopped the space yet, the deletion takes the gate and cancels it
        // then. Neither in time: nothing of the move is changed.
        let mut own_gate = None;
        for (id, mut done) in moves {
            let gate = self.gate(space_id);
            let mut ending = done.clone();
            let ended = async move {
                let _ = ending.wait_for(|done| *done).await;
            };
            let guard = tokio::select! {
                () = ended => None,
                // Held already: one move at a time, but never twice.
                () = std::future::ready(()), if own_gate.is_some() => own_gate.take(),
                guard = gate.lock_owned() => Some(guard),
                () = inner.clock.sleep(crate::moving::DELETION_WAIT) => {
                    return Err(Error::new(
                        ErrorCode::DeployInProgress,
                        format!(
                            "space `{}` was not deleted: its move is under way and did not \
                             reach an end in time; the move goes on as it was. Delete the \
                             space again",
                            space.name
                        ),
                    ));
                }
            };
            let Some(guard) = guard else {
                continue;
            };
            if let Some(running) = locked(&inner.running).get(&id) {
                let _ = running.cancel.send(true);
            }
            own_gate = Some(guard);
            let stopped = async move {
                let _ = done.wait_for(|done| *done).await;
            };
            if tokio::time::timeout(Duration::from_secs(60), stopped)
                .await
                .is_err()
            {
                return Err(Error::new(
                    ErrorCode::DeployInProgress,
                    format!(
                        "the move of space `{}` did not stop; delete the space again",
                        space.name
                    ),
                ));
            }
        }
        // The move and the backends of a move the store holds a phase for,
        // read while its rows are there: a deletion repeated after a failed
        // one finds them still (C119).
        let stored = self.stored_move(space_id).await?;
        // A move changes nothing of the space until the deletion holds its
        // gate (C119): the step under way ends first, and no other begins.
        // When it does not end in time, the move is left as it was.
        let held_move = self.move_for_deletion(space_id).await.map_err(|e| {
            Error::new(
                ErrorCode::DeployInProgress,
                format!("space `{}` was not deleted: {}", space.name, e.message),
            )
        })?;
        let gate: Box<dyn Send> = match (held_move.as_ref().and_then(|m| m.held.clone()), own_gate)
        {
            // The move holds the gate: the deletion holds it through the
            // move.
            (Some(held), _) => Box::new(held),
            (None, Some(gate)) => Box::new(gate),
            (None, None) => {
                let gate = tokio::select! {
                    gate = self.gate(space_id).lock_owned() => gate,
                    () = inner.clock.sleep(crate::moving::DELETION_WAIT) => {
                        return Err(Error::new(
                            ErrorCode::DeployInProgress,
                            format!(
                                "a change to space `{}` did not end; delete the space again",
                                space.name
                            ),
                        ));
                    }
                };
                Box::new(gate)
            }
        };
        // Its runs are ended, and nothing of it is served any more.
        self.end_runs_of(space_id).await?;
        let row = match self.move_row(space_id).await {
            Some(row) if row.phase.is_some() => Some(row),
            _ => stored.as_ref().map(|(row, _)| row.clone()),
        };
        let ends = held_move
            .as_ref()
            .and_then(|m| m.ends.clone())
            .or(stored.map(|(_, ends)| ends));
        let recorded = inner.store.space_backend(space_id).await?;
        let name = space.name.to_string();
        let deleted = self
            .delete_space_locked(space, actor, gate, None, ends.is_some())
            .await;
        // Once the space is gone, the move's tries end, and what it left on
        // either backend or with the Hub's user goes, or is said (C122).
        if matches!(inner.store.space(space_id).await, Ok(None)) {
            self.end_move_for_deletion(space_id);
            drop(held_move);
            if let Some((from, to)) = ends {
                let mut names = vec![from, to];
                names.extend(recorded);
                let left = self.discard_deleted_data(space_id, &name, row, names).await;
                deleted?;
                return left;
            }
        }
        deleted
    }

    /// The rest of [`Deployer::delete_space`], under the space's gate.
    /// `holding`, when given, is let go once the records are deleted.
    ///
    /// The space's data directory on its recorded backend is removed
    /// before its records (C122): a removal that fails leaves the space,
    /// stopped, and the deletion says why; it can be asked again. A space
    /// whose move the store records (`moved`) has its data removed on both
    /// of the move's backends after its records, by the caller.
    async fn delete_space_locked(
        &self,
        space: Space,
        actor: Option<UserId>,
        gate: Box<dyn Send>,
        holding: Option<tokio::sync::MutexGuard<'_, ()>>,
        moved: bool,
    ) -> Result<()> {
        let inner = &self.inner;
        let space_id = space.id;
        // What the records name is collected before they go, with the
        // backends it is on. A backend that is not configured refuses the
        // deletion before anything is deleted (C53): its directories could
        // not be removed.
        let backend = inner.backends.recorded_space(space_id).await?;
        // A space recorded on no backend has no data directory anywhere
        // (C53): a first deployment records the backend before it prepares
        // anything (C54). A space that has versions recorded on no backend
        // was deployed before backends were recorded: a row of an upgraded
        // installation that is not assigned yet (C60). Its directory is on
        // a backend nothing names, so the deletion is refused until the
        // space is assigned: the data is neither left behind with no record
        // nor removed on a guessed backend.
        if backend.is_none()
            && inner
                .store
                .list_versions(space_id)
                .await?
                .iter()
                .any(|v| v.backend.is_none())
        {
            return Err(unassigned_refusal(&format!(
                "the space `{}` was deployed before backends were recorded",
                space.name
            )));
        }
        let mut private_keys = Vec::new();
        for state in [
            EnvironmentState::Building,
            EnvironmentState::Ready,
            EnvironmentState::Failed,
            EnvironmentState::Deleting,
        ] {
            for environment in inner.store.list_environments_in_state(state).await? {
                if environment.private_space_id == Some(space_id) {
                    inner.backends.configured(environment.backend.as_deref())?;
                    if environment.backend.is_none() {
                        return Err(unassigned_refusal(&format!(
                            "the private environment `{}` of the space `{}` was made before \
                             backends were recorded",
                            environment.key, space.name
                        )));
                    }
                    private_keys.push((environment.key, environment.backend));
                }
            }
        }
        inner.dispatcher.remove_space(space_id).await;
        if !moved {
            // Asked again on `busy` (C124(8)).
            self.busy_again(|| inner.backends.remove_space_on(backend.as_deref(), space_id))
                .await
                .map_err(|e| {
                    Error::new(
                        e.code,
                        format!(
                            "space `{}` was not deleted: its data directory could not be removed: \
                             {}. The space stays, stopped; delete it again",
                            space.name, e.message
                        ),
                    )
                })?;
        }
        let mut logs = Vec::new();
        let mut before = None;
        loop {
            let page = inner.store.list_deployments(space_id, before, 200).await?;
            let Some(last) = page.last() else {
                break;
            };
            before = Some(last.id);
            logs.extend(page.iter().map(|d| inner.logs.path(d.id)));
        }
        let mut before = None;
        loop {
            let page = inner.store.list_runs(space_id, before, 200).await?;
            let Some(last) = page.last() else {
                break;
            };
            before = Some(last.id);
            logs.extend(
                page.iter()
                    .map(|run| openseat_exec::runs::run_log(&inner.layout, run.id)),
            );
        }
        let outputs = inner.layout.outputs(space_id);

        let mut revision = space.revision;
        let mut deleted = false;
        for _ in 0..8 {
            match inner.store.delete_space_cascade(space_id, revision).await {
                Ok(()) => {
                    deleted = true;
                    break;
                }
                Err(StoreError::Conflict) => match inner.store.space(space_id).await? {
                    Some(current) => revision = current.revision,
                    None => {
                        deleted = true;
                        break;
                    }
                },
                Err(e) => return Err(e.into()),
            }
        }
        if !deleted {
            return Err(StoreError::Conflict.into());
        }
        drop(holding);
        drop(gate);
        self.forget_gate(space_id);

        let bundles: Option<PathBuf> = inner
            .layout
            .bundle(space_id, openseat_types::id::BundleId::new())
            .parent()
            .map(Path::to_path_buf);
        for (key, on) in private_keys {
            inner
                .backends
                .remove_environment_on(on.as_deref(), &key, None)
                .await?;
        }
        let held = inner.layout.held_dir(space_id);
        tokio::task::spawn_blocking(move || {
            for log in logs {
                let _ = std::fs::remove_file(log);
            }
            remove_tree(&held).map_err(|e| {
                crate::util::io_error("cannot remove the space's held archives", &e)
            })?;
            remove_tree(&outputs)
                .map_err(|e| crate::util::io_error("cannot remove the space's outputs", &e))?;
            match bundles {
                Some(dir) => remove_tree(&dir)
                    .map_err(|e| crate::util::io_error("cannot remove the space's bundles", &e)),
                None => Ok(()),
            }
        })
        .await
        .map_err(|e| crate::util::internal(e.to_string()))??;
        self.event(
            "space.deleted",
            space_id,
            actor,
            None,
            json!({ "name": space.name.as_str() }),
        );
        Ok(())
    }
}

/// The refusal to delete what has no backend recorded: `503`
/// `backend.missing`, as for a space whose backend is not configured, with
/// the way out: the upgrade's assignment.
fn unassigned_refusal(what: &str) -> openseat_types::Error {
    openseat_types::Error::new(
        openseat_types::ErrorCode::BackendMissing,
        format!(
            "{what}, and is on no backend yet, so its data cannot be found to be removed. Stop \
             the Hub, give the rows of before the upgrade their backend with `openseat-hub \
             backend assign <name>`, start the Hub, and delete it again"
        ),
    )
}
