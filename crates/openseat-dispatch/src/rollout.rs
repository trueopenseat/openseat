//! Changing what a space runs: start one instance with the new spec, wait
//! until it is ready, then drain the old ones (core specification,
//! section 9, "Changing what is running").

use crate::api::{ChangeFailure, ChangeHandle, Gate, WantedSpec};
use crate::instance::Role;
use crate::space::SpaceCore;
use openseat_types::api::instances::InstanceState;
use openseat_types::error::ErrorCode;
use openseat_types::id::InstanceId;
use openseat_types::settings::Identity;
use std::sync::Arc;
use tokio::sync::oneshot;

/// A change asked of a space.
pub(crate) enum Change {
    Spec(Arc<WantedSpec>, Gate),
    /// The same spec again, on fresh instances: the one the space has,
    /// or the one given, built again from the database where the space's
    /// number may have moved on since (C99).
    Restart(Option<Arc<WantedSpec>>, Gate),
}

pub(crate) enum Phase {
    /// The instance for the change has not been started yet.
    Pending,
    /// Waiting for the instance to become ready.
    Waiting(InstanceId),
    /// The instance failed; its output is being read before it is
    /// stopped.
    Failed(InstanceId, ChangeFailure),
}

/// A change sequence under way.
pub(crate) struct Rollout {
    pub spec: Arc<WantedSpec>,
    /// The space wants `spec` already (a forced change). Otherwise it
    /// does only once the instance is ready.
    pub committed: bool,
    pub phase: Phase,
    /// The change's instance was asked for a second time, after its
    /// first start waited out another start's test of the backend's
    /// sources of liveness (C152(5)).
    pub asked_again: bool,
    pub done: oneshot::Sender<Result<(), ChangeFailure>>,
}

impl SpaceCore {
    /// The `wanted` number of the spec the space is working to (stage 5,
    /// C144(1)): the number of the change under way when there is one,
    /// and else of the spec it runs. A node that is starting a candidate
    /// for the stored number has that number, though its spec in use is
    /// still the old one; whoever compares the stored number with this
    /// one does not ask for the change again, which would replace it.
    pub(crate) fn number_in_hand(&self) -> Option<i64> {
        self.current.as_ref().map(|current| {
            self.rollout
                .as_ref()
                .map_or(current.wanted, |r| r.spec.wanted)
        })
    }

    /// Whether an instance that takes new work exists.
    fn is_running(&self) -> bool {
        self.have() > 0
    }

    /// Makes `spec` what the space wants. Instances of the earlier spec
    /// stop taking new work from this moment.
    fn switch_to(&mut self, spec: Arc<WantedSpec>) {
        if spec.settings.identity != Identity::Start {
            // Nobody waits for an instance of their own any more.
            self.arrivals.clear();
            self.start_failures.clear();
        }
        // What a user's instances did under the earlier spec says nothing
        // about this one.
        self.user_backoff.clear();
        self.name = Some(spec.space_name.clone());
        self.spec_placed(&spec, None);
        self.current = Some(spec);
        // What the last claim said of the holder is of the earlier spec.
        self.held_by = None;
        self.generation += 1;
        self.refused = None;
        self.missing_in_a_row = 0;
        self.end_backoff("spec_changed");
    }

    /// Begins a change. Returns the handle that resolves when it ends.
    pub(crate) fn begin_change(&mut self, change: Change, now: u64) -> ChangeHandle {
        if self.removed {
            return ChangeHandle::done(Err(ChangeFailure::new(
                ErrorCode::SpaceNotDeployed,
                "the space is being removed",
            )));
        }
        let (spec, gate, restart) = match change {
            Change::Spec(spec, gate) => (spec, gate, false),
            Change::Restart(given, gate) => match &self.current {
                Some(spec) => (given.unwrap_or_else(|| Arc::clone(spec)), gate, true),
                None => return ChangeHandle::done(Ok(())),
            },
        };
        self.name = Some(spec.space_name.clone());
        let same = !restart
            && self
                .current
                .as_ref()
                .is_some_and(|c| c.spec_hash == spec.spec_hash && c.version_id == spec.version_id);
        if same {
            // Only dispatch settings can differ. They apply at once and
            // restart nothing.
            if gate == Gate::Force {
                self.stop_users_with_other_volumes(&spec, now);
            }
            // A forced change to this same spec goes on; any other change
            // under way is given up, since the space is asked to stay as
            // it is.
            if !self.rollout.as_ref().is_some_and(|r| r.committed) {
                self.cancel_rollout(
                    ErrorCode::DeployCancelled,
                    "a newer change replaced this one",
                    now,
                );
            }
            // The space's number may have moved on while its spec
            // stayed: the places follow, and nothing restarts (C99).
            let earlier = self.current.as_ref().map(|c| c.wanted);
            self.spec_placed(&spec, earlier);
            self.current = Some(spec);
            return ChangeHandle::done(Ok(()));
        }
        self.cancel_rollout(
            ErrorCode::DeployCancelled,
            "a newer change replaced this one",
            now,
        );
        if spec.settings.identity == Identity::Start {
            return self.change_per_user(spec, gate, now);
        }
        let running = self.is_running();
        match gate {
            Gate::Force => {
                let ids: Vec<_> = self.instances.keys().cloned().collect();
                for id in ids {
                    self.stop(&id, "forced_change", now);
                }
                self.switch_to(spec.clone());
                if !running {
                    return ChangeHandle::done(Ok(()));
                }
                self.pending(spec, true)
            }
            Gate::ReadyFirst if !running => {
                // Nothing is started: the next start uses the new spec.
                self.switch_to(spec);
                ChangeHandle::done(Ok(()))
            }
            Gate::ReadyFirst | Gate::Deploy => {
                // A restart or a deployment is a fresh attempt.
                self.end_backoff("change");
                self.pending(spec, false)
            }
        }
    }

