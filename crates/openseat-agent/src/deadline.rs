//! The moving deadline that the agent holds on its own clock (stage 6,
//! piece 6.3-B; C36, C53).
//!
//! The Hub and the agent are on different machines. The Hub sends, with
//! each confirmation (`confirm_run` for a run's pod, `confirm_instance`
//! for an instance's), *what was left* of its deadline (`grace_ms`) at the
//! moment it stamped the message, and that moment on its own clock from
//! boot (`hub_sent_ms`). The agent counts on its own clock from boot
//! (`CLOCK_BOOTTIME`, which counts through a suspension).
//!
//! **A late confirmation never moves the deadline later than the Hub's.**
//! Every message that carries the Hub's clock (`hello`'s `hub_boot_ms`,
//! and each confirmation's `hub_sent_ms`) gives a sample of the agent's
//! clock minus the Hub's at its arrival; the smallest sample of the
//! connection is its baseline ([`Baseline`]): the clocks' difference plus
//! the delay of the fastest message. A confirmation's deadline is
//! `hub_sent_ms + baseline + grace_ms` on the agent's clock, so whatever
//! it waited for (a connection being made, a partition that held it in a
//! buffer, an agent that was frozen) is not added to it. The deadline is
//! never later than the Hub's by more than the one-way delay of the
//! connection's fastest stamped message: the `hello`'s at most, which the
//! Hub waits for no longer than its `hello` time-out.
//! Clocks that run at different rates: a node's clock that runs fast moves
//! the deadline earlier (the baseline keeps the older, smaller sample), by
//! about the difference in parts per million times the connection's age;
//! one that runs slow is followed, and is later only by that difference
//! times what was left. A confirmation on a
//! connection whose `hello` carried no clock is refused. A confirmation
//! never moves a deadline earlier: one that arrives after a later one is
//! not a reason to stop a run sooner.
//!
//! A pod holds the deadline of one workload: the first confirmation binds
//! it to that run (or to the instance), and any other is refused.
//!
//! **At the deadline**, unless the launcher has said that the workload
//! ended, the agent writes the mark [`MARK_NAME`] as *stopping* in its own
//! directory (the log directory, which only the agent's container mounts,
//! so the application cannot make or remove it), and tells the launcher to
//! stop the workload: `TERM`, then `KILL` after [`STOP_GRACE_MS`]. When the
//! launcher answers that it sent a signal to a workload that was still
//! going, the mark is made *stopped*; when it answers that the workload
//! had ended already, the mark is removed: its end is its own; when the
//! workload never started (the environment was not handed over), the mark
//! is made *stopped* too: the deadline ended the run. The state is for
//! information: the Hub looks only at whether the mark is there. A stop that
//! finds no launcher yet, gets no answer or is refused is sent again until
//! one answers or the launcher has gone (it is accepted once, and goes
//! with the workload);
//! a launcher that connects after the deadline is told to stop before it
//! has an environment, so it starts nothing, and the environment is
//! refused from the deadline on. The stop is the agent's own: it is not
//! tied to any connection or epoch. A confirmation after the deadline came
//! is refused with [`ERR_DEADLINE_CAME`].

use crate::core::Core;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// The name of the mark in the agent's directory.
pub const MARK_NAME: &str = "deadline";

/// What the launcher is given between `TERM` and `KILL` (S4 C111).
pub const STOP_GRACE_MS: u64 = 5_000;

/// The answer to a confirmation that came after the deadline, and to an
/// environment that came after it.
pub const ERR_DEADLINE_CAME: &str = "agent.deadline_came";

/// The most a mark holds that is read.
pub const MARK_MOST: usize = 4096;

/// The longest the watch sleeps before it reads the clock from boot again:
/// the runtime's timers count on the monotonic clock, which stops while
/// the machine is suspended.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// How long a stop that found no launcher, or got no answer, waits before
/// it is sent again.
const STOP_AGAIN: Duration = Duration::from_secs(1);

/// The mark: when the deadline came, as a time of day on the node's clock
/// (milliseconds since the epoch) and on the agent's clock from boot, and
/// whether the launcher has said that it signalled the workload (`stopped`)
/// or the stop is still going (`false`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub wall_ms: i64,
    pub boot_ms: u64,
    pub stopped: bool,
}

