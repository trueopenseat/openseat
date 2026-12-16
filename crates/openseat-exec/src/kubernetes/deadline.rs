//! The moving deadline held by the agent (stage 6, piece 6.3-B; C36, and
//! stage 5's C79, C91, C101, C151(1)).
//!
//! The Hub's loop of deadlines counts on its own clock from boot: the
//! deadline it gives is when its last heartbeat that succeeded was sent,
//! plus `cluster.run_grace`. The agent is on another machine, so the kind
//! sends it *what is left* of that deadline (`grace_ms`) and the moment it
//! stamped the message on its own clock from boot (`hub_sent_ms`), with
//! the run's id and the row's epoch (`confirm_run`; `confirm_instance` for
//! an instance's pod). The agent carries the stamp to its own clock with
//! the connection's baseline, so whatever the message waited for after it
//! was stamped (a connection being made, a node that did not answer) is
//! not added: a late confirmation never sets the agent's deadline later
//! than the Hub's by more than the one-way delay of the connection's
//! fastest stamped message (the `hello`'s at most, which the Hub waits for
//! no longer than its `hello` time-out). A Hub out of contact sends
//! nothing more, and the agent ends the workload at the deadline it holds,
//! with the mark `deadline` in its own directory
//! (`openseat_agent::deadline`).
//!
//! *   **`Armed` only on the agent's acknowledgement.** An agent that does
//!     not answer within [`CONFIRM_WAIT`], that cannot be reached, or
//!     refuses, armed nothing: the answer is an error, the Hub's round is
//!     tried again after five seconds, and the run's row does not say
//!     that it has a deadline. So a run whose node cannot be reached from
//!     its start is `may_still_run` when its holder is lost.
//! *   **`NotGoing`** where nothing can hold a deadline: no row of the
//!     run, a closed row, a pod not yet asked for, an end already stored,
//!     or an agent that says the deadline came already (it is stopping
//!     the workload).
//! *   **An agent older than the Hub** does not know the confirmations
//!     (it answers that the message is unknown). That pod is recorded as
//!     one with no deadline ([`Holding`]): it is not asked again, the
//!     answer is an error, so a run in it is not armed and an instance of
//!     a space on one node in it is stopped. Every other pod's agent is
//!     still confirmed. When the pod was asked for by this process, the
//!     agent image it makes pods with (or a node's copy of it) is the old
//!     one: from then until the Hub restarts, the kind says that it cannot
//!     give a new instance a deadline (`Backend::arms_new_instances`), so
//!     spaces on one node are refused rather than started and stopped at
//!     once. A run still starts, with no deadline (`may_still_run` if its
//!     Hub is lost), as on a backend that has none.
//! *   **The end** (`runs.rs`): a run whose application ended by `TERM`
//!     or `KILL` (143 or 137, not a memory kill) with the mark in place,
//!     not before the time of day the mark names (the node's clock, which
//!     the cluster reports the container's end by, in whole seconds),
//!     ended at its deadline; the end is stored so in its row. Any other
//!     end is the workload's own: one that exited 0 on the stop's `TERM`
//!     succeeded.

use super::runs::agent_log_dir;
use super::tasks::Ctx;
use crate::backend::{DeadlineSet, InstanceRef, RunRef};
use crate::remote::cluster::Terminated;
use crate::remote::link::error_code;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::InstanceId;
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long the Hub waits for the agent's acknowledgement.
pub const CONFIRM_WAIT: Duration = Duration::from_secs(5);

/// How much earlier than the mark's time of day the cluster may report the
/// container's end and the end still be the deadline's: the two are read
/// from the node's clock at two moments, and the launcher's stop follows
/// the mark.
pub const MARK_TOLERANCE_MS: i64 = 1_000;

/// The clock from boot.
fn boot_now() -> Duration {
    let at = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    Duration::new(
        u64::try_from(at.tv_sec).unwrap_or(0),
        u32::try_from(at.tv_nsec).unwrap_or(0),
    )
}

