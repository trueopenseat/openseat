//! What an activation does for variants (stage 3d, piece 3d.2-A2): one
//! refresh run of each, the cancelling of earlier versions' refresh runs,
//! and what is kept of a variant that leaves the settings, for seven days.

use crate::Deployer;
use crate::util::{internal, remove_tree};
use openseat_store::model::{Activated, Millis, Output, PurgedVariant, Run, Space, Version};
use openseat_store::repo::{Store, StoreResult};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::{ErrorCode, Result};
use openseat_types::id::{OutputId, RunId, SpaceId, UserId};
use openseat_types::params::ParamDecls;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

/// Why what was kept of a variant was deleted, as `variants.purged` says.
#[derive(Clone, Copy)]
enum Purge {
    /// Seven days after it left the settings.
    Expired,
    /// It came back with other complete values (C30).
    OtherValues,
    /// The space had more removed variants than it keeps.
    TooMany,
}

impl Purge {
    fn as_str(self) -> &'static str {
        match self {
            Purge::Expired => "seven_days",
            Purge::OtherValues => "other_values",
            Purge::TooMany => "too_many",
        }
    }
}

/// Whether the values stored with a run of a variant are those the
/// variant has now in `space`'s settings, with the declarations `decls` of
/// the run's version. Both are read by their structure only, so that a
/// rule added since changes nothing. A run of the default rendering holds
/// always; a run of a variant that is no longer in the settings never.
///
/// A run whose values do not hold gets no owner's token (C10, C27): the
/// settings the owner approved are not those it renders.
///
/// C8 fills the present values with the defaults of the space's active
/// version; this uses the run's version. They differ only for a run of a
/// version that is not the active one, and such a run is refused both
/// ways: its output never publishes, and the state it is given names its
/// own version, which is not the state the owner approved. So the run's
/// version is enough, and spares the callers a read.
pub fn variant_values_hold(space: &Space, decls: &ParamDecls, run: &Run) -> bool {
    if run.variant.is_empty() {
        return true;
    }
    let Some(variant) = space
        .settings
        .variants
        .iter()
        .find(|(name, _)| name.as_str() == run.variant)
        .map(|(_, variant)| variant)
    else {
        return false;
    };
    let Some(stored) = &run.params else {
        return false;
    };
    match (decls.stored(&variant.given()), decls.stored(stored)) {
        (Ok(present), Ok(used)) => present == used,
        _ => false,
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// One refresh run of each variant of `space`'s settings, of `version`,
    /// with the variant's complete values and no requester (C18). A
    /// variant whose values do not fit the version, which a deployment
    /// refuses before, gets none.
    pub(crate) fn refresh_runs(&self, space: &Space, version: &Version) -> Vec<Run> {
        let Some(job) = version.plan.job() else {
            return Vec::new();
        };
        // Only a type whose runs publish has variants to render.
        if job.outputs.is_none() {
            return Vec::new();
        }
        let mut runs = Vec::new();
        for (name, variant) in &space.settings.variants {
            let Ok(values) = version.params.stored(&variant.given()) else {
                continue;
            };
            let serde_json::Value::Object(values) = values.to_json_value() else {
                continue;
            };
            let mut run = self.new_run(space, version, RunTrigger::Refresh, None);
            run.params = Some(values);
            run.variant = name.to_string();
            runs.push(run);
        }
        runs
    }

    /// Makes `version` the active version of the job-kind `space`, as
    /// written there, and its output current, with the variants' refresh
    /// runs, in one update (C18, C31, C30). The caller then calls
    /// [`Self::after_activation`].
    pub(crate) async fn activate_job(
        &self,
        space: &Space,
        output: Option<OutputId>,
        version: &Version,
    ) -> StoreResult<Activated> {
        let refresh = self.refresh_runs(space, version);
        self.activate_job_with(space, output, &refresh).await
    }

    /// As [`Self::activate_job`], with the refresh runs `refresh` made by
    /// [`Self::refresh_runs`]: the caller keeps them, to find them again
    /// when the answer is lost (C56(7)).
    pub(crate) async fn activate_job_with(
        &self,
        space: &Space,
        output: Option<OutputId>,
        refresh: &[Run],
    ) -> StoreResult<Activated> {
        self.inner
            .store
            .activate_job_version_with(space, output, refresh)
            .await
    }

    /// What an activation of the job-kind `space` to `version` did, when
    /// its answer was lost and it was found by reading again (C56(7)),
    /// rebuilt from what is stored, so that [`Self::after_activation`]
    /// runs as after an answer: the refresh runs `sent` that are stored,
    /// the refresh runs of other versions this process waits for that are
    /// cancelled now, and the outputs of `outputs_before` that are gone, by
    /// variant: one that is in the settings came back with other values,
    /// one that is not was beyond those a space keeps.
    pub(crate) async fn activation_found(
        &self,
        space: Space,
        version: openseat_types::id::VersionId,
        sent: &[Run],
        outputs_before: Option<Vec<Output>>,
    ) -> Activated {
        let store = &self.inner.store;
        let mut refresh = Vec::new();
        for run in sent {
            if let Ok(Some(stored)) = store.run(run.id).await {
                refresh.push(stored);
            }
        }
        let tracked: Vec<RunId> = crate::locked(&self.inner.jobs.done)
            .keys()
            .copied()
            .collect();
        let mut cancelled = Vec::new();
        for id in tracked {
            if let Ok(Some(run)) = store.run(id).await
                && run.space_id == space.id
                && run.trigger == RunTrigger::Refresh
                && run.state == RunState::Cancelled
                && run.version_id != version
            {
                cancelled.push(id);
            }
        }
        let mut purged = Vec::new();
        let mut too_many = Vec::new();
        if let Some(before) = outputs_before
            && let Ok(now) = store.list_outputs(space.id).await
        {
            let kept: HashSet<OutputId> = now.iter().map(|output| output.id).collect();
            let mut gone: BTreeMap<String, Vec<OutputId>> = BTreeMap::new();
            for output in before {
                if !output.variant.is_empty() && !kept.contains(&output.id) {
                    gone.entry(output.variant).or_default().push(output.id);
                }
            }
            for (variant, outputs) in gone {
                let back = space
                    .settings
                    .variants
                    .keys()
                    .any(|name| name.as_str() == variant);
                let left = PurgedVariant {
                    space_id: space.id,
                    variant,
                    outputs,
                };
                if back {
                    purged.push(left);
                } else {
                    too_many.push(left);
                }
            }
        }
        Activated {
            space,
            refresh,
            cancelled,
            gone: Vec::new(),
            returned: Vec::new(),
            purged,
            too_many,
        }
    }

    /// What follows an activation's update: the refresh runs are known to
    /// the runner and woken, the cancelled ones are over, and what was
    /// deleted of a variant that came back with other values, or of one
    /// beyond the removed variants a space keeps, is removed.
    /// `detail` names the deployment or the change. Events carry names,
    /// never values.
    pub(crate) async fn after_activation(
        &self,
        activated: &Activated,
        actor: Option<UserId>,
        detail: &serde_json::Value,
    ) {
        let space = activated.space.id;
        for id in &activated.cancelled {
            self.event(
                "run.cancelled",
                space,
                None,
                Some(ErrorCode::RunCancelled),
                json!({ "run": id.to_string(), "trigger": RunTrigger::Refresh.as_str() }),
            );
            self.run_done(*id);
        }
        for run in &activated.refresh {
            let _ = self.track(run.id);
            self.event(
                "run.queued",
                space,
                None,
                None,
                json!({
                    "run": run.id.to_string(),
                    "version": run.version_number,
                    "trigger": RunTrigger::Refresh.as_str(),
                    "variant": run.variant,
                }),
            );
        }
        for purged in &activated.purged {
            self.purged(purged, Purge::OtherValues, actor, Some(detail))
                .await;
        }
        for purged in &activated.too_many {
            self.purged(purged, Purge::TooMany, actor, Some(detail))
                .await;
        }
        if !activated.refresh.is_empty() {
            self.inner.jobs.wake.notify_one();
        }
    }

    /// Removes the files of a purged variant's outputs and records
    /// `variants.purged`. A file that cannot be removed is left for the
    /// space's deletion; the record says so.
    async fn purged(
        &self,
        purged: &PurgedVariant,
        why: Purge,
        actor: Option<UserId>,
        detail: Option<&serde_json::Value>,
    ) {
        let left = self.remove_outputs(purged.space_id, &purged.outputs).await;
        let mut event = json!({
            "variant": purged.variant,
            "cause": why.as_str(),
            "outputs": purged.outputs.len(),
        });
        if left > 0 {
            event["outputs_left"] = json!(left);
        }
        if let Some(detail) = detail.and_then(serde_json::Value::as_object) {
            for (key, value) in detail {
                event[key] = value.clone();
            }
        }
        self.event("variants.purged", purged.space_id, actor, None, event);
    }

    /// Removes output directories whose records are gone. Returns how many
    /// could not be removed.
    async fn remove_outputs(&self, space: SpaceId, outputs: &[OutputId]) -> usize {
        let dirs: Vec<_> = outputs
            .iter()
            .map(|id| self.inner.layout.output(space, *id))
            .collect();
        let removed = tokio::task::spawn_blocking(move || {
            dirs.iter().filter(|dir| remove_tree(dir).is_err()).count()
        })
        .await;
        match removed {
            Ok(left) => {
                if left > 0 {
                    tracing::warn!(%space, left, "outputs of a purged variant were not removed");
                }
                left
            }
            Err(_) => outputs.len(),
        }
    }

    /// Deletes what is kept of each variant that left its settings seven
    /// days ago or more, with its files, and records `variants.purged`
    /// for each. Returns how many variants. Part of the hourly clean-up.
    pub(crate) async fn purge_gone_variants(&self, now: Millis) -> Result<u64> {
        let purged = self.inner.store.purge_gone_variants(now).await?;
        for variant in &purged {
            self.purged(variant, Purge::Expired, None, None).await;
        }
        u64::try_from(purged.len()).map_err(|e| internal(e.to_string()))
    }
}
