//! The loop that moves a run's deadline (C91).
//!
//! The deadline is the moment the last heartbeat that succeeded was sent,
//! on the clock that counts from boot, plus `cluster.run_grace`. A round
//! runs at once, then every sixth of the grace and at most once a minute.
//! A round that could not move a deadline is tried again after 5 seconds.
//! The trial of C91 chooses how a timer counts through a suspension; this
//! loop only says when the deadline is.
//!
//! **A second list** (piece 5.2d3, C75). The instances of a space that one
//! node holds carry the same deadline, so that after the janitor's wait
//! nothing of a node that went silent is still writing the space's files.
//! The loop moves them in the same round as the runs: the instances this
//! node runs of a space whose spec now says one node, which takes in those
//! that ran before the space was set to it, and those a deadline was armed
//! for, until they end. An instance of another space has none.

use crate::Deployer;
use openseat_exec::backend::DeadlineSet;
use openseat_exec::{InstanceRef, RunRef};
use openseat_store::model::NodeId;
use openseat_store::model::Run;
use openseat_store::repo::Store;
use openseat_types::api::runs::RunState;
use openseat_types::id::{InstanceId, RunId, SpaceId};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// How soon a round that failed is tried again (C101).
pub const AGAIN: Duration = Duration::from_secs(5);

/// How often a round runs: a sixth of `grace`, and never more often than
/// once a minute.
pub fn extend_every(grace: Duration) -> Duration {
    Duration::from_secs(60)
        .min(grace / 6)
        .max(Duration::from_secs(1))
}

/// The deadline on the boot clock: when the last good heartbeat was sent,
/// plus the grace.
pub fn deadline_at(beat_sent: Duration, grace: Duration) -> Duration {
    beat_sent.saturating_add(grace)
}

/// What a deadline is made from: when the last good heartbeat was sent,
/// on the boot clock (zero before the first), and the grace.
pub struct Source {
    pub beat_sent: Arc<dyn Fn() -> Duration + Send + Sync>,
    pub grace: Duration,
}

impl Source {
    /// The deadline a run that starts now has, or `None` before the
    /// first heartbeat was sent: the loop gives it one at its next round.
    pub fn now(&self) -> Option<Duration> {
        let sent = (self.beat_sent)();
        (!sent.is_zero()).then(|| deadline_at(sent, self.grace))
    }
}

/// One run this member still holds.
pub struct HeldRun {
    pub run_id: RunId,
    pub instance_id: InstanceId,
    pub backend: String,
    /// Whether the run's row says that it has a deadline already.
    pub has_deadline: bool,
}

/// One instance of the second list: the instances of a space that one node
/// holds (C75).
pub struct HeldInstance {
    pub space: SpaceId,
    pub instance: InstanceRef,
    pub backend: String,
    /// A deadline was armed for it before.
    pub armed: bool,
}

/// What one round did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Round {
    pub moved: usize,
    pub failed: usize,
}

/// Moves the deadline of each run. `arm` is the backend's call.
pub async fn one_round<F, Fut>(
    runs: &[HeldRun],
    deadline: Duration,
    grace: Duration,
    mut arm: F,
) -> Round
where
    F: FnMut(&HeldRun, Duration, Duration) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut round = Round::default();
    for run in runs {
        match arm(run, deadline, grace).await {
            Ok(()) => round.moved += 1,
            Err(_) => round.failed += 1,
        }
    }
    round
}

/// Moves the deadline of each instance of the second list. `arm` is the
/// backend's call.
pub async fn one_instance_round<F, Fut>(
    instances: &[HeldInstance],
    deadline: Duration,
    grace: Duration,
    mut arm: F,
) -> Round
where
    F: FnMut(&HeldInstance, Duration, Duration) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut round = Round::default();
    for instance in instances {
        match arm(instance, deadline, grace).await {
            Ok(()) => round.moved += 1,
            Err(_) => round.failed += 1,
        }
    }
    round
}

impl<S: Store> Deployer<S> {
    /// Says where a run's deadline comes from: from now on a run on a
    /// backend that stops at one has a deadline from its start (C79), and
    /// so has an instance of a space that one node holds (C75). Set once;
    /// [`start`] does it. Public for tests that run no loop.
    #[doc(hidden)]
    pub fn set_deadline_source(
        &self,
        beat_sent: Arc<dyn Fn() -> Duration + Send + Sync>,
        grace: Duration,
    ) {
        let for_instances = Arc::clone(&beat_sent);
        self.inner.dispatcher.deadlines_from(Arc::new(move || {
            let sent = for_instances();
            (!sent.is_zero()).then(|| (deadline_at(sent, grace), grace))
        }));
        let _ = self.inner.deadlines.set(Source { beat_sent, grace });
    }

    /// The instances this member runs that carry a moving deadline, or
    /// should: the second list (C75, piece 5.2d3). Those on a backend that
    /// does not stop at a deadline are left out; they have none.
    pub fn instances_to_extend(&self) -> Vec<HeldInstance> {
        self.inner
            .dispatcher
            .deadline_targets()
            .into_iter()
            .filter(|target| self.inner.backends.moves_deadline(&target.backend))
            .map(|target| HeldInstance {
                space: target.space,
                instance: target.instance,
                backend: target.backend,
                armed: target.armed,
            })
            .collect()
    }