/// What is left of `deadline` (on the Hub's clock from boot) now, in
/// milliseconds: what the agent counts on its own clock.
pub fn left_ms(deadline: Duration, now: Duration) -> u64 {
    u64::try_from(deadline.saturating_sub(now).as_millis()).unwrap_or(u64::MAX)
}

/// Whether an exit code and reason are those of the agent's stop: `TERM`
/// (143) or `KILL` (137), and not a memory kill.
pub fn stop_exit(code: i64, reason: &str) -> bool {
    matches!(code, 137 | 143) && reason != "OOMKilled"
}

/// Whether an application's end, as the cluster reports it, is the
/// deadline's, given the agent's mark: there is a mark, the end is the
/// stop's ([`stop_exit`]), and it came at or after the mark's time of day
/// less [`MARK_TOLERANCE_MS`] (the cluster gives the end in whole seconds;
/// an end whose time the cluster did not give is taken as after: the
/// agent wrote the mark before it signalled the workload).
pub fn ended_by_deadline(mark: Option<&openseat_agent::deadline::Mark>, t: &Terminated) -> bool {
    let Some(mark) = mark else {
        return false;
    };
    stop_exit(t.code, &t.reason)
        && (t.finished_ms <= 0 || t.finished_ms + MARK_TOLERANCE_MS >= mark.wall_ms)
}

/// What the kind knows of agents older than the Hub (piece 6.3-B): the
/// pods whose agent answered so, each of which holds no deadline, and
/// whether the agent image the kind makes pods with now is such an agent.
pub struct Holding {
    /// The pods whose agent does not know the confirmations.
    old_pods: Mutex<HashSet<InstanceId>>,
    /// A pod this process asked for answered so: the workloads made now
    /// cannot hold a deadline, and a space on one node is not started.
    stale_image: AtomicBool,
    /// When this process began, on the wall clock in milliseconds: a row
    /// asked for since was asked with the configured agent image.
    since_ms: i64,
}

impl Default for Holding {
    fn default() -> Self {
        Holding {
            old_pods: Mutex::new(HashSet::new()),
            stale_image: AtomicBool::new(false),
            since_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0),
        }
    }
}

/// What the kind learnt from one answer of an older agent.
#[derive(Debug, Default, PartialEq, Eq)]
struct Learnt {
    /// The pod was not known to be old before.
    new_pod: bool,
    /// The image the kind makes pods with was not known to be old before.
    new_stale: bool,
}

impl Holding {
    /// Whether an instance started now can be given a deadline: no pod
    /// this process asked for has answered as an older agent.
    pub fn arms_new(&self) -> bool {
        !self.stale_image.load(Ordering::Relaxed)
    }

    /// Whether the agent of `pod` is known to be older than the Hub.
    fn is_old(&self, pod: &InstanceId) -> bool {
        self.old_pods
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(pod)
    }

    /// The agent of `pod`, asked for at `asked_at`, is older than the Hub.
    fn older_agent(&self, pod: &InstanceId, asked_at: Option<i64>) -> Learnt {
        let new_pod = self
            .old_pods
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pod.clone());
        let ours = asked_at.is_some_and(|at| at >= self.since_ms);
        Learnt {
            new_pod,
            new_stale: ours && !self.stale_image.swap(true, Ordering::Relaxed),
        }
    }

    /// Forgets a pod that holds nothing any more.
    fn forget(&self, pod: &InstanceId) {
        self.old_pods
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(pod);
    }
}

fn older_agent_error() -> Error {
    Error::new(
        ErrorCode::BackendRuntimeUnavailable,
        "the agent of the pod is older than the Hub and does not hold a moving deadline",
    )
}

/// Whether an answer is that of an agent older than the Hub, which does
/// not know the message.
fn unknown_message(answer: &crate::remote::link::Msg) -> bool {
    error_code(answer) == Some(openseat_agent::proto::ERR_BAD_MESSAGE)
        && crate::remote::link::error_message(answer).starts_with("unknown message type")
}

