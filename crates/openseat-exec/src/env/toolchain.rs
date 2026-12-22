//! Rust toolchains the operator lists in `[[interpreters.rust]]` (RS2).
//!
//! A toolchain is named by its own `cargo`, with `rustc` beside it. A rustup
//! proxy is refused: it is one program under many names, and it would fetch
//! and choose a toolchain when it runs, which a build must never do.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What `cargo -V` and `rustc -vV` say about a listed toolchain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    /// The version text the operator listed. `probe` leaves it empty; the
    /// caller that knows the entry fills it.
    pub listed: String,
    pub cargo: PathBuf,
    pub rustc: PathBuf,
    /// The directory a build unit is shown: see [`toolchain_root`].
    pub root: PathBuf,
    /// The `release:` line of `rustc -vV`.
    pub release: String,
    /// The `commit-hash:` line.
    pub commit: String,
    /// The `host:` line.
    pub host: String,
    /// The whole output of `rustc -vV`.
    pub verbose: String,
}

/// The directory above `bin` for a `cargo` in a `bin` directory, else its
/// directory: for `/opt/rust/1.97.0/bin/cargo`, `/opt/rust/1.97.0`; for
/// `/usr/bin/cargo`, `/usr`.
pub fn toolchain_root(cargo: &Path) -> PathBuf {
    let dir = cargo.parent().unwrap_or_else(|| Path::new("/"));
    if dir.file_name().is_some_and(|n| n == "bin") {
        dir.parent().unwrap_or(dir).to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// Whether `cargo` is a rustup proxy. A rustup home's `bin` holds one
/// program under many names (`cargo`, `rustc`, `rustup`); a toolchain's
/// `bin` does not.
pub fn is_rustup_proxy(cargo: &Path) -> bool {
    if let Ok(real) = std::fs::canonicalize(cargo)
        && real
            .file_name()
            .is_some_and(|n| n == "rustup" || n == "rustup-init")
    {
        return true;
    }
    let rustc = cargo.with_file_name("rustc");
    let (Ok(a), Ok(b)) = (std::fs::metadata(cargo), std::fs::metadata(&rustc)) else {
        return false;
    };
    if a.dev() == b.dev() && a.ino() == b.ino() {
        return true;
    }
    a.len() == b.len() && sha256_of(cargo).is_some_and(|x| Some(x) == sha256_of(&rustc))
}

fn sha256_of(path: &Path) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    Some(hash.finalize().into())
}

/// Ask a toolchain what it is, by its own programs, with an empty
/// environment.
pub fn probe(cargo: &Path) -> Result<Toolchain, String> {
    if is_rustup_proxy(cargo) {
        return Err(format!(
            "{} is a rustup proxy, not a toolchain's own cargo; name <toolchain>/bin/cargo",
            cargo.display()
        ));
    }
    let rustc = cargo.with_file_name("rustc");
    let cargo_says = run(cargo, &["-V"])?;
    if !cargo_says.starts_with("cargo ") {
        return Err(format!("{} -V does not say `cargo`", cargo.display()));
    }
    let verbose = run(&rustc, &["-vV"])?;
    let line = |name: &str| {
        verbose
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .map(|v| v.trim().to_owned())
    };
    let release = line("release:")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{} -vV gives no release line", rustc.display()))?;
    let host = line("host:")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{} -vV gives no host line", rustc.display()))?;
    Ok(Toolchain {
        listed: String::new(),
        cargo: cargo.to_path_buf(),
        rustc,
        root: toolchain_root(cargo),
        release,
        commit: line("commit-hash:").unwrap_or_default(),
        host,
        verbose,
    })
}

/// How long `cargo -V` and `rustc -vV` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most a probe reads from a program.
const PROBE_OUTPUT_MAX: u64 = 64 * 1024;

fn run(program: &Path, args: &[&str]) -> Result<String, String> {
    run_within(program, args, PROBE_TIMEOUT)
}

/// Runs a program with an empty environment from `/`, and reads at most
/// [`PROBE_OUTPUT_MAX`] bytes of its output. A program that takes longer
/// than `limit`, or says more, is killed.
fn run_within(program: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    let shown = program.display();
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .current_dir("/")
        // Its own process group, so that a kill reaches what it started.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{shown} does not run: {}", e.kind()))?;
    let stdout = child.stdout.take();
    let flooded = Arc::new(AtomicBool::new(false));
    let flag = flooded.clone();
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(out) = stdout {
            let _ = out.take(PROBE_OUTPUT_MAX + 1).read_to_end(&mut text);
        }
        if text.len() as u64 > PROBE_OUTPUT_MAX {
            flag.store(true, Ordering::SeqCst);
        }
        text
    });
    let started = Instant::now();
    let group = rustix::process::Pid::from_raw(child.id() as i32);
    let (status, group_ended) = loop {
        // The end is looked at without reaping the child: until it is
        // reaped its process id is its own, so the group below is certainly
        // the program's and not a new process's of the same number.
        let ended = match group {
            Some(pid) => matches!(
                rustix::process::waitid(
                    rustix::process::WaitId::Pid(pid),
                    rustix::process::WaitIdOptions::EXITED
                        | rustix::process::WaitIdOptions::NOHANG
                        | rustix::process::WaitIdOptions::NOWAIT,
                ),
                Ok(Some(_))
            ),
            None => false,
        };
        if ended {
            // Whatever the program started and left behind may hold its
            // output open: the group is ended first, then the child reaped.
            if let Some(pid) = group {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            match child.wait() {
                Ok(status) => break (status, true),
                Err(e) => return Err(format!("{shown} cannot be waited for: {}", e.kind())),
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break (status, false),
            Ok(None) if started.elapsed() < limit && !flooded.load(Ordering::SeqCst) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                if let Some(group) = rustix::process::Pid::from_raw(child.id() as i32) {
                    let _ =
                        rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                let text = reader.join().unwrap_or_default();
                return Err(if text.len() as u64 > PROBE_OUTPUT_MAX {
                    format!("{shown} says too much")
                } else {
                    format!(
                        "{shown} took longer than {} seconds",
                        limit.as_secs().max(1)
                    )
                });
            }
            Err(e) => return Err(format!("{shown} cannot be waited for: {}", e.kind())),
        }
    };
    // The child ended between two looks, and was reaped: the group, which
    // may hold the output open, is ended now.
    if !group_ended && let Some(pid) = group {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let text = reader.join().unwrap_or_default();
    if text.len() as u64 > PROBE_OUTPUT_MAX {
        return Err(format!("{shown} says too much"));
    }
    if !status.success() {
        return Err(format!("{shown} {} failed: {status}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// The C linker a Rust build links with.
pub fn find_linker() -> Option<PathBuf> {
    ["/usr/bin/cc", "/usr/bin/gcc", "/usr/bin/clang"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub const RUSTC_VV: &str = "rustc 1.97.0 (abc123def 2026-10-01)\nbinary: rustc\ncommit-hash: abc123def4567890abc123def4567890abc123de\ncommit-date: 2026-10-01\nhost: x86_64-unknown-linux-gnu\nrelease: 1.97.0\nLLVM version: 21.1.0\n";

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A toolchain of shell scripts at `dir/bin`.
    pub fn fake_toolchain(dir: &Path, release: &str) {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        script(
            &dir.join("bin/cargo"),
            &format!("echo 'cargo {release} (abc 2026-10-01)'"),
        );
        let verbose = RUSTC_VV.replace("1.97.0", release);
        script(
            &dir.join("bin/rustc"),
            &format!("cat <<'EOF'\n{verbose}EOF"),
        );
    }

    #[test]
    fn a_toolchain_is_probed_by_its_own_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tc");
        fake_toolchain(&dir, "1.97.0");
        let t = probe(&dir.join("bin/cargo")).unwrap();
        assert_eq!(
            (t.release.as_str(), t.host.as_str()),
            ("1.97.0", "x86_64-unknown-linux-gnu")
        );
        assert_eq!(t.commit, "abc123def4567890abc123def4567890abc123de");
        assert_eq!(t.rustc, dir.join("bin/rustc"));
        assert_eq!(t.root, dir);
        assert!(t.verbose.contains("LLVM version"));
        assert!(!is_rustup_proxy(&dir.join("bin/cargo")));
        assert!(probe(&dir.join("bin/missing")).is_err());
    }

    #[test]
    fn a_probe_that_hangs_or_says_too_much_is_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let slow = tmp.path().join("slow");
        script(&slow, "sleep 30");
        let started = Instant::now();
        let e = run_within(&slow, &[], Duration::from_millis(300)).unwrap_err();
        assert!(e.contains("took longer"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let loud = tmp.path().join("loud");
        script(&loud, "yes");
        let e = run_within(&loud, &[], Duration::from_secs(10)).unwrap_err();
        assert!(e.contains("says too much"), "{e}");
        // It runs from `/` with nothing in its environment.
        let here = tmp.path().join("here");
        script(&here, "pwd; env | wc -l");
        let said = run_within(&here, &[], Duration::from_secs(10)).unwrap();
        assert!(said.starts_with("/\n"), "{said}");
    }

    #[test]
    fn a_program_that_leaves_a_sleeper_holding_its_output_does_not_hold_the_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let forks = tmp.path().join("forks");
        script(&forks, "sleep 30 &\necho done");
        let started = Instant::now();
        let said = run_within(&forks, &[], Duration::from_secs(5)).unwrap();
        assert_eq!(said, "done\n");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_root_is_the_directory_above_bin() {
        assert_eq!(
            toolchain_root(Path::new("/usr/lib/rust-toolchains/1.97.0/bin/cargo")),
            Path::new("/usr/lib/rust-toolchains/1.97.0")
        );
        assert_eq!(
            toolchain_root(Path::new("/usr/bin/cargo")),
            Path::new("/usr")
        );
        assert_eq!(
            toolchain_root(Path::new("/opt/x/cargo")),
            Path::new("/opt/x")
        );
    }

    #[test]
    fn a_rustup_proxy_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        // Hard links of one program.
        let links = tmp.path().join("links");
        std::fs::create_dir_all(&links).unwrap();
        script(&links.join("rustup"), "echo proxy");
        std::fs::hard_link(links.join("rustup"), links.join("cargo")).unwrap();
        std::fs::hard_link(links.join("rustup"), links.join("rustc")).unwrap();
        assert!(is_rustup_proxy(&links.join("cargo")));
        let err = probe(&links.join("cargo")).unwrap_err();
        assert!(err.contains("rustup proxy"), "{err}");
        // Copies: equal contents.
        let copies = tmp.path().join("copies");
        std::fs::create_dir_all(&copies).unwrap();
        script(&copies.join("cargo"), "echo proxy");
        script(&copies.join("rustc"), "echo proxy");
        assert!(is_rustup_proxy(&copies.join("cargo")));
        // A symbolic link to a program named rustup.
        let sym = tmp.path().join("sym");
        std::fs::create_dir_all(&sym).unwrap();
        script(&sym.join("rustup"), "echo proxy");
        std::os::unix::fs::symlink("rustup", sym.join("cargo")).unwrap();
        script(&sym.join("rustc"), "echo other");
        assert!(is_rustup_proxy(&sym.join("cargo")));
        // A real layout.
        let real = tmp.path().join("real");
        fake_toolchain(&real, "1.97.0");
        assert!(!is_rustup_proxy(&real.join("bin/cargo")));
    }
}