    /// A forced change to the spec the space has: a user's own instance of an
    /// earlier spec goes on for as long as its user's session, and one with
    /// other volumes than the spec's, or volumes that are not known, is
    /// what the change is forced for.
    fn stop_users_with_other_volumes(&mut self, spec: &WantedSpec, now: u64) {
        let wanted = spec.template.volumes();
        let ids: Vec<_> = self
            .instances
            .values()
            .filter(|i| i.user.is_some())
            .filter(|i| {
                i.spec
                    .as_ref()
                    .is_none_or(|s| s.template.volumes() != wanted)
            })
            .map(|i| i.id.clone())
            .collect();
        for id in ids {
            self.stop(&id, "forced_change", now);
        }
    }

    /// A change to a spec with one instance per user. No instance can be
    /// started to try it, since an instance needs its user: the space
    /// wants the new spec at once, and it is first tried when the next
    /// user arrives. A user's instance of the earlier spec is replaced
    /// once that user has no open session, or now if the change is forced.
    fn change_per_user(&mut self, spec: Arc<WantedSpec>, gate: Gate, now: u64) -> ChangeHandle {
        let ids: Vec<_> = self
            .instances
            .values()
            // Instances that serve whoever comes belong to a spec without
            // users. They finish what they have and take nothing new.
            .filter(|i| gate == Gate::Force || i.user.is_none())
            .map(|i| i.id.clone())
            .collect();
        for id in ids {
            if gate == Gate::Force {
                self.stop(&id, "forced_change", now);
            } else {
                self.drain(&id, "spec_changed", now);
            }
        }
        self.switch_to(spec);
        ChangeHandle::done(Ok(()))
    }

    fn pending(&mut self, spec: Arc<WantedSpec>, committed: bool) -> ChangeHandle {
        let (done, handle) = ChangeHandle::pending();
        self.rollout = Some(Rollout {
            spec,
            committed,
            phase: Phase::Pending,
            asked_again: false,
            done,
        });
        handle
    }

    /// Ends a change that is under way as failed, and stops its instance
    /// unless the space already wants that instance's spec.
    pub(crate) fn cancel_rollout(&mut self, code: ErrorCode, message: &str, now: u64) {
        let Some(rollout) = self.rollout.take() else {
            return;
        };
        let instance = match rollout.phase {
            Phase::Waiting(id) => Some(id),
            Phase::Pending | Phase::Failed(..) => None,
        };
        if let Some(id) = &instance {
            if rollout.committed {
                if let Some(found) = self.instances.get_mut(id) {
                    found.role = Role::Normal;
                }
            } else {
                self.stop(id, "change_cancelled", now);
            }
        }
        let mut failure = ChangeFailure::new(code, message);
        failure.instance = instance;
        let _ = rollout.done.send(Err(failure));
    }

    /// Starts the instance of a pending change.
    pub(crate) fn advance_rollout(&mut self, now: u64) {
        let Some(rollout) = &self.rollout else {
            return;
        };
        if !matches!(rollout.phase, Phase::Pending) {
            return;
        }
        let spec = Arc::clone(&rollout.spec);
        // Only the move's own deployment starts an instance of a space a
        // move holds (C57).
        if self.ctx.held_back(self.space, spec.version_id) {
            if let Some(rollout) = self.rollout.take() {
                let _ = rollout.done.send(Err(ChangeFailure::new(
                    ErrorCode::DeployInProgress,
                    "the space is being moved to another backend, and nothing else of it \
                     starts meanwhile; make the change again once the move has ended",
                )));
            }
            return;
        }
        // While the Hub may not work the candidate waits; the rollout
        // goes on once it may (stage 5, C57(3)).
        if !self.ctx.may_start() {
            return;
        }
        let generation = if rollout.committed {
            self.generation
        } else {
            self.generation + 1
        };
        if !self
            .ctx
            .try_reserve(&spec.backend, spec.settings.memory.as_bytes())
        {
            if let Some(rollout) = self.rollout.take() {
                let _ = rollout.done.send(Err(ChangeFailure::new(
                    ErrorCode::NodeAtCapacity,
                    "the server has no room for one more instance, so the new spec could not \
                     be tried; what ran before still runs",
                )));
            }
            return;
        }
        let id = self.start_instance(&spec, generation, Role::Candidate, now);
        if let Some(rollout) = &mut self.rollout {
            rollout.phase = Phase::Waiting(id);
        }
    }