/// Whether a row can hold a deadline: open, its pod asked for, and no end
/// stored.
fn going(row: &RemoteInstance) -> bool {
    row.state != RemoteState::Closed
        && row.asked_at.is_some()
        && row.exit_code.is_none()
        && row.finish.is_none()
}

impl Ctx<'_> {
    /// `move_run_deadline` (C36).
    pub async fn move_run_deadline(&self, run: &RunRef, deadline: Duration) -> Result<DeadlineSet> {
        let cfg = self.remote.config();
        let row = match self.remote.records().get(&run.instance_id).await? {
            Some(row)
                if row.backend == cfg.backend
                    && row.kind == RemoteKind::Run
                    && row.run_id == Some(run.run_id) =>
            {
                row
            }
            _ => return Ok(DeadlineSet::NotGoing),
        };
        if !going(&row) {
            return Ok(DeadlineSet::NotGoing);
        }
        let ask = json!({"type": "confirm_run", "run_id": run.run_id.to_string()});
        self.confirm(&row, ask, deadline).await
    }

    /// `move_instance_deadline` (stage 5's C75): the same, for an
    /// instance's pod.
    pub async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
    ) -> Result<DeadlineSet> {
        let cfg = self.remote.config();
        let row = match self.remote.records().get(&instance.instance_id).await? {
            Some(row) if row.backend == cfg.backend && row.kind == RemoteKind::Instance => row,
            _ => return Ok(DeadlineSet::NotGoing),
        };
        if !going(&row) {
            return Ok(DeadlineSet::NotGoing);
        }
        self.confirm(&row, json!({"type": "confirm_instance"}), deadline)
            .await
    }

    /// Sends the confirmation to the agent of `row`'s pod, which this Hub
    /// holds (it is taken over first where its holder is lost), and
    /// answers `Armed` only on the agent's `ok`.
    async fn confirm(
        &self,
        row: &RemoteInstance,
        mut ask: Value,
        deadline: Duration,
    ) -> Result<DeadlineSet> {
        let held = self.remote.hold(&row.id).await?;
        // A pod whose agent is older than the Hub holds no deadline: it is
        // not asked again, and only it is without one.
        if self.holding.is_old(&held.id) {
            return Err(older_agent_error());
        }
        ask["epoch"] = json!(held.owner_epoch);
        // What is left, and when: the agent does not add what the message
        // waits for from here on.
        let now = boot_now();
        ask["grace_ms"] = json!(left_ms(deadline, now));
        ask["hub_sent_ms"] = json!(u64::try_from(now.as_millis()).unwrap_or(u64::MAX));
        let answer = self.remote.request(&held.id, ask, CONFIRM_WAIT).await?;
        self.judge(&held, &answer)
    }

    /// What the agent's answer to a confirmation of `held`'s pod means.
    pub(super) fn judge(
        &self,
        held: &RemoteInstance,
        answer: &crate::remote::link::Msg,
    ) -> Result<DeadlineSet> {
        match answer.get("type").and_then(Value::as_str) {
            Some("ok") => Ok(DeadlineSet::Armed),
            _ if error_code(answer) == Some(openseat_agent::deadline::ERR_DEADLINE_CAME) => {
                self.holding.forget(&held.id);
                Ok(DeadlineSet::NotGoing)
            }
            _ if unknown_message(answer) => {
                let learnt = self.holding.older_agent(&held.id, held.asked_at);
                if learnt.new_pod {
                    tracing::warn!(
                        instance = %held.id.as_str(),
                        "the agent of the pod is older than the Hub and does not hold a moving \
                         deadline: the pod has none (a run in it is `may_still_run` if its Hub \
                         is lost; an instance of a space on one node in it is stopped)"
                    );
                }
                if learnt.new_stale {
                    tracing::warn!(
                        instance = %held.id.as_str(),
                        "a pod this Hub asked for has an agent older than the Hub: the agent \
                         image (or the copy of it on a node) is out of date. Until the Hub \
                         restarts, no instance of a space on one node is started on this \
                         backend; the deadlines the other pods' agents hold are still moved on"
                    );
                }
                Err(older_agent_error())
            }
            _ => Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "the agent did not take the deadline: {}",
                    crate::remote::link::brief(crate::remote::link::error_message(answer), 300)
                ),
            )),
        }
    }

    /// The agent's mark of the run's pod `row`. An error when it cannot be
    /// told now: the volume cannot be read, or the mark cannot be read (C36:
    /// an end that may be the deadline's is not concluded on what is not
    /// known). [`Marked::Gone`] when it never can be: the agent's directory
    /// was removed.
    pub(super) async fn deadline_mark(&self, row: &RemoteInstance) -> Result<Marked> {
        let unknown = |why: String| {
            Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!("whether the run ended at its deadline cannot be told: {why}"),
            )
        };
        let volume = self.volume()?;
        let dir = agent_log_dir(self.layout, &row.id);
        let read = volume
            .read_bytes(
                &dir,
                openseat_agent::deadline::MARK_NAME,
                0,
                openseat_agent::deadline::MARK_MOST,
            )
            .await
            .map_err(|e| unknown(format!("the agent's mark cannot be read: {e}")))?;
        let Some((_, bytes)) = read else {
            let there = volume
                .is_there(&dir)
                .await
                .map_err(|e| unknown(format!("the agent's directory cannot be looked at: {e}")))?;
            return Ok(if there { Marked::No } else { Marked::Gone });
        };
        openseat_agent::deadline::read_mark(&String::from_utf8_lossy(&bytes))
            .map(Marked::Yes)
            .ok_or_else(|| unknown("the agent's mark is not one".into()))
    }

    /// Whether the end `t` of `row`'s run is the deadline's
    /// ([`ended_by_deadline`]); `None` when that can never be told (the
    /// agent's directory is gone). Only an end by the stop's signal needs
    /// the mark looked at.
    pub(super) async fn ended_by_mark(
        &self,
        row: &RemoteInstance,
        t: &Terminated,
    ) -> Result<Option<bool>> {
        if !stop_exit(t.code, &t.reason) {
            return Ok(Some(false));
        }
        Ok(match self.deadline_mark(row).await? {
            Marked::Gone => None,
            Marked::No => Some(false),
            Marked::Yes(mark) => Some(ended_by_deadline(Some(&mark), t)),
        })
    }

    /// The same for an exit stored in the row, which keeps no time of its
    /// end: the time is the pod's, while the cluster still shows its end;
    /// without it, an end by the stop's signal with the mark in place is
    /// the deadline's (the agent removes its mark when the workload ended
    /// before its stop).
    pub(super) async fn stored_by_deadline(
        &self,
        row: &RemoteInstance,
        code: i64,
        reason: &str,
    ) -> Result<Option<bool>> {
        let finished_ms = match self
            .remote
            .cluster()
            .get(&crate::remote::cluster::pod_name(row.id.as_str()))
            .await
        {
            Ok(Some(pod)) => pod
                .terminated
                .filter(|t| t.code == code)
                .map_or(0, |t| t.finished_ms),
            _ => 0,
        };
        let t = Terminated {
            code,
            reason: reason.to_owned(),
            finished_ms,
        };
        self.ended_by_mark(row, &t).await
    }
}

