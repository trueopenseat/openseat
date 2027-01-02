//! Bounded disk use: the hourly clean-up of the database and the data
//! directory, and the deletion of a space.

use crate::same_owner;
use crate::util::remove_tree;
use crate::{Deployer, Mutex, locked};
use openseat_exec::ReplaceCheck;
use openseat_store::model::{EnvironmentState, Millis, Remain, RemainKind, Space};
use openseat_store::repo::{Store, StoreError};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::DeploymentId;
use openseat_types::id::{SpaceId, UserId};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// How long a tree that a rebuild replaced, or that no row records, stays
/// before the retention pass removes it. Its own setting: the grace of a
/// bundle that is not used does not change it (C145).
const OLD_TREE_GRACE: Duration = Duration::from_secs(24 * 3600);

/// How often the clean-up pass runs on each node, and with it
/// `give_stale_specs`. The Hub calls `Deployer::run_once`
/// this often.
pub const CLEANUP_PERIOD: Duration = Duration::from_secs(60 * 60);

// A tree that stopped being the proved one counts its grace from the proof;
// specs on other nodes may name it until the clean-up pass there gives them
// the new one, so the grace is longer than the period of that pass (C150(3)).
const _: () = assert!(OLD_TREE_GRACE.as_secs() > CLEANUP_PERIOD.as_secs());

/// What this node holds: the trees its specs and its instances name, and
/// the environments of instances whose tree is not known.
#[derive(Default)]
struct Held {
    trees: HashSet<String>,
    environments: HashSet<openseat_types::id::EnvironmentId>,
}

impl Held {
    fn holds(&self, old: &openseat_store::model::OldTree) -> bool {
        self.trees.contains(&old.name) || self.environments.contains(&old.environment_id)
    }
}

/// What a deletion did (C126(5), C131(7)): the space is gone; `waiting`
/// things of it could not be removed yet. `message` says, for an
/// administrator, which and why, and that `openseat admin status` names
/// them; `owner_message` says, for an owner who is not one, which kinds of
/// things are still being removed, without the Hub's paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    pub waiting: usize,
    pub message: Option<String>,
    pub owner_message: Option<String>,
}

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
    /// Old trees a rebuild left, removed (stage 5, C97).
    pub old_trees: u64,
    /// Trees under the environments' directory that nothing recorded,
    /// removed (stage 5, C97).
    pub unrecorded_trees: u64,
    /// What of the cache of Rust builds was removed: directories of builds and
    /// spaces that are gone, and what was over `cache.max_size`.
    pub cargo_cache: u64,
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
    /// Rows of remains whose thing is now removed, or ended because their
    /// backend is no longer configured (C126(4)). What still waits is in
    /// `errors`.
    pub remains: u64,
    /// What could not be done, as text for the Hub's log. The rest of the
    /// clean-up went on.
    pub errors: Vec<String>,
    /// Whether this process held the lease `retention` (stage 5, C5):
    /// without it nothing but its own memory was cleaned.
    pub lease_held: bool,
    /// Whether the clean-up stopped between two parts because its lease
    /// may have been lost: a renewal failed, or 20 s passed since the
    /// last one that succeeded.
    pub stopped: bool,
}

/// The lease under which the clean-up of the database and of the shared
/// data directory runs (stage 5, C5).
pub const LEASE: &str = "retention";

/// How long the lease `retention` is held without a renewal.
pub(crate) const LEASE_TTL: Duration = Duration::from_secs(30);

/// How often it is renewed while a clean-up runs.
const RENEW_EVERY: Duration = Duration::from_secs(10);

/// The lease of a housekeeping, such as `retention`, as a clean-up holds
/// it: renewed beside the clean-up every [`RENEW_EVERY`], and lost once a
/// renewal finds it gone or [`openseat_store::MEMBER_WRITES_FOR`] passed
/// since the renewal that last succeeded was sent, on the lease's clock
/// (C118(9)).
pub(crate) struct Renewed {
    lost: Arc<AtomicBool>,
    renewed_at: Arc<std::sync::atomic::AtomicU64>,
    renewer: tokio::task::JoinHandle<()>,
}

pub(crate) fn clock_ms() -> u64 {
    u64::try_from(openseat_store::lease_clock().as_millis()).unwrap_or(u64::MAX)
}