    /// Stops the instances of spaces on one node that run on a backend that
    /// cannot arm a deadline and were never armed: they fail closed (C141(1)).
    /// Returns how many were stopped.
    pub fn stop_unarmable_instances(&self) -> usize {
        self.inner
            .dispatcher
            .deadline_targets()
            .into_iter()
            .filter(|target| !target.armed && !self.inner.backends.moves_deadline(&target.backend))
            .filter(|target| {
                self.inner
                    .dispatcher
                    .stop_unarmed(target.space, &target.instance.instance_id)
            })
            .count()
    }

    /// The runs this member still has going, with the backend of their
    /// space. A run with no instance, or a space with no backend, is
    /// left out.
    pub async fn runs_to_extend(
        &self,
        me: &str,
    ) -> Result<Vec<HeldRun>, openseat_types::error::Error> {
        let runs = self.inner.store.list_unfinished_runs().await?;
        let mut held = Vec::new();
        for run in runs {
            if let Some(one) = self.held_run(me, run).await? {
                held.push(one);
            }
        }
        Ok(held)
    }

    async fn held_run(
        &self,
        me: &str,
        run: Run,
    ) -> Result<Option<HeldRun>, openseat_types::error::Error> {
        if run.state != RunState::Running || run.node_id != me {
            return Ok(None);
        }
        let Some(instance_id) = run.instance_id else {
            return Ok(None);
        };
        let Some(space) = self.inner.store.space(run.space_id).await? else {
            return Ok(None);
        };
        let Some(backend) = space.backend else {
            return Ok(None);
        };
        // A backend that does not stop a run at a deadline, or has not
        // said that it can, is given none: the run has none, and its row
        // says so (C141(1)).
        if !self.inner.backends.moves_deadline(&backend) {
            // A run that was recorded as having a deadline, on a backend
            // that can no longer arm one (a helper that was replaced by an
            // older one), has none that will be kept: say so, so that the
            // janitor does not take it for stopped (C151).
            if run.has_deadline {
                match self
                    .inner
                    .store
                    .set_run_deadline(run.id, &NodeId(me.to_owned()), false)
                    .await
                {
                    Ok(_) => {}
                    Err(error) => tracing::warn!(
                        run = %run.id,
                        "the run's deadline could not be taken back after its backend lost \
                         the power to arm one: {error}"
                    ),
                }
            }
            return Ok(None);
        }
        Ok(Some(HeldRun {
            run_id: run.id,
            instance_id,
            backend,
            has_deadline: run.has_deadline,
        }))
    }