/// What the agent's directory holds of the mark.
#[derive(Debug, PartialEq, Eq)]
pub enum Marked {
    No,
    Yes(openseat_agent::deadline::Mark),
    /// The agent's directory is gone: whether there was a mark can never
    /// be told.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_agent::deadline::Mark;

    #[test]
    fn what_is_left_is_counted_from_now_and_never_below_zero() {
        let now = Duration::from_secs(1_000);
        assert_eq!(left_ms(Duration::from_secs(1_120), now), 120_000);
        assert_eq!(left_ms(Duration::from_millis(1_000_250), now), 250);
        assert_eq!(left_ms(Duration::from_secs(900), now), 0);
    }

    fn t(code: i64, reason: &str, finished_ms: i64) -> Terminated {
        Terminated {
            code,
            reason: reason.to_owned(),
            finished_ms,
        }
    }

    const MARK: Mark = Mark {
        wall_ms: 10_000,
        boot_ms: 5,
        stopped: true,
    };

    #[test]
    fn an_end_is_the_deadlines_only_with_the_mark_and_by_the_stops_signal() {
        let mark = MARK;
        assert!(!ended_by_deadline(None, &t(143, "Error", 12_000)));
        assert!(ended_by_deadline(Some(&mark), &t(143, "Error", 12_000)));
        assert!(ended_by_deadline(Some(&mark), &t(137, "Error", 16_000)));
        // A workload that exits 0 on the stop's TERM, or that succeeded
        // just before the deadline: its own end.
        assert!(!ended_by_deadline(Some(&mark), &t(0, "Completed", 10_200)));
        assert!(!ended_by_deadline(Some(&mark), &t(0, "Completed", 9_900)));
        assert!(!ended_by_deadline(Some(&mark), &t(1, "Error", 12_000)));
        // Ended by a signal well before the deadline came.
        assert!(!ended_by_deadline(Some(&mark), &t(143, "Error", 8_000)));
        assert!(!ended_by_deadline(
            Some(&mark),
            &t(137, "OOMKilled", 12_000)
        ));
        assert!(ended_by_deadline(Some(&mark), &t(143, "Error", 0)));
    }