impl Renewed {
    pub(crate) fn start<S: Store + 'static>(
        store: Arc<S>,
        name: &'static str,
        lease: openseat_store::model::LeaseHeld,
        sent: u64,
    ) -> Renewed {
        let lost = Arc::new(AtomicBool::new(false));
        let renewed_at = Arc::new(std::sync::atomic::AtomicU64::new(sent));
        let renewer = tokio::spawn({
            let lost = Arc::clone(&lost);
            let renewed_at = Arc::clone(&renewed_at);
            async move {
                loop {
                    tokio::time::sleep(RENEW_EVERY).await;
                    let sent = clock_ms();
                    // Renew only: a lease that was given up is not taken
                    // again (piece 5.2e1).
                    match store.renew_lease(name, &lease.holder, LEASE_TTL).await {
                        Ok(Some(held)) if held.fencing == lease.fencing => {
                            renewed_at.store(sent, Ordering::SeqCst);
                        }
                        Ok(_) => {
                            lost.store(true, Ordering::SeqCst);
                            return;
                        }
                        // The time decides.
                        Err(e) => tracing::warn!("the lease `{name}` was not renewed: {e}"),
                    }
                }
            }
        });
        Renewed {
            lost,
            renewed_at,
            renewer,
        }
    }

    /// Whether the clean-up may go on with its next part.
    pub(crate) fn alive(&self) -> bool {
        let since = clock_ms().saturating_sub(self.renewed_at.load(Ordering::SeqCst));
        !self.lost.load(Ordering::SeqCst)
            && u128::from(since) < openseat_store::MEMBER_WRITES_FOR.as_millis()
    }
}

impl Drop for Renewed {
    fn drop(&mut self) {
        self.renewer.abort();
    }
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
    ///
    /// `None` when the space does not say and the active version is one
    /// this release cannot read: its plan's defaults are stand-ins, and
    /// nothing is judged by them (C13, §7), so nothing is deleted by count.
    async fn versions_kept(&self, space: &Space) -> Result<Option<usize>> {
        let (defaults, unread) = self.defaults_of_active(space).await?;
        let Some(kept) = space
            .settings
            .retention
            .versions_kept
            .or(defaults.and_then(|d| d.retention.versions_kept))
            .or(if unread { None } else { Some(5) })
        else {
            return Ok(None);
        };
        Ok(Some(usize::try_from(kept).unwrap_or(usize::MAX).max(1)))
    }

    /// The defaults of the active version's plan, and whether that version
    /// is one this release cannot read (then there are none to judge by).
    async fn defaults_of_active(
        &self,
        space: &Space,
    ) -> Result<(Option<openseat_types::settings::SpaceSettings>, bool)> {
        Ok(match space.active_version_id {
            Some(id) => match self.inner.store.version(id).await? {
                Some(version) if version.not_understood.is_some() => (None, true),
                Some(version) => (Some(version.plan.defaults().clone()), false),
                None => (None, false),
            },
            None => (None, false),
        })
    }