    /// One round for the runs this member holds. `beat_sent` is on the
    /// boot clock.
    pub async fn extend_deadlines(
        &self,
        me: &str,
        beat_sent: Duration,
        grace: Duration,
    ) -> Result<Round, openseat_types::error::Error>
    where
        S: 'static,
    {
        let deadline = deadline_at(beat_sent, grace);
        self.stop_unarmable_instances();
        let instances = self.instances_to_extend();
        let backends = Arc::clone(&self.inner.backends);
        let dispatcher = self.inner.dispatcher.clone();
        let again = one_instance_round(&instances, deadline, grace, |held, deadline, grace| {
            let backends = Arc::clone(&backends);
            let dispatcher = dispatcher.clone();
            let space = held.space;
            let target = held.instance.clone();
            let name = held.backend.clone();
            let was_armed = held.armed;
            async move {
                match backends
                    .move_instance_deadline(&name, &target, deadline, grace)
                    .await
                {
                    Ok(DeadlineSet::Armed) => {
                        dispatcher.deadline_armed(space, &target.instance_id);
                        Ok(())
                    }
                    // Not going, or over: nothing holds a deadline. One
                    // that never had one is stopped, as it must not run
                    // on without (C141(1)); the scaler starts another,
                    // which is armed as it starts.
                    Ok(DeadlineSet::NotGoing) => {
                        if !was_armed && dispatcher.stop_unarmed(space, &target.instance_id) {
                            tracing::warn!(
                                instance = %target.instance_id.as_str(),
                                "an instance of a space on one node had no deadline and cannot \
                                 be given one: it was stopped"
                            );
                        }
                        Ok(())
                    }
                    Err(error) => {
                        tracing::warn!(
                            instance = %target.instance_id.as_str(),
                            backend = %name,
                            "the deadline of the instance was not moved: {}",
                            error.message
                        );
                        // One that never had a deadline does not run on
                        // without (C141(1)).
                        if !was_armed && dispatcher.stop_unarmed(space, &target.instance_id) {
                            tracing::warn!(
                                instance = %target.instance_id.as_str(),
                                "an instance of a space on one node had no deadline and the \
                                 backend refused one: it was stopped"
                            );
                        }
                        Err(error.to_string())
                    }
                }
            }
        })
        .await;
        // The runs come after: a store that cannot be read must not skip
        // the instances (C141(1)).
        let runs = self.runs_to_extend(me).await?;
        let backends = Arc::clone(&self.inner.backends);
        let deployer = self.clone();
        let holder = me.to_owned();
        let round = one_round(&runs, deadline, grace, |run, deadline, grace| {
            let backends = Arc::clone(&backends);
            let deployer = deployer.clone();
            let holder = holder.clone();
            let target = RunRef {
                run_id: run.run_id,
                instance_id: run.instance_id.clone(),
            };
            let name = run.backend.clone();
            let had = run.has_deadline;
            async move {
                match backends
                    .move_run_deadline(&name, &target, deadline, grace)
                    .await
                {
                    Ok(DeadlineSet::Armed) => {
                        // The first timer that was armed for the run is
                        // the moment its row may say that it has a
                        // deadline (C141(1)).
                        if !had {
                            deployer.record_deadline_of(target.run_id, &holder).await;
                        }
                        Ok(())
                    }
                    // Not started yet, or over: nothing holds a deadline,
                    // so nothing is recorded (C151(1)). The next round
                    // asks again.
                    Ok(DeadlineSet::NotGoing) => Ok(()),
                    Err(error) => {
                        // Said each round, so that a node whose deadlines
                        // are refused is not silent (L2 of the review).
                        tracing::warn!(
                            run = %target.run_id,
                            backend = %name,
                            "the deadline of the run was not moved: {}",
                            error.message
                        );
                        Err(error.to_string())
                    }
                }
            }
        })
        .await;
        Ok(Round {
            moved: round.moved + again.moved,
            failed: round.failed + again.failed,
        })
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// One round now, for the member this process is: after a start or a
    /// rejoin has taken back what an earlier member ran, whose deadline
    /// may come before the loop's next round (C100). Does nothing where
    /// no deadline moves, or before the first heartbeat.
    pub async fn renew_deadlines(&self) {
        let Some(source) = self.inner.deadlines.get() else {
            return;
        };
        let sent = (source.beat_sent)();
        if sent.is_zero() {
            return;
        }
        if let Err(e) = self
            .extend_deadlines(&self.node_id(), sent, source.grace)
            .await
        {
            tracing::warn!("the deadlines could not be moved: {e}");
        }
    }
}

/// Starts the loop. `beat_sent` reads when the last heartbeat that
/// succeeded was sent, on the boot clock. On SQLite the caller does not
/// start it: a run there has no moving deadline.
pub fn start<S: Store + 'static>(
    deployer: &Deployer<S>,
    beat_sent: Arc<dyn Fn() -> Duration + Send + Sync>,
    grace: Duration,
) {
    let every = extend_every(grace);
    let deployer = deployer.clone();
    deployer.set_deadline_source(Arc::clone(&beat_sent), grace);
    tokio::spawn(async move {
        loop {
            if deployer.inner.jobs.released() {
                return;
            }
            let sent = beat_sent();
            let pause = if sent.is_zero() {
                every
            } else {
                // The member this process is now: another after a rejoin,
                // whose runs' rows name it.
                let me = deployer.node_id();
                match deployer.extend_deadlines(&me, sent, grace).await {
                    Ok(round) if round.failed == 0 => every,
                    Ok(_) => AGAIN,
                    Err(e) => {
                        tracing::warn!("the deadlines could not be moved: {e}");
                        AGAIN
                    }
                }
            };
            deployer.inner.clock.sleep(pause).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_is_a_sixth_of_the_grace_and_at_most_a_minute() {
        assert_eq!(
            extend_every(Duration::from_secs(120)),
            Duration::from_secs(20)
        );
        assert_eq!(
            extend_every(Duration::from_secs(300)),
            Duration::from_secs(50)
        );
        assert_eq!(
            extend_every(Duration::from_secs(7200)),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn the_deadline_is_the_last_heartbeat_plus_the_grace() {
        let sent = Duration::from_secs(1_000);
        assert_eq!(
            deadline_at(sent, Duration::from_secs(300)),
            Duration::from_secs(1_300)
        );
    }

    #[tokio::test]
    async fn a_failed_arm_is_counted_and_a_good_one_is_moved() {
        let runs = vec![HeldRun {
            run_id: RunId::new(),
            instance_id: InstanceId::new(),
            backend: "systemd".into(),
            has_deadline: false,
        }];
        let round = one_round(
            &runs,
            Duration::from_secs(10),
            Duration::from_secs(120),
            |_run, _deadline, _grace| async { Err("the helper did not answer".to_owned()) },
        )
        .await;
        assert_eq!(
            round,
            Round {
                moved: 0,
                failed: 1
            }
        );
        let round = one_round(
            &runs,
            Duration::from_secs(10),
            Duration::from_secs(120),
            |_run, deadline, grace| async move {
                assert_eq!(deadline, Duration::from_secs(10));
                assert_eq!(grace, Duration::from_secs(120));
                Ok(())
            },
        )
        .await;
        assert_eq!(
            round,
            Round {
                moved: 1,
                failed: 0
            }
        );
    }
}
