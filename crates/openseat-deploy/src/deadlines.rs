//! The loop that moves a run's deadline (C91).
//!
//! The deadline is the moment the last heartbeat that succeeded was sent,
//! on the clock that counts from boot, plus `cluster.run_grace`. A round
//! runs at once, then every sixth of the grace and at most once a minute.
//! A round that could not move a deadline is tried again after 5 seconds.
//! The trial of C91 chooses how a timer counts through a suspension; this
//! loop only says when the deadline is.

use crate::Deployer;
use openseat_exec::RunRef;
use openseat_exec::backend::DeadlineSet;
use openseat_store::model::NodeId;
use openseat_store::model::Run;
use openseat_store::repo::Store;
use openseat_types::api::runs::RunState;
use openseat_types::id::{InstanceId, RunId};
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

impl<S: Store> Deployer<S> {
    /// Says where a run's deadline comes from: from now on a run on a
    /// backend that stops at one has a deadline from its start (C79).
    /// Set once; [`start`] does it. Public for tests that run no loop.
    #[doc(hidden)]
    pub fn set_deadline_source(
        &self,
        beat_sent: Arc<dyn Fn() -> Duration + Send + Sync>,
        grace: Duration,
    ) {
        let _ = self.inner.deadlines.set(Source { beat_sent, grace });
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
        let runs = self.runs_to_extend(me).await?;
        let deadline = deadline_at(beat_sent, grace);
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
        Ok(round)
    }
}

/// Starts the loop. `beat_sent` reads when the last heartbeat that
/// succeeded was sent, on the boot clock. On SQLite the caller does not
/// start it: a run there has no moving deadline.
pub fn start<S: Store + 'static>(
    deployer: &Deployer<S>,
    me: String,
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