    /// Outputs and run records of a space beyond what its settings keep. The
    /// runs of a service are its migrations.
    async fn prune_job_of(&self, space: &Space, now: Millis) -> Result<u64> {
        let (defaults, unread) = self.defaults_of_active(space).await?;
        // The defaults of a plan this release cannot read are not
        // guessed: the space keeps everything until it is read again.
        if unread && space.settings.retention == Default::default() {
            return Ok(0);
        }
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

    /// Deletes the versions of a space beyond its `versions_kept` newest.
    /// The active version is never deleted, however old. Returns how many
    /// were deleted.
    pub(crate) async fn prune_versions(&self, space: SpaceId) -> Result<u64> {
        let inner = &self.inner;
        let space = self.space(space).await?;
        if self.runs_here(&space).is_err() {
            return Ok(0);
        }
        let Some(kept) = self.versions_kept(&space).await? else {
            return Ok(0);
        };
        // One whose migration has not succeeded takes the place of none, and
        // goes once no deployment of the space can still need it (EL5). The
        // deployments are read after the versions: that of a version read
        // here is among them until it is over.
        let mut left = Vec::new();
        let mut versions = Vec::new();
        for version in inner.store.list_versions(space.id).await? {
            if self.has_migrated(&version).await? {
                versions.push(version);
            } else {
                left.push(version);
            }
        }
        if !left.is_empty() && self.deploys_now(space.id).await? {
            left.clear();
        }
        let mut deleted = 0;
        for version in versions.into_iter().skip(kept).chain(left) {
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
    ///
    /// The bundles of a space this release does not run stay, records and
    /// files: the store would delete a record it is asked for.
    async fn prune_bundles(&self, space: SpaceId, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        if self.left_to_newer(space).await? {
            return Ok(0);
        }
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
        if self.runs_here(&space).is_err() {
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
        let deleted = self
            .delete_space_held(space, None, Box::new(gate), Some(holding), None, Vec::new())
            .await?;
        if let Some(message) = deleted.message {
            tracing::warn!("{message}");
        }
        Ok(true)
    }

    /// Deletes the environments that no version refers to and that have
    /// not been used for `retention.env_unused`.
    async fn prune_environments(&self, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        let cutoff = now.saturating_sub(millis(inner.config.retention.env_unused));
        let mut removed = 0;
        for environment in inner.store.list_environments_unused_since(cutoff).await? {
            // A kind a newer release wrote: kept whatever its age (the store
            // does not offer it here either).
            if !environment.kind.is_known() {
                continue;
            }
            // The private environment of a space this release does not run
            // is left to the newer one.
            if let Some(space) = environment.private_space_id
                && self.passes_over(space).await
            {
                continue;
            }
            // An environment recorded on no backend (a row of an upgraded
            // installation) has a directory that nothing names: removing
            // nothing and deleting the row would leave it on disk for good.
            // The row is kept until a backend is recorded for it. Said once
            // for each environment, and not at every clean-up.
            if environment.backend.is_none() {
                if locked(&inner.unplaced_said).insert(environment.id) {
                    tracing::warn!(
                        environment = %environment.key,
                        "not removed: no backend is recorded for it, so its directory cannot be \
                         removed; it is kept until one is"
                    );
                }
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
            let tree = self.tree_of(&environment).await?;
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
                .remove_environment(&tree, Some(still_unused))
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

    /// Removes the old trees (stage 5, C97): what a rebuild replaced, once
    /// nothing holds it (C73), by the holder of the lease `retention`.
    /// One that cannot be removed now stays and is tried at the next
    /// clean-up.
    ///
    /// What runs from a tree holds it, in every mode (C145): the store
    /// names the entries of members that live and the runs, and a Hub that
    /// keeps no entries (SQLite) asks this node's own instances here. An
    /// instance holds every old tree of the environment of its version for
    /// as long as it lives, since the tree it runs from is not told.
    async fn prune_old_trees(&self, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        let cutoff = now.saturating_sub(millis(OLD_TREE_GRACE));
        let mut removed = 0;
        for old in inner.store.removable_old_trees(cutoff).await? {
            if self.trees_held_here().await?.holds(&old) {
                continue;
            }
            let environment = match inner.store.environment(old.environment_id).await {
                Ok(environment) => environment,
                Err(e) => {
                    tracing::warn!(tree = %old.name, "not removed: its environment cannot be read: {e}");
                    continue;
                }
            };
            if let Some(space) = environment.and_then(|row| row.private_space_id)
                && self.passes_over(space).await
            {
                continue;
            }
            // Asked again under the lock of the key, right before the
            // removal: a spec given between the first look and the removal
            // that names the tree stops it (C147(2)).
            let taken = Arc::new(AtomicBool::new(false));
            let check = {
                let (deployer, old, taken) = (self.clone(), old.clone(), Arc::clone(&taken));
                ReplaceCheck::new(move || {
                    let (deployer, old, taken) =
                        (deployer.clone(), old.clone(), Arc::clone(&taken));
                    Box::pin(async move {
                        if deployer.trees_held_here().await?.holds(&old) {
                            taken.store(true, Ordering::SeqCst);
                            return Err(Error::new(
                                ErrorCode::ConflictRevision,
                                "a spec or an instance holds the old tree",
                            ));
                        }
                        Ok(())
                    })
                })
            };
            if let Err(e) = inner
                .backends
                .remove_environment(&old.name, Some(check))
                .await
            {
                if !taken.load(Ordering::SeqCst) {
                    tracing::warn!(tree = %old.name, code = %e.code, "not removed: {}", e.message);
                }
                continue;
            }
            inner.store.forget_old_tree(&old.name).await?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Gives the spec anew to each space of this node, other than
    /// `except`, whose spec names another tree than the one its
    /// environment serves: the tree that is proved (C149). Called, in a
    /// task of its own, when a deployment has proved a new tree. A space
    /// with a deployment or a change of its own under way is left alone
    /// ([`Deployer::give_spec`]); the clean-up finds it again.
    pub(crate) async fn respec_users_after(
        &self,
        version: openseat_types::id::VersionId,
        except: SpaceId,
    ) {
        let environment = match self.inner.store.version(version).await {
            Ok(Some(version)) => version.environment_id,
            _ => None,
        };
        let Some(environment) = environment else {
            return;
        };
        for space in self.spaces_off_served_tree(Some(environment)).await {
            if space != except {
                let _ = self.give_spec(space).await;
            }
        }
    }

    /// The spaces of this node whose spec names another tree than the one
    /// served by its environment (the proved tree, else the current one):
    /// of `environment`, or of any. What is stale is derived from the
    /// store each time; a space whose rows cannot be read now is left out
    /// of this answer and is looked at again by the next pass, and nothing
    /// is remembered between passes.
    async fn spaces_off_served_tree(
        &self,
        environment: Option<openseat_types::id::EnvironmentId>,
    ) -> Vec<SpaceId> {
        let inner = &self.inner;
        let mut stale = Vec::new();
        for space in inner.dispatcher.spaces() {
            let Some(status) = inner.dispatcher.status(space) else {
                continue;
            };
            let (Some(version), Some(named)) = (status.version_id, status.environment_tree) else {
                continue;
            };
            let Ok(Some(version)) = inner.store.version(version).await else {
                continue;
            };
            let Some(id) = version.environment_id else {
                continue;
            };
            if environment.is_some_and(|wanted| wanted != id) {
                continue;
            }
            let Ok(Some(row)) = inner.store.environment(id).await else {
                continue;
            };
            if self
                .served_tree_of(&row)
                .await
                .is_ok_and(|served| served != named)
            {
                stale.push(space);
            }
        }
        stale
    }

    /// Gives the dispatcher the spec the database says the space should
    /// run, built anew, unless something else is deciding what the space
    /// runs (C149(4)): a deployment or a change of the space is under way,
    /// or a giving of this node is in flight. Returns `false` when it was
    /// left alone for that reason, and an error when that could not be
    /// told, with nothing given. The check and the giving are not split: a
    /// change and a deployment's start hold the space's gate, which is
    /// taken here until the spec is handed over, and a deployment is
    /// counted from its row until it ends.
    pub(crate) async fn give_spec(&self, space: SpaceId) -> Result<bool> {
        match self.hand_spec(space).await? {
            Handing::Busy => Ok(false),
            Handing::Nothing => Ok(true),
            Handing::Given(given) => {
                // The mark stays until the giving has ended; a pass that
                // comes sooner finds the space busy and does not supersede
                // it.
                tokio::spawn(async move {
                    let _ = given.handle.wait().await;
                    drop(given.marked);
                });
                Ok(true)
            }
        }
    }

    /// [`Deployer::give_spec`], whose caller waits for the end of the
    /// change. The space's gate is let go when this returns.
    pub(crate) async fn hand_spec(&self, space: SpaceId) -> Result<Handing> {
        let inner = &self.inner;
        if !locked(&inner.giving).insert(space) {
            return Ok(Handing::Busy);
        }
        let marked = Marked {
            set: Arc::clone(&inner.giving),
            space,
        };
        let gate = self.gate(space);
        let Ok(held) = gate.try_lock_owned() else {
            return Ok(Handing::Busy);
        };
        // Only what this node drives keeps the space from being given its
        // spec: a deployment on another node does not (C150(4)). A space
        // below its minimum after a node was lost gets its place during a
        // deployment elsewhere.
        let me = self.node_id();
        let busy = inner
            .store
            .list_unfinished_deployments()
            .await?
            .iter()
            .any(|row| row.space_id == space && row.node_id == me);
        if busy {
            return Ok(Handing::Busy);
        }
        if let Err(elsewhere) = self.space_to_run(space).await {
            if elsewhere.code == ErrorCode::NodeSpaceElsewhere {
                self.let_go_of(space).await;
            }
            return Err(elsewhere);
        }
        let Some(spec) = self.wanted_spec(space).await? else {
            return Ok(Handing::Nothing);
        };
        let startup = spec.settings.startup_timeout.as_std();
        // After a move out of a galaxy nothing goes on with the galaxy's
        // volumes, not even the instance of a user with an open session.
        let left = self.has_volumes_here(space)
            && !matches!(
                self.space(space).await?.owner,
                openseat_store::model::Owner::Galaxy(_)
            );
        let gate = if left || self.users_have_other_volumes(space, &spec).await? {
            openseat_dispatch::Gate::Force
        } else {
            openseat_dispatch::Gate::ReadyFirst
        };
        let handle = inner.dispatcher.set_spec(space, spec, gate);
        drop(held);
        Ok(Handing::Given(Given {
            handle,
            startup,
            marked,
        }))
    }

    /// Gives the spec anew to each space of this node whose spec names
    /// another tree than the one its environment serves (C149(5)): by the
    /// clean-up, on every node (it needs no lease).
    pub(crate) async fn give_stale_specs(&self) {
        for space in self.spaces_off_served_tree(None).await {
            let _ = self.give_spec(space).await;
        }
    }

    /// The trees this node holds, and the environments of the instances
    /// whose tree is not known. A tree is held by every spec the
    /// dispatcher has that names it and by every instance that lives and
    /// runs from it, in every mode (C147(2)); an adopted instance of a
    /// spec the space no longer wants names none, so it holds every old
    /// tree of its version's environment.
    async fn trees_held_here(&self) -> Result<Held> {
        let inner = &self.inner;
        let mut held = Held::default();
        let mut unknown = std::collections::HashSet::new();
        for space in inner.dispatcher.spaces() {
            let Some(status) = inner.dispatcher.status(space) else {
                continue;
            };
            held.trees.extend(status.environment_tree);
            for instance in status.instances {
                if instance.state.is_terminal() {
                    continue;
                }
                match instance.environment_tree {
                    Some(tree) => {
                        held.trees.insert(tree);
                    }
                    None => {
                        unknown.insert(instance.version_id);
                    }
                }
            }
        }
        for version in unknown {
            if let Some(environment) = inner
                .store
                .version(version)
                .await?
                .and_then(|version| version.environment_id)
            {
                held.environments.insert(environment);
            }
        }
        Ok(held)
    }

    /// Removes the tree of a claim that this start let go (C97, C145): the
    /// member that made it has ended, so nothing builds it, and no row
    /// records it. Called by the start for the claims of the members whose
    /// work it takes. The only removal of a tree outside the builder, the
    /// remains and this pass is here (C145).
    pub(crate) async fn discard_released_tree(&self, tree: &str) {
        if let Err(e) = self.inner.backends.remove_environment(tree, None).await {
            tracing::warn!(tree = %tree, code = %e.code, "not removed: {}", e.message);
        }
    }

    /// [`Deployer::discard_released_tree`] on the backend `backend`, for a
    /// tree whose row is gone: what a build made for a space that was
    /// deleted meanwhile (C131(1)).
    pub(crate) async fn discard_tree_on(&self, backend: &str, tree: &str) {
        let removed = self
            .inner
            .backends
            .remove_environment_on(Some(backend), tree, None)
            .await;
        if let Err(e) = removed {
            tracing::warn!(tree = %tree, code = %e.code, "not removed: {}", e.message);
        }
    }

    /// Removes the trees under the environments' directory that no row
    /// records, no claim is making and no old-tree row names, and that are
    /// a day old: what a crash left (stage 5, C97). Only names of the form
    /// `<key>.<claim>` are looked at; the directories of resolutions and of
    /// environments before claims are none of this pass's.
    async fn sweep_unrecorded_trees(&self, now: Millis) -> Result<u64> {
        let inner = &self.inner;
        let recorded: std::collections::HashSet<String> =
            inner.store.recorded_trees().await?.into_iter().collect();
        let dir = inner.layout.environment("x");
        let Some(dir) = dir.parent().map(std::path::Path::to_path_buf) else {
            return Ok(0);
        };
        // One guarded call, awaited: a directory that does not answer
        // fails the pass within the limit and holds no thread of the
        // runtime (C123(3), C128(2)).
        let listed =
            openseat_types::shared::files::call(move || -> std::io::Result<Vec<String>> {
                let entries = match std::fs::read_dir(&dir) {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                    Err(e) => return Err(e),
                };
                Ok(entries
                    .filter_map(|e| e.ok())
                    .filter_map(|e| {
                        let name = e.file_name().into_string().ok()?;
                        // A tree, or the note of a build beside it.
                        let name = name.strip_prefix(".building-").unwrap_or(&name).to_owned();
                        let (_, claim) = openseat_types::paths::parse_tree_name(&name)?;
                        claim?;
                        let made = e
                            .metadata()
                            .ok()?
                            .modified()
                            .ok()?
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .ok()?;
                        // By the pass's own clock, as the old trees' time is.
                        (millis(made) + millis(OLD_TREE_GRACE) <= now).then_some(name)
                    })
                    .collect())
            })
            .await
            .map_err(|e| crate::util::internal(format!("the environments' directory: {e}")))?;
        let mut removed = 0;
        let listed: std::collections::BTreeSet<String> = listed.into_iter().collect();
        for name in listed.into_iter().filter(|n| !recorded.contains(n)) {
            match inner.backends.remove_environment(&name, None).await {
                Ok(()) => removed += 1,
                Err(e) => {
                    tracing::warn!(tree = %name, code = %e.code, "not removed: {}", e.message)
                }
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
    ///
    /// For tests: while the guard is held, a clean-up waits between its
    /// parts on the database's own tables and its parts on the spaces.
    #[doc(hidden)]
    pub async fn hold_retention(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.retention_gate.lock().await
    }

    /// Only the holder of the lease `retention` cleans the database and
    /// the data directory, and its writes are made under the lease
    /// (stage 5, C5). The lease is renewed beside the clean-up, which
    /// stops between two parts once a renewal fails (C118(9)). What one
    /// process keeps in its own memory is forgotten whether it holds the
    /// lease or not.
    pub async fn run_once(&self, now: Millis) -> RetentionReport {
        let inner = &self.inner;
        let mut report = RetentionReport::default();
        // On every node, with no lease: the spaces on a tree that is not
        // the one their environment serves.
        self.give_stale_specs().await;
        inner.bundles.forget_uploads_before(
            now.saturating_sub(millis(inner.config.retention.unused_bundle)),
        );
        // A node that drains holds no lease (stage 5, piece 5.2e1).
        if self.is_draining() {
            return report;
        }
        let holder = openseat_store::model::NodeId(self.node_id());
        let sent = clock_ms();
        let lease = match inner.store.hold_lease(LEASE, &holder, LEASE_TTL).await {
            Ok(openseat_store::model::Leased::Held(lease)) => lease,
            Ok(_) => return report,
            Err(e) => {
                report.errors.push(format!("the lease `{LEASE}`: {e}"));
                return report;
            }
        };
        report.lease_held = true;
        let renewed = Renewed::start(Arc::clone(&inner.store), LEASE, lease.clone(), sent);
        openseat_store::under_lease(&lease, self.clean_up(now, &renewed, &mut report)).await;
        drop(renewed);
        if let Err(e) = inner.store.drop_lease(&lease).await {
            tracing::debug!("the lease `{LEASE}` was not given up: {e}");
        }
        report
    }

    /// The parts of [`Deployer::run_once`] under its lease, each only
    /// while `renewed` says the lease is held.
    async fn clean_up(&self, now: Millis, renewed: &Renewed, report: &mut RetentionReport) {
        let inner = &self.inner;
        let store = &inner.store;
        macro_rules! part {
            ($field:ident, $what:literal, $work:expr) => {
                if renewed.alive() {
                    match $work {
                        Ok(n) => report.$field += n,
                        Err(e) => report.errors.push(format!("{}: {}", $what, Error::from(e))),
                    }
                } else {
                    report.stopped = true;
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

        // Where a test keeps the clean-up between two parts.
        drop(inner.retention_gate.lock().await);
        if !renewed.alive() {
            report.stopped = true;
            return;
        }
        match store.list_spaces().await {
            Ok(spaces) => {
                for space in spaces {
                    // Nothing of a space this release does not run is
                    // removed; each part asks again on its own.
                    if self.runs_here(&space).is_err() {
                        continue;
                    }
                    part!(versions, "versions", self.prune_versions(space.id).await);
                    part!(bundles, "bundles", self.prune_bundles(space.id, now).await);
                    part!(
                        outputs,
                        "runs and outputs",
                        self.prune_job_of(&space, now).await
                    );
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
        if !renewed.alive() {
            report.stopped = true;
            return;
        }
        let (typeless, errors) = self.prune_typeless_spaces(now).await;
        report.typeless_spaces += typeless;
        report.errors.extend(errors);
        part!(
            environments,
            "environments",
            self.prune_environments(now).await
        );
        part!(old_trees, "old trees", self.prune_old_trees(now).await);
        part!(
            unrecorded_trees,
            "unrecorded trees",
            self.sweep_unrecorded_trees(now).await
        );
        part!(
            cargo_cache,
            "the cache of Rust builds",
            self.clean_cargo_cache(now).await
        );
        if !renewed.alive() {
            report.stopped = true;
            return;
        }
        match self.remains_pass().await {
            Ok(pass) => {
                report.remains += pass.removed;
                report.errors.extend(pass.errors);
            }
            Err(e) => report.errors.push(format!("rows of remains: {e}")),
        }

        if !renewed.alive() {
            report.stopped = true;
            return;
        }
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
    }

    /// Deletes a space (C126, C131). It refuses first, and a deletion that
    /// refuses has changed nothing: it waits for a move's deployment that
    /// holds the space, for the move's step and for the space's gate, and
    /// reads everything it needs. Only then does it end the space's runs
    /// and cancel its deployments, waiting for them as long as its caller
    /// does: it cannot delete beneath them. Then one store step deletes the
    /// space's rows, writes `space.deleted` and writes a row of remains for
    /// each thing still to be removed: the space's data on each backend that
    /// may hold some, and, made by the store from the rows it deletes, each
    /// private environment and the Hub's own files of the space with its
    /// logs. When that step fails, the runs and deployments stay ended, and
    /// the answer says so (C131(6)). After it, each thing is removed by
    /// itself for ten seconds in all, and its row deleted once it is gone;
    /// what is not gone by then is said in the answer, and the start and
    /// the housekeeping try it again (C131(7)). Events are kept.
    ///
    /// A space that does not exist is not found, as any unknown space. One
    /// this release does not run is refused before anything of it ends.
    ///
    /// Nor does it delete a space that gets another owner meanwhile, which
    /// the actor may have no right to delete: `conflict.revision`.
    pub async fn delete_space(&self, space_id: SpaceId, actor: Option<UserId>) -> Result<Deleted> {
        let space = self.space(space_id).await?;
        self.delete_space_as_read(space, actor).await
    }

    /// [`Deployer::delete_space`] of the space as the caller read it when it
    /// checked the actor's rights.
    pub async fn delete_space_as_read(
        &self,
        read: Space,
        actor: Option<UserId>,
    ) -> Result<Deleted> {
        let inner = &self.inner;
        let space_id = read.id;
        let space = self.space_to_run(space_id).await?;
        same_owner(&read, &space)?;
        // A move's deployment that holds the space's gate ends by itself;
        // one that does not hold it yet is kept from it by the deletion,
        // which takes the gate. Nothing is cancelled yet (C126(8)).
        let moves: Vec<_> = locked(&inner.running)
            .values()
            .filter(|running| running.space == space_id && running.moving)
            .map(|running| running.done.clone())
            .collect();
        let mut own_gate = None;
        for mut done in moves {
            if own_gate.is_some() {
                break;
            }
            let gate = self.gate(space_id);
            let ended = async move {
                let _ = done.wait_for(|done| *done).await;
            };
            tokio::select! {
                () = ended => {}
                guard = gate.lock_owned() => own_gate = Some(guard),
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
            }
        }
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
        // The move's two backends, as this process or the store knows them
        // (C126(2)): stored or held, whatever its phase, also while it
        // builds.
        let mut ends = Vec::new();
        if let Some((from, to)) = held_move.as_ref().and_then(|m| m.ends.clone()) {
            ends.extend([from, to]);
        }
        if let Some(moving) = self.move_of(space_id) {
            ends.extend([moving.from, moving.to]);
        }
        if let Some((_, (from, to))) = self.stored_move(space_id).await? {
            ends.extend([from, to]);
        }
        self.delete_space_held(space, actor, gate, None, held_move, ends)
            .await
    }

    /// For tests of C131(5): the next store step of a deletion that goes
    /// through is answered as if the answer of its commit was lost, as
    /// Postgres answers when the connection breaks during the commit.
    #[doc(hidden)]
    pub fn lose_the_next_deletion_answer(&self) {
        self.inner
            .moves
            .lose_deletion_answer
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The rest of [`Deployer::delete_space`], under the space's gate, with
    /// the move's step when it has one (`held_move`) and the backends of a
    /// move of it (`ends`). `holding`, when given, is let go at the end.
    async fn delete_space_held(
        &self,
        space: Space,
        actor: Option<UserId>,
        gate: Box<dyn Send>,
        holding: Option<tokio::sync::MutexGuard<'_, ()>>,
        held_move: Option<crate::moving::ForDeletion>,
        ends: Vec<String>,
    ) -> Result<Deleted> {
        let inner = &self.inner;
        let space_id = space.id;
        let name = space.name.to_string();

        // Everything is read before anything changes: a read that fails
        // refuses the deletion, and the space stays whole (C126(8)).
        //
        // A backend that is not configured refuses the deletion (C53): its
        // directories could not be removed.
        let recorded = inner.backends.recorded_space(space_id).await?;
        // A space recorded on no backend has no data directory anywhere
        // (C53): a first deployment records the backend before it prepares
        // anything (C54). A space that has versions recorded on no backend
        // was deployed before backends were recorded: a row of an upgraded
        // installation that is not assigned yet (C60). Its directory is on
        // a backend nothing names, so the deletion is refused until the
        // space is assigned: the data is neither left behind with no record
        // nor removed on a guessed backend.
        if recorded.is_none()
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
        // Its private environments: each must be on a configured backend.
        // Their rows of remains are made by the store from the rows it
        // deletes (C131(1)).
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
                }
            }
        }
        // The backends an earlier row of remains of the space names: a move
        // that could not remove what it left there (C126(6)).
        let earlier = inner.store.remains_of(space_id).await?;
        // Read again, now that the deletion has waited for the gate and
        // read all it needs: of a space given away meanwhile nothing is
        // ended, since the runs may be a newer node's. Nor of one that has
        // moved to another owner, whom nobody asked.
        if let Some(now) = inner.store.space(space_id).await? {
            self.runs_here(&now)?;
            same_owner(&space, &now)?;
        }

        // The last check that can refuse is behind: its runs end, and its
        // deployments are cancelled and waited for, as long as the caller
        // waits (C126(8)). A move's deployment that the deletion kept from
        // the gate ends here too. When the store step below fails, these
        // stay ended, and the answer says so (C131(6)).
        let runs = self.end_runs_of(space_id).await?;
        let running: Vec<_> = locked(&inner.running)
            .iter()
            .filter(|(_, running)| running.space == space_id)
            .map(|(id, running)| {
                let _ = running.cancel.send(true);
                (*id, running.done.clone())
            })
            .collect();
        let cancelled: Vec<DeploymentId> = running.iter().map(|(id, _)| *id).collect();
        for (_, mut done) in running {
            let _ = done.wait_for(|done| *done).await;
        }
        let failed = |e: Error| {
            Error::new(
                e.code,
                format!(
                    "space `{}` was not deleted: {}. Before the deletion failed, it had ended \
                     {runs} run(s) of the space and cancelled {} deployment(s) of it; these stay \
                     ended. Nothing else of the space changed. Delete the space again",
                    space.name,
                    e.message,
                    cancelled.len()
                ),
            )
        };

        // One store step (C126(2)): the rows go, the event is written, and
        // a row of remains is written for each thing still to be removed.
        let now = self.now();
        let mut data_on: Vec<String> = Vec::new();
        for backend in recorded.into_iter().chain(ends).chain(
            earlier
                .iter()
                .filter(|r| r.kind == RemainKind::Data)
                .filter_map(|r| r.backend.clone()),
        ) {
            if !data_on.contains(&backend) {
                data_on.push(backend);
            }
        }
        let rows: Vec<Remain> = data_on
            .iter()
            .map(|backend| Remain::new(space_id, &name, Some(backend), RemainKind::Data, None, now))
            .collect();
        let mut event = Event::new("space.deleted", now)
            .space(space_id)
            .detail(json!({ "name": name, "data_on": data_on }));
        if let Some(actor) = actor {
            event = event.actor(actor, None);
        }
        let mut revision = space.revision;
        let mut tries = 0;
        loop {
            let answer = inner
                .store
                .delete_space_leaving(space_id, revision, &rows, &event)
                .await;
            let answer = match answer {
                Ok(true)
                    if inner
                        .moves
                        .lose_deletion_answer
                        .swap(false, std::sync::atomic::Ordering::SeqCst) =>
                {
                    Err(StoreError::Unavailable(
                        "outcome unknown: the answer of the commit was lost".to_owned(),
                    ))
                }
                answer => answer,
            };
            match answer {
                // Gone: the transaction's own answer (C126(2)).
                Ok(true) => break,
                Ok(false) => {
                    return Err(Error::new(
                        ErrorCode::RequestNotFound,
                        format!("there is no space `{space_id}`; it may have been deleted"),
                    ));
                }
                Err(StoreError::Conflict) if tries < 8 => {
                    tries += 1;
                    revision = match inner.store.space(space_id).await {
                        Ok(Some(now)) => {
                            same_owner(&space, &now).map_err(failed)?;
                            now.revision
                        }
                        Ok(None) => {
                            return Err(Error::new(
                                ErrorCode::RequestNotFound,
                                format!("there is no space `{space_id}`; it may have been deleted"),
                            ));
                        }
                        Err(e) => return Err(failed(e.into())),
                    };
                }
                // The outcome may be unknown: whether the space is there
                // is read again, and that answer decides (C131(5)). The
                // rows of remains were in the same step.
                Err(e) => match inner.store.space(space_id).await {
                    Ok(None) => {
                        tracing::warn!(space = %name, "the deletion's store step answered `{e}`, and the space is gone: it went through");
                        break;
                    }
                    Ok(Some(_)) | Err(_) => return Err(failed(e.into())),
                },
            }
        }
        // Written with the rows; given to the event writer too, which keeps
        // it once.
        inner.events.record(event);
        // No build of it runs any more, and nothing asks for these again.
        self.remove_slots_of(space_id).await;

        // The space is gone for every user and for the dispatcher; the Hub
        // owes the removal. Its outputs are served no more.
        inner.dispatcher.remove_space(space_id).await;
        inner.jobs.index.forget(space_id);
        // The move's tries end; its step stays the deletion's while it
        // removes, so that no try of the move runs meanwhile.
        self.end_move_for_deletion(space_id);
        let rows = match inner.store.remains_of(space_id).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(space = %name, "the rows of remains of the deleted space could not be read: {e}; the housekeeping removes what they name");
                rows
            }
        };
        // Ten seconds in all (C131(7)); the rest is the housekeeping's.
        let until = self.now().saturating_add(millis(crate::remains::INLINE));
        let pass = self.work_on_remains(&rows, true, Some(until)).await;
        drop(held_move);
        drop(holding);
        drop(gate);
        self.forget_gate(space_id);
        let waiting = pass.waiting.len();
        let message = (waiting > 0).then(|| crate::remains::waiting_message(&name, &pass.waiting));
        let owner_message =
            (waiting > 0).then(|| crate::remains::owner_message(&name, &pass.waiting));
        Ok(Deleted {
            waiting,
            message,
            owner_message,
        })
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

/// What became of a try to give a space its spec.
pub(crate) enum Handing {
    /// Something else is deciding what the space runs.
    Busy,
    /// The space is to run nothing.
    Nothing,
    Given(Given),
}

/// A spec that was handed over. The space counts as being given one until
/// this is dropped.
pub(crate) struct Given {
    pub handle: openseat_dispatch::ChangeHandle,
    /// How long an instance of the spec may take to start.
    pub startup: std::time::Duration,
    marked: Marked,
}

/// Takes a space out of the set of givings in flight when dropped.
struct Marked {
    set: Arc<Mutex<HashSet<SpaceId>>>,
    space: SpaceId,
}

impl Drop for Marked {
    fn drop(&mut self) {
        locked(&self.set).remove(&self.space);
    }
}
