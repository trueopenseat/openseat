//! `openseat-helper watch-disk BYTES DIRECTORY... -- COMMAND [ARGUMENT]...`:
//! runs a command of a Rust build and stops it when the directories it
//! writes to (the build's scratch directory and the environment) hold more
//! than the limit together (`builds.rust.disk`), or when the disk they are
//! on is nearly full.
//!
//! It runs inside the build's unit, as the build's user. The command runs
//! in a process group of its own, which is ended when it is stopped. A
//! command that starts a process of its own group, or one that leaves one
//! behind, is not reached by this: on `systemd` the unit's stop ends every
//! process of the unit's control group. The measure is a soft limit: the
//! size is taken every 15 seconds, so a build may pass the limit a little
//! before it is stopped. A directory the build's user cannot read counts as
//! over the limit, because what it holds cannot be measured. The free-space
//! check ([`reserve_for`]: 1 GiB or 5 % of the disk, whichever is smaller)
//! also catches files that were deleted and are still open.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub use openseat_types::helper_protocol::DISK_LIMIT_STATUS;

/// How often the scratch directory is measured.
pub const INTERVAL: Duration = Duration::from_secs(15);

/// The status when the command could not be run.
const NOT_RUN: u8 = 126;

/// The most free space the check asks for: one GiB.
pub const MAX_RESERVE: u64 = 1 << 30;

/// The free space below which a build is stopped: 1 GiB or 5 % of the
/// disk, whichever is smaller.
pub fn reserve_for(total: u64) -> u64 {
    MAX_RESERVE.min(total / 20)
}

/// The free bytes and the total of the disk `dir` is on.
#[allow(clippy::useless_conversion)] // the field is not a `u64` on every platform
fn disk_of(dir: &Path) -> Option<(u64, u64)> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    let unit = u64::from(stat.f_frsize);
    Some((
        stat.f_bavail.saturating_mul(unit),
        stat.f_blocks.saturating_mul(unit),
    ))
}

/// The reserve for the disk `dir` is on.
pub fn default_reserve(dir: &Path) -> u64 {
    disk_of(dir).map_or(MAX_RESERVE, |(_, total)| reserve_for(total))
}

/// The size of every file beneath `dir`, in bytes on the disk
/// (`st_blocks * 512`). Links are not followed, and nothing on another
/// file system is counted. A directory that may not be opened or read
/// counts as `u64::MAX`: what it holds cannot be measured.
pub fn measure_tree(dir: &Path) -> u64 {
    measure_with(dir, &|path| {
        std::fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect()
    })
}