    /// [L4] The cluster gives `finishedAt` in whole seconds: an end in the
    /// same second as the mark, truncated to before it, is the deadline's.
    #[test]
    fn an_end_truncated_to_the_second_is_within_the_tolerance() {
        let mark = Mark {
            wall_ms: 1_700_000_010_900,
            ..MARK
        };
        // Ended at ...011.2, reported as ...011.0; and at ...010.95,
        // reported as ...010.0.
        assert!(ended_by_deadline(
            Some(&mark),
            &t(143, "Error", 1_700_000_011_000)
        ));
        assert!(ended_by_deadline(
            Some(&mark),
            &t(143, "Error", 1_700_000_010_000)
        ));
        // A whole second and more before the mark: not the stop's.
        assert!(!ended_by_deadline(
            Some(&mark),
            &t(143, "Error", 1_700_000_009_000)
        ));
    }

    #[test]
    fn only_the_stops_signals_are_its_exits() {
        assert!(stop_exit(143, "Error"));
        assert!(stop_exit(137, "Error"));
        assert!(!stop_exit(137, "OOMKilled"));
        assert!(!stop_exit(0, "Completed"));
        assert!(!stop_exit(2, "Error"));
    }

    #[test]
    fn an_older_agents_answer_is_told_by_the_unknown_message() {
        let msg = |v: Value| v.as_object().unwrap().clone();
        assert!(unknown_message(&msg(json!({
            "type": "error", "code": "agent.bad_message",
            "message": "unknown message type `confirm_run`",
        }))));
        assert!(!unknown_message(&msg(json!({
            "type": "error", "code": "agent.bad_message", "message": "`run_id` is a run's id",
        }))));
        assert!(!unknown_message(&msg(json!({"type": "ok"}))));
    }

    #[test]
    fn an_older_agent_is_recorded_for_its_pod_and_stales_the_image_only_if_asked_since() {
        let h = Holding::default();
        let (a, b, c) = (InstanceId::new(), InstanceId::new(), InstanceId::new());
        assert_eq!(
            h.older_agent(&a, Some(h.since_ms - 1)),
            Learnt {
                new_pod: true,
                new_stale: false
            }
        );
        assert!(h.is_old(&a) && !h.is_old(&b));
        assert!(h.arms_new(), "a pod of before this process: not the image");
        assert_eq!(
            h.older_agent(&b, Some(h.since_ms)),
            Learnt {
                new_pod: true,
                new_stale: true
            }
        );
        assert!(!h.arms_new());
        assert!(!h.is_old(&c), "other pods are still confirmed");
        // Said once.
        assert_eq!(h.older_agent(&b, Some(h.since_ms)), Learnt::default());
        h.forget(&a);
        assert!(!h.is_old(&a));
    }
}