    /// The instance of the change is ready: the space wants the new spec
    /// from now on, and the instances of the old one drain.
    pub(crate) fn candidate_ready(&mut self, id: &InstanceId, now: u64) {
        let Some(rollout) = self.rollout.take() else {
            return;
        };
        if !matches!(&rollout.phase, Phase::Waiting(waiting) if waiting == id) {
            self.rollout = Some(rollout);
            return;
        }
        if !rollout.committed {
            self.switch_to(Arc::clone(&rollout.spec));
            let old: Vec<_> = self
                .instances
                .values()
                .filter(|i| i.generation < self.generation)
                .filter(|i| matches!(i.state, InstanceState::Starting | InstanceState::Ready))
                .map(|i| i.id.clone())
                .collect();
            for old in old {
                self.drain(&old, "spec_changed", now);
            }
        }
        let _ = rollout.done.send(Ok(()));
    }

    /// The instance of the change did not become ready. What ran before
    /// keeps serving; the change is reported as failed once the
    /// instance's output has been read.
    pub(crate) fn candidate_failed(
        &mut self,
        id: &InstanceId,
        reason: Option<ErrorCode>,
        cause: &str,
        _now: u64,
    ) {
        let Some(rollout) = &mut self.rollout else {
            return;
        };
        if !matches!(&rollout.phase, Phase::Waiting(waiting) if waiting == id) {
            return;
        }
        let why = reason.map_or(cause, |code| code.as_str());
        let kept = if rollout.committed {
            "the earlier instances were stopped before, as the change was forced"
        } else {
            "what ran before still runs"
        };
        let mut failure = ChangeFailure::new(
            ErrorCode::SettingsNewSpecNotReady,
            format!(
                "the instance started with the new spec did not become ready ({why}); {kept}. \
                 Read its output, correct the cause and make the change again"
            ),
        );
        failure.instance = Some(id.clone());
        failure.reason = reason;
        rollout.phase = Phase::Failed(id.clone(), failure);
        if let Some(instance) = self.instances.get_mut(id) {
            instance.want_tail = true;
        }
    }

    /// The change's instance got no place among the nodes of the cluster
    /// (stage 5, piece 5.2c1): the change fails as on a host without
    /// room. What ran before keeps serving.
    pub(crate) fn candidate_unplaced(&mut self, id: &InstanceId) {
        if !matches!(&self.rollout, Some(Rollout { phase: Phase::Waiting(waiting), .. }) if waiting == id)
        {
            return;
        }
        if let Some(rollout) = self.rollout.take() {
            let mut failure = ChangeFailure::new(
                ErrorCode::NodeAtCapacity,
                "the space has no place for one more instance on the nodes of the cluster, or \
                 the database did not answer, so the new spec could not be tried; what ran \
                 before still runs",
            );
            failure.instance = Some(id.clone());
            let _ = rollout.done.send(Err(failure));
        }
    }

    /// The start of the change's instance was refused before any backend
    /// was asked: the backend is stopped or missing, or lacks a protection
    /// it requires. The change fails with that refusal's own code. What ran
    /// before keeps serving. One refusal is not final: see within.
    ///
    /// `true` when the change's instance is asked for once more: nothing
    /// is refused for this answer then.
    pub(crate) fn candidate_refused(
        &mut self,
        id: &InstanceId,
        error: &openseat_types::Error,
    ) -> bool {
        let Some(rollout) = &mut self.rollout else {
            return false;
        };
        if !matches!(&rollout.phase, Phase::Waiting(waiting) if waiting == id) {
            return false;
        }
        // A start that only waited too long for another start's test of
        // the backend's sources of liveness found nothing wrong with the
        // backend, and no refusal stands: the change's instance is asked
        // for once more before the change fails (C152(5)).
        if openseat_exec::error::waited_at_gate(error) && !rollout.asked_again {
            rollout.asked_again = true;
            rollout.phase = Phase::Pending;
            return true;
        }
        let kept = if rollout.committed {
            "the earlier instances were stopped before, as the change was forced"
        } else {
            "what ran before still runs"
        };
        let mut failure = ChangeFailure::new(
            error.code,
            format!(
                "{} The new instance was not started; {kept}.",
                error.message
            ),
        );
        failure.instance = Some(id.clone());
        failure.reason = Some(error.code);
        rollout.phase = Phase::Failed(id.clone(), failure);
        false
    }

    /// The failed instance of a change has been stopped, or is gone:
    /// report the change with the output that was read.
    pub(crate) fn rollout_output(&mut self, id: &InstanceId, output: Vec<String>) {
        if !matches!(&self.rollout, Some(Rollout { phase: Phase::Failed(failed, _), .. }) if failed == id)
        {
            return;
        }
        if let Some(Rollout {
            phase: Phase::Failed(_, mut failure),
            done,
            ..
        }) = self.rollout.take()
        {
            failure.output = output;
            let _ = done.send(Err(failure));
        }
    }
}