/// [`measure_tree`] with the reading of a directory given, for tests.
fn measure_with(dir: &Path, list: &dyn Fn(&Path) -> std::io::Result<Vec<PathBuf>>) -> u64 {
    let denied = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
    let root = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if denied(&e) => return u64::MAX,
        Err(_) => return 0,
    };
    let device = root.dev();
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let entries = match list(&path) {
            Ok(entries) => entries,
            Err(e) if denied(&e) => return u64::MAX,
            Err(_) => continue,
        };
        for entry in entries {
            let meta = match std::fs::symlink_metadata(&entry) {
                Ok(meta) => meta,
                Err(e) if denied(&e) => return u64::MAX,
                Err(_) => continue,
            };
            if meta.dev() != device {
                continue;
            }
            total = total.saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() {
                pending.push(entry);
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

/// Runs `argv`, measuring `dirs` together every `interval`. Returns the
/// status to end with: the command's own (a signal is `128 + n`), `126`
/// when it could not be run, and [`DISK_LIMIT_STATUS`] when it was stopped
/// for writing more than `limit` bytes, or because the disk of the first
/// directory had less than `reserve` bytes free.
pub fn watch_disk(
    dirs: &[PathBuf],
    limit: u64,
    reserve: u64,
    interval: Duration,
    argv: &[OsString],
) -> u8 {
    let measure = || {
        dirs.iter()
            .fold(0u64, |sum, dir| sum.saturating_add(measure_tree(dir)))
    };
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
            let size = measure();
            peak = peak.max(size);
            let full = dirs
                .first()
                .and_then(|dir| disk_of(dir))
                .is_some_and(|(free, _)| free < reserve);
            if size > limit || full {
                if full {
                    eprintln!(
                        "openseat: the disk has less than {} MiB free; the build is stopped",
                        reserve >> 20
                    );
                } else if size == u64::MAX {
                    eprintln!(
                        "openseat: a directory of the build cannot be read, so its size is \
                         not known; the build is stopped"
                    );
                } else {
                    eprintln!(
                        "openseat: the build wrote more than {} GiB (builds.rust.disk); it is \
                         stopped",
                        gib(limit)
                    );
                }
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
    peak = peak.max(measure());
    eprintln!("openseat: peak scratch {peak}");
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, dirs: &[&Path]) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec!["/bin/sh".into(), "-c".into(), script.into()];
        argv.extend(dirs.iter().map(|d| d.as_os_str().to_owned()));
        argv
    }

    fn paths(dirs: &[&Path]) -> Vec<PathBuf> {
        dirs.iter().map(|d| d.to_path_buf()).collect()
    }

    const STEP: Duration = Duration::from_millis(50);

    #[test]
    fn a_command_that_writes_past_the_limit_is_stopped_with_the_disk_status() {
        let dir = tempfile::tempdir().unwrap();
        let script = "head -c 4000000 /dev/zero > \"$0/big\"; sleep 5";
        let started = Instant::now();
        let status = watch_disk(
            &paths(&[dir.path()]),
            1 << 20,
            0,
            STEP,
            &sh(script, &[dir.path()]),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Within the limit, the command's own status.
        let dir = tempfile::tempdir().unwrap();
        let run = |script: &str| {
            watch_disk(
                &paths(&[dir.path()]),
                16 << 20,
                0,
                STEP,
                &sh(script, &[dir.path()]),
            )
        };
        assert_eq!(run("head -c 4000000 /dev/zero > \"$0/big\"; sleep 0.2"), 0);
        assert_eq!(run("exit 7"), 7);
        assert_eq!(run("kill -TERM $$"), 128 + 15);
        let missing = ["/nonexistent/program".into()];
        assert_eq!(
            watch_disk(&paths(&[dir.path()]), 1, 0, STEP, &missing),
            NOT_RUN
        );
    }

    #[test]
    fn a_file_written_under_the_environment_is_counted_with_the_scratch() {
        let scratch = tempfile::tempdir().unwrap();
        let env = tempfile::tempdir().unwrap();
        // 3 MB in each: under 4 MB alone, over it together.
        let script = "head -c 3000000 /dev/zero > \"$0/a\"; head -c 3000000 /dev/zero > \"$1/b\"; \
                      sleep 5";
        let status = watch_disk(
            &paths(&[scratch.path(), env.path()]),
            4_000_000,
            0,
            STEP,
            &sh(script, &[scratch.path(), env.path()]),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        // Only the environment is written, and it is over the limit alone.
        let status = watch_disk(
            &paths(&[scratch.path(), env.path()]),
            2_000_000,
            0,
            STEP,
            &sh(
                "head -c 4000000 /dev/zero > \"$1/c\"; sleep 5",
                &[scratch.path(), env.path()],
            ),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
    }

    #[test]
    fn a_directory_that_cannot_be_read_is_over_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("closed")).unwrap();
        // A reader that is denied one directory, as a build user is for
        // another user's: measured as everything.
        let deny = |path: &Path| -> std::io::Result<Vec<PathBuf>> {
            if path.ends_with("closed") {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            std::fs::read_dir(path)?
                .map(|entry| entry.map(|e| e.path()))
                .collect()
        };
        assert_eq!(measure_with(dir.path(), &deny), u64::MAX);
        assert!(measure_tree(dir.path()) < u64::MAX);
        // A real directory the user may not open, where that is not root.
        if !rustix::process::getuid().is_root() {
            use std::os::unix::fs::PermissionsExt;
            let closed = dir.path().join("closed");
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o0)).unwrap();
            assert_eq!(measure_tree(dir.path()), u64::MAX);
            // So the command is stopped by the check, with the disk status.
            let status = watch_disk(
                &paths(&[dir.path()]),
                u64::MAX - 1,
                0,
                STEP,
                &sh("sleep 5", &[dir.path()]),
            );
            assert_eq!(status, DISK_LIMIT_STATUS);
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let denied = |path: &Path| -> std::io::Result<Vec<PathBuf>> {
            let _ = path;
            Err(std::io::ErrorKind::PermissionDenied.into())
        };
        assert_eq!(measure_with(dir.path(), &denied), u64::MAX);
    }

    #[test]
    fn a_disk_nearly_full_stops_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        // A reserve no disk has free.
        let status = watch_disk(
            &paths(&[dir.path()]),
            u64::MAX - 1,
            u64::MAX,
            STEP,
            &sh("sleep 5", &[dir.path()]),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(reserve_for(100 << 30), 1 << 30);
        assert_eq!(reserve_for(10 << 30), (10 << 30) / 20);
        assert!(default_reserve(dir.path()) > 0);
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
