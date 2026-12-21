//! `openseat-helper watch-disk DIRECTORY BYTES -- COMMAND [ARGUMENT]...`:
//! runs a command of a Rust build and stops it when the build's scratch
//! directory holds more than the limit (`builds.rust.disk`).
//!
//! It runs inside the build's unit, as the build's user. The command runs
//! in a process group of its own, so that the end reaches its children
//! too. The measure is a soft limit: the size is taken every 15 seconds,
//! so a build may pass the limit a little before it is stopped.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

pub use openseat_types::helper_protocol::DISK_LIMIT_STATUS;

/// How often the scratch directory is measured.
pub const INTERVAL: Duration = Duration::from_secs(15);

/// The status when the command could not be run.
const NOT_RUN: u8 = 126;

/// The size of every file beneath `dir`, in bytes on the disk
/// (`st_blocks * 512`). Links are not followed, and nothing on another
/// file system is counted.
pub fn measure_tree(dir: &Path) -> u64 {
    let Ok(root) = std::fs::symlink_metadata(dir) else {
        return 0;
    };
    let device = root.dev();
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.dev() != device {
                continue;
            }
            total = total.saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    total
}

/// The limit as the message says it, in GiB.
fn gib(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes.is_multiple_of(GIB) {
        (bytes / GIB).to_string()
    } else {
        format!("{:.1}", bytes as f64 / GIB as f64)
    }
}

/// Runs `argv`, measuring `dir` every `interval`. Returns the status to
/// end with: the command's own (a signal is `128 + n`), `126` when it
/// could not be run, and [`DISK_LIMIT_STATUS`] when it was stopped for
/// writing more than `limit` bytes.
pub fn watch_disk(dir: &Path, limit: u64, interval: Duration, argv: &[OsString]) -> u8 {
    let Some((program, arguments)) = argv.split_first() else {
        eprintln!("openseat-helper: `watch-disk` needs a command");
        return 2;
    };
    let mut child = match Command::new(program)
        .args(arguments)
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            eprintln!(
                "openseat-helper: cannot run `{}`: {e}",
                Path::new(program).display()
            );
            return NOT_RUN;
        }
    };
    let group = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let mut peak = 0u64;
    let mut next = Instant::now() + interval;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break status
                    .code()
                    .map(|c| u8::try_from(c & 0xff).unwrap_or(1))
                    .or_else(|| {
                        status
                            .signal()
                            .map(|n| u8::try_from(128 + n).unwrap_or(255))
                    })
                    .unwrap_or(1);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("openseat-helper: cannot wait for the command: {e}");
                break 1;
            }
        }
        if Instant::now() >= next {
            next = Instant::now() + interval;
            let size = measure_tree(dir);
            peak = peak.max(size);
            if size > limit {
                eprintln!(
                    "openseat: the build wrote more than {} GiB (builds.rust.disk); it is stopped",
                    gib(limit)
                );
                if let Some(pid) = group {
                    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("openseat: peak scratch {peak}");
                return DISK_LIMIT_STATUS;
            }
        }
        std::thread::sleep(Duration::from_millis(10).min(interval));
    };
    peak = peak.max(measure_tree(dir));
    eprintln!("openseat: peak scratch {peak}");
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, dir: &Path) -> Vec<OsString> {
        vec![
            "/bin/sh".into(),
            "-c".into(),
            script.into(),
            dir.as_os_str().to_owned(),
        ]
    }

    #[test]
    fn a_command_that_writes_past_the_limit_is_stopped_with_the_disk_status() {
        let dir = tempfile::tempdir().unwrap();
        let script = "head -c 4000000 /dev/zero > \"$0/big\"; sleep 5";
        let started = Instant::now();
        let status = watch_disk(
            dir.path(),
            1 << 20,
            Duration::from_millis(50),
            &sh(script, dir.path()),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Within the limit, the command's own status.
        let dir = tempfile::tempdir().unwrap();
        let status = watch_disk(
            dir.path(),
            16 << 20,
            Duration::from_millis(50),
            &sh(
                "head -c 4000000 /dev/zero > \"$0/big\"; sleep 0.2",
                dir.path(),
            ),
        );
        assert_eq!(status, 0);
        let status = watch_disk(
            dir.path(),
            16 << 20,
            Duration::from_millis(50),
            &sh("exit 7", dir.path()),
        );
        assert_eq!(status, 7);
        let status = watch_disk(
            dir.path(),
            16 << 20,
            Duration::from_millis(50),
            &sh("kill -TERM $$", dir.path()),
        );
        assert_eq!(status, 128 + 15);
        let missing = ["/nonexistent/program".into()];
        assert_eq!(
            watch_disk(dir.path(), 1, Duration::from_millis(50), &missing),
            NOT_RUN
        );
    }

    #[test]
    fn the_measure_counts_blocks_and_not_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![1u8; 100_000]).unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/b"), vec![1u8; 100_000]).unwrap();
        std::os::unix::fs::symlink("/usr", dir.path().join("link")).unwrap();
        let size = measure_tree(dir.path());
        assert!((200_000..400_000).contains(&size), "{size}");
    }
}