/// Reads a mark's text.
pub fn read_mark(text: &str) -> Option<Mark> {
    let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    Some(Mark {
        wall_ms: v.get("wall_ms")?.as_i64()?,
        boot_ms: v.get("boot_ms")?.as_u64()?,
        stopped: match v.get("state")?.as_str()? {
            "stopped" => true,
            "stopping" => false,
            _ => return None,
        },
    })
}

impl Mark {
    /// The mark's text.
    pub fn text(&self) -> String {
        serde_json::json!({
            "wall_ms": self.wall_ms,
            "boot_ms": self.boot_ms,
            "state": if self.stopped { "stopped" } else { "stopping" },
        })
        .to_string()
    }
}

/// The clock from boot, in milliseconds.
pub fn boot_ms() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    u64::try_from(t.tv_sec)
        .unwrap_or(0)
        .saturating_mul(1000)
        .saturating_add(u64::try_from(t.tv_nsec).unwrap_or(0) / 1_000_000)
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The agent's clock minus the Hub's, as one connection has seen it: the
/// smallest of the samples taken at each stamped message's arrival.
#[derive(Debug, Default)]
pub struct Baseline(Mutex<Option<i128>>);

impl Baseline {
    /// Takes the sample of a message the Hub stamped `hub_ms` that arrives
    /// at `agent_ms`, and gives the baseline after it.
    pub fn sample(&self, hub_ms: u64, agent_ms: u64) -> i128 {
        let s = i128::from(agent_ms) - i128::from(hub_ms);
        let mut b = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = b.map_or(s, |b| b.min(s));
        *b = Some(now);
        now
    }

    /// Whether a sample was taken: the `hello` carried the Hub's clock.
    pub fn is_set(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

/// The deadline on the agent's clock of a confirmation the Hub stamped
/// `hub_sent_ms`, with `grace_ms` left then, under `baseline`.
pub fn deadline_of(hub_sent_ms: u64, grace_ms: u64, baseline: i128) -> u64 {
    let at = i128::from(hub_sent_ms) + baseline + i128::from(grace_ms);
    u64::try_from(at.max(0)).unwrap_or(u64::MAX)
}

/// What a deadline is held for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Run(String),
    Instance,
}

/// Why a confirmation was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfirmError {
    /// The deadline is held for another run, or for the instance.
    Other,
    /// The deadline came: the workload is being stopped.
    Came,
}

#[derive(Default)]
struct Held {
    target: Option<Target>,
    /// On the clock from boot, in milliseconds.
    at: Option<u64>,
    came: bool,
}

/// The deadline of the pod's workload.
pub struct DeadlineState {
    held: Mutex<Held>,
    changed: watch::Sender<u64>,
}

impl Default for DeadlineState {
    fn default() -> Self {
        DeadlineState {
            held: Mutex::new(Held::default()),
            changed: watch::channel(0).0,
        }
    }
}

impl DeadlineState {
    /// Sets the deadline of `target` to `at` on the clock from boot,
    /// unless it is later already, and gives the deadline held.
    pub fn confirm(&self, target: Target, at: u64) -> Result<u64, ConfirmError> {
        let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if h.came {
            return Err(ConfirmError::Came);
        }
        if h.target.as_ref().is_some_and(|t| *t != target) {
            return Err(ConfirmError::Other);
        }
        let held = h.at.map_or(at, |was| was.max(at));
        h.target = Some(target);
        h.at = Some(held);
        drop(h);
        self.changed.send_modify(|n| *n += 1);
        Ok(held)
    }

    /// Whether the deadline came.
    pub fn came(&self) -> bool {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).came
    }

    /// The deadline, if one was confirmed and has not come.
    fn pending(&self) -> Option<u64> {
        let h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if h.came { None } else { h.at }
    }

    /// Records that the deadline came, if it still has: a confirmation
    /// that moved it on meanwhile wins.
    fn take_came(&self) -> bool {
        let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        match h.at {
            Some(at) if !h.came && boot_ms() >= at => {
                h.came = true;
                true
            }
            _ => false,
        }
    }
}

