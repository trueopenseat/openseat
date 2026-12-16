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
//!     (it answers that the message is unknown). When the pod was asked
//!     for by this process, the configured agent image is the old one:
//!     the kind then says, from that moment until the Hub restarts, that
//!     it does not hold a moving deadline ([`Holding`]), with a warning,
//!     so that spaces on one node are refused rather than started and
//!     stopped at once. A pod of an older agent asked for before (an
//!     upgrade) armed nothing: the answer is an error.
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
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use serde_json::{Value, json};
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

/// Whether the agents of this kind's pods hold the moving deadline: until
/// a pod this process asked for answers as an agent older than the Hub.
pub struct Holding {
    agents_hold: AtomicBool,
    /// When this process began, on the wall clock in milliseconds: a row
    /// asked for since was asked with the configured agent image.
    since_ms: i64,
}

impl Default for Holding {
    fn default() -> Self {
        Holding {
            agents_hold: AtomicBool::new(true),
            since_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0),
        }
    }
}

impl Holding {
    /// Whether the kind says that it holds a moving deadline.
    pub fn agents_hold(&self) -> bool {
        self.agents_hold.load(Ordering::Relaxed)
    }

    /// The agent of a pod asked for at `asked_at` is older than the Hub.
    /// Gives whether the kind stops saying that it holds a moving deadline
    /// now.
    fn older_agent(&self, asked_at: Option<i64>) -> bool {
        let ours = asked_at.is_some_and(|at| at >= self.since_ms);
        ours && self.agents_hold.swap(false, Ordering::Relaxed)
    }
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
        ask["epoch"] = json!(held.owner_epoch);
        // What is left, and when: the agent does not add what the message
        // waits for from here on.
        let now = boot_now();
        ask["grace_ms"] = json!(left_ms(deadline, now));
        ask["hub_sent_ms"] = json!(u64::try_from(now.as_millis()).unwrap_or(u64::MAX));
        let answer = self.remote.request(&held.id, ask, CONFIRM_WAIT).await?;
        match answer.get("type").and_then(Value::as_str) {
            Some("ok") => Ok(DeadlineSet::Armed),
            _ if error_code(&answer) == Some(openseat_agent::deadline::ERR_DEADLINE_CAME) => {
                Ok(DeadlineSet::NotGoing)
            }
            _ if unknown_message(&answer) => {
                if self.holding.older_agent(held.asked_at) {
                    tracing::warn!(
                        instance = %held.id.as_str(),
                        "the agent of a pod this Hub asked for is older than the Hub and does \
                         not hold a moving deadline: the configured agent image is out of date. \
                         Until the Hub restarts with an agent of its version, this backend says \
                         that it holds no moving deadline, so spaces on one node are refused \
                         and runs have no deadline"
                    );
                }
                Err(Error::new(
                    ErrorCode::BackendRuntimeUnavailable,
                    "the agent of the pod is older than the Hub and does not hold a moving \
                     deadline",
                ))
            }
            _ => Err(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "the agent did not take the deadline: {}",
                    crate::remote::link::brief(crate::remote::link::error_message(&answer), 300)
                ),
            )),
        }
    }

    /// The agent's mark of the run's pod `row`: `None` when there is none.
    /// An error when it cannot be told: the volume cannot be read, the
    /// agent's directory is gone, or the mark cannot be read (C36: an end
    /// that may be the deadline's is not concluded on what is not known).
    pub(super) async fn deadline_mark(
        &self,
        row: &RemoteInstance,
    ) -> Result<Option<openseat_agent::deadline::Mark>> {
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
            return if there {
                Ok(None)
            } else {
                Err(unknown("the agent's directory is gone".into()))
            };
        };
        openseat_agent::deadline::read_mark(&String::from_utf8_lossy(&bytes))
            .map(Some)
            .ok_or_else(|| unknown("the agent's mark is not one".into()))
    }

    /// Whether the end `code`, `reason` of `row`'s run is the deadline's:
    /// only an end by the stop's signal needs the mark looked at.
    pub(super) async fn stored_by_deadline(
        &self,
        row: &RemoteInstance,
        code: i64,
        reason: &str,
    ) -> Result<bool> {
        if !stop_exit(code, reason) {
            return Ok(false);
        }
        Ok(self.deadline_mark(row).await?.is_some())
    }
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
    fn an_older_agent_turns_the_holding_off_only_for_a_pod_asked_since() {
        let h = Holding::default();
        assert!(!h.older_agent(Some(h.since_ms - 1)));
        assert!(!h.older_agent(None));
        assert!(h.agents_hold());
        assert!(h.older_agent(Some(h.since_ms)));
        assert!(!h.agents_hold());
        // Said once.
        assert!(!h.older_agent(Some(h.since_ms + 5)));
    }
}
