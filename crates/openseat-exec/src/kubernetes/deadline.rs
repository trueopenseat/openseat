//! The moving deadline held by the agent (stage 6, piece 6.3-B; C36, and
//! stage 5's C79, C91, C101, C151(1)).
//!
//! The Hub's loop of deadlines counts on its own clock from boot: the
//! deadline it gives is when its last heartbeat that succeeded was sent,
//! plus `cluster.run_grace`. The agent is on another machine, so the kind
//! sends it *what is left* of that deadline now (`grace_ms`), with the
//! run's id and the row's epoch, and the agent sets its own deadline to
//! its clock from boot plus that (`confirm_run`; `confirm_instance` for an
//! instance's pod). A Hub out of contact sends nothing more, and the agent
//! ends the workload at the deadline it holds, with the mark `deadline` in
//! its own directory (`openseat_agent::deadline`).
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
//! *   **The end** (`runs.rs`): a run whose application ended with the mark
//!     in place, at or after the time of day the mark names (the node's
//!     clock, which the cluster reports the container's end by), ended at
//!     its deadline; the end is stored so in its row.

use super::runs::agent_log_dir;
use super::tasks::Ctx;
use crate::backend::{DeadlineSet, InstanceRef, RunRef};
use crate::remote::cluster::Terminated;
use crate::remote::link::error_code;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use serde_json::{Value, json};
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

/// Whether an application's end, as the cluster reports it, is the
/// deadline's, given the agent's mark: there is a mark, the end is not a
/// memory kill, and it came at or after the mark's time of day (an end
/// whose time the cluster did not give is taken as after: the agent wrote
/// the mark while the workload was still going).
pub fn ended_by_deadline(mark: Option<&openseat_agent::deadline::Mark>, t: &Terminated) -> bool {
    let Some(mark) = mark else {
        return false;
    };
    t.reason != "OOMKilled"
        && (t.finished_ms <= 0 || t.finished_ms + MARK_TOLERANCE_MS >= mark.wall_ms)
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
        ask["grace_ms"] = json!(left_ms(deadline, boot_now()));
        let answer = self.remote.request(&held.id, ask, CONFIRM_WAIT).await?;
        match answer.get("type").and_then(Value::as_str) {
            Some("ok") => Ok(DeadlineSet::Armed),
            _ if error_code(&answer) == Some(openseat_agent::deadline::ERR_DEADLINE_CAME) => {
                Ok(DeadlineSet::NotGoing)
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

    /// The agent's mark of the run's pod `row`, if it wrote one.
    pub(super) async fn deadline_mark(
        &self,
        row: &RemoteInstance,
    ) -> Option<openseat_agent::deadline::Mark> {
        let volume = self.volume().ok()?;
        let (_, bytes) = volume
            .read_bytes(
                &agent_log_dir(self.layout, &row.id),
                openseat_agent::deadline::MARK_NAME,
                0,
                openseat_agent::deadline::MARK_MOST,
            )
            .await
            .ok()??;
        openseat_agent::deadline::read_mark(&String::from_utf8_lossy(&bytes))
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

    #[test]
    fn an_end_is_the_deadlines_only_with_the_mark_and_not_before_it() {
        let t = |code, reason: &str, finished_ms| Terminated {
            code,
            reason: reason.to_owned(),
            finished_ms,
        };
        let mark = Mark {
            wall_ms: 10_000,
            boot_ms: 5,
        };
        assert!(!ended_by_deadline(None, &t(143, "Error", 12_000)));
        assert!(ended_by_deadline(Some(&mark), &t(143, "Error", 12_000)));
        // A workload that exits 0 on the stop's TERM ended at the deadline.
        assert!(ended_by_deadline(Some(&mark), &t(0, "Completed", 10_200)));
        assert!(ended_by_deadline(Some(&mark), &t(143, "Error", 9_500)));
        // Ended by itself, well before the deadline came.
        assert!(!ended_by_deadline(Some(&mark), &t(0, "Completed", 8_000)));
        assert!(!ended_by_deadline(
            Some(&mark),
            &t(137, "OOMKilled", 12_000)
        ));
        assert!(ended_by_deadline(Some(&mark), &t(143, "Error", 0)));
    }
}