/// Writes the mark into `dir`: a new file under a name of its own, moved
/// into place, so that a reader never sees half of it; no link is
/// followed.
pub fn write_mark(dir: &Path, mark: &Mark) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = dir.join(format!(".{MARK_NAME}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&tmp)?;
    let written = f
        .write_all(mark.text().as_bytes())
        .and_then(|()| f.sync_all());
    drop(f);
    match written.and_then(|()| std::fs::rename(&tmp, dir.join(MARK_NAME))) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Whether the launcher said that the workload ended.
fn workload_ended(core: &Core) -> bool {
    core.status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last
        .contains_key("ended")
}

/// Watches the deadline: at it, the mark and the stop.
pub async fn watch(core: Arc<Core>) {
    let mut rx = core.deadline.changed.subscribe();
    loop {
        let wait = match core.deadline.pending() {
            Some(at) => Duration::from_millis(at.saturating_sub(boot_ms())).min(LOOK_AGAIN),
            None => Duration::from_secs(3600),
        };
        tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = rx.changed() => if r.is_err() { return },
            _ = tokio::time::sleep(wait) => {}
        }
        if core.deadline.take_came() {
            came(&core).await;
            return;
        }
    }
}

/// Writes the mark in the agent's directory, if it has one.
async fn mark(core: &Arc<Core>, mark: Option<Mark>) {
    let Some(dir) = core.cfg.log_dir.clone() else {
        return;
    };
    let done = tokio::task::spawn_blocking(move || match mark {
        Some(m) => write_mark(&dir, &m),
        None => match std::fs::remove_file(dir.join(MARK_NAME)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    })
    .await;
    if !matches!(done, Ok(Ok(()))) {
        eprintln!("openseat-agent: the deadline's mark could not be written");
    }
}

/// The deadline came: the mark, then the stop, sent again until the
/// launcher answers (C36, C53).
async fn came(core: &Arc<Core>) {
    if workload_ended(core) {
        // Its end is its own: nothing to mark or stop.
        return;
    }
    let mut stopping = Mark {
        wall_ms: wall_ms(),
        boot_ms: boot_ms(),
        stopped: false,
    };
    mark(core, Some(stopping.clone())).await;
    eprintln!("openseat-agent: the deadline came with no confirmation; the workload is stopped");
    loop {
        if core.shutdown.is_cancelled() {
            return;
        }
        match core.launcher.stop_own(STOP_GRACE_MS).await {
            Ok(r) if r.term_sent || r.kill_sent => {
                stopping.stopped = true;
                mark(core, Some(stopping)).await;
                return;
            }
            // Never started: the environment was not handed over, and the
            // launcher ends without starting it (its exit is that of a
            // `TERM`). The deadline ended it: the mark stays, stopped, so
            // that the Hub reads the deadline's end and the run is tried
            // again.
            Ok(r) if r.ended && !core.launcher.env_handed() => {
                stopping.stopped = true;
                mark(core, Some(stopping)).await;
                return;
            }
            // It had ended already: its end is its own.
            Ok(r) if r.ended => {
                mark(core, None).await;
                return;
            }
            // Nothing sent and not ended (a signal refused), or no answer:
            // again, while there is a launcher or one may still connect.
            Ok(_) | Err(_) => {
                if core.launcher.gone() {
                    // The launcher went (the agent accepts one): the pod's
                    // workload has ended with it; the mark stays stopping.
                    return;
                }
                core.launcher.wait_connected(STOP_AGAIN).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delay_after_the_stamp_is_not_added_to_the_deadline() {
        let b = Baseline::default();
        // The hello: the agent's clock is 1000 ms ahead, and it took 5 ms.
        assert_eq!(b.sample(10_000, 11_005), 1_005);
        // A confirmation that came at once.
        assert_eq!(b.sample(20_000, 21_010), 1_005);
        assert_eq!(deadline_of(20_000, 60_000, 1_005), 81_005);
        // One held back 5 minutes: its deadline is the Hub's, not later.
        let late = b.sample(30_000, 31_005 + 300_000);
        assert_eq!(late, 1_005);
        assert_eq!(deadline_of(30_000, 60_000, late), 91_005);
        // A faster message lowers the baseline.
        assert_eq!(b.sample(40_000, 41_001), 1_001);
        assert_eq!(deadline_of(0, 0, -5), 0);
    }

    #[test]
    fn a_mark_is_read_as_written() {
        for stopped in [false, true] {
            let m = Mark {
                wall_ms: 7,
                boot_ms: 9,
                stopped,
            };
            assert_eq!(read_mark(&m.text()), Some(m));
        }
        assert_eq!(read_mark(r#"{"wall_ms": 1, "boot_ms": 2}"#), None);
    }
}
