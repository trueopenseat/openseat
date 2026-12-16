//! The moving deadline that the agent holds on its own clock (stage 6,
//! piece 6.3-B; C36, C53).
//!
//! The Hub and the agent are on different machines, so the Hub sends
//! *what is left* and the agent counts it on its own clock that counts
//! from boot and through a suspension (`CLOCK_BOOTTIME`). Each accepted
//! confirmation (`confirm_run` for a run's pod, `confirm_instance` for an
//! instance's) sets the deadline to now plus what is left; the Hub sends
//! one only after its own heartbeat succeeded, so a Hub out of contact
//! stops moving it. A pod holds the deadline of one workload: the first
//! confirmation binds it to that run (or to the instance), and any other
//! is refused.
//!
//! When the deadline comes and the launcher has not said that the
//! workload ended, the agent writes the mark [`MARK_NAME`] in its own
//! directory (the log directory, which only the agent's container
//! mounts, so the application cannot make or remove it) and then tells
//! the launcher to stop the workload: `TERM`, then `KILL` after
//! [`STOP_GRACE_MS`]. The mark names the time of day of the deadline on
//! the node's clock, which is the clock the cluster reports the
//! container's end by, so the Hub tells a workload that ended by itself
//! before the deadline from one the deadline ended. A confirmation after
//! the deadline came is refused with [`ERR_DEADLINE_CAME`]: the workload
//! is being stopped and nothing holds a deadline any more.

use crate::core::Core;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The name of the mark in the agent's directory.
pub const MARK_NAME: &str = "deadline";

/// What the launcher is given between `TERM` and `KILL` (S4 C111).
pub const STOP_GRACE_MS: u64 = 5_000;

/// The answer to a confirmation that came after the deadline.
pub const ERR_DEADLINE_CAME: &str = "agent.deadline_came";

/// The most a mark holds that is read.
pub const MARK_MOST: usize = 4096;

/// The longest the watch sleeps before it reads the clock from boot again:
/// the runtime's timers count on the monotonic clock, which stops while
/// the machine is suspended.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// The mark: when the deadline came, as a time of day on the node's clock
/// (milliseconds since the epoch) and on the agent's clock from boot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub wall_ms: i64,
    pub boot_ms: u64,
}

/// Reads a mark's text.
pub fn read_mark(text: &str) -> Option<Mark> {
    let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    Some(Mark {
        wall_ms: v.get("wall_ms")?.as_i64()?,
        boot_ms: v.get("boot_ms")?.as_u64()?,
    })
}

impl Mark {
    /// The mark's text.
    pub fn text(&self) -> String {
        serde_json::json!({"wall_ms": self.wall_ms, "boot_ms": self.boot_ms}).to_string()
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
    /// Sets the deadline of `target` to now plus `left_ms` on the clock
    /// from boot, and gives it.
    pub fn confirm(&self, target: Target, left_ms: u64) -> Result<u64, ConfirmError> {
        let mut h = self.held.lock().unwrap_or_else(|e| e.into_inner());
        if h.came {
            return Err(ConfirmError::Came);
        }
        if h.target.as_ref().is_some_and(|t| *t != target) {
            return Err(ConfirmError::Other);
        }
        let at = boot_ms().saturating_add(left_ms);
        h.target = Some(target);
        h.at = Some(at);
        drop(h);
        self.changed.send_modify(|n| *n += 1);
        Ok(at)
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

/// Watches the deadline: at it, the mark, then the stop.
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
        if !core.deadline.take_came() {
            continue;
        }
        if workload_ended(&core) {
            // Its end is its own: nothing to mark or stop.
            return;
        }
        came(&core).await;
        return;
    }
}

/// The deadline came: the mark, then the stop (C36, C53).
async fn came(core: &Arc<Core>) {
    let mark = Mark {
        wall_ms: wall_ms(),
        boot_ms: boot_ms(),
    };
    if let Some(dir) = core.cfg.log_dir.clone() {
        let written = tokio::task::spawn_blocking(move || write_mark(&dir, &mark)).await;
        if !matches!(written, Ok(Ok(()))) {
            eprintln!("openseat-agent: the deadline's mark could not be written");
        }
    }
    eprintln!("openseat-agent: the deadline came with no confirmation; the workload is stopped");
    // Its own token: the stop belongs to no connection, and is sent
    // whatever connection comes or goes.
    let token = CancellationToken::new();
    let epoch = core.highest_epoch();
    let _ = core.launcher.stop(core, epoch, &token, STOP_GRACE_MS).await;
}
