//! Rust toolchains the operator lists in `[[interpreters.rust]]` (RS2).
//!
//! A toolchain is named by its own `cargo`, with `rustc` beside it. A rustup
//! proxy is refused: it is one program under many names, and it would fetch
//! and choose a toolchain when it runs, which a build must never do.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// What `cargo -V` and `rustc -vV` say about a listed toolchain.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

pub(super) fn sha256_of(path: &Path) -> Option<[u8; 32]> {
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
        return Err(proxy_refused(cargo));
    }
    let cargo_says = run(cargo, &["-V"])?;
    let verbose = run(&cargo.with_file_name("rustc"), &["-vV"])?;
    toolchain_of(cargo, &cargo_says, &verbose)
}

/// Why rustup's `cargo` is not taken.
pub(crate) fn proxy_refused(cargo: &Path) -> String {
    format!(
        "{} is a rustup proxy, not a toolchain's own cargo; name <toolchain>/bin/cargo",
        cargo.display()
    )
}

/// The toolchain whose `cargo` is at `cargo`, from what its `cargo -V` and
/// the `rustc -vV` beside it printed.
pub fn toolchain_of(cargo: &Path, cargo_says: &str, verbose: &str) -> Result<Toolchain, String> {
    let rustc = cargo.with_file_name("rustc");
    if !cargo_says.starts_with("cargo ") {
        return Err(format!("{} -V does not say `cargo`", cargo.display()));
    }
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
        verbose: verbose.to_owned(),
    })
}

/// Whether `release`, as a rustc says it, is the version `listed`: `1.97` is
/// `1.97.0`. Names such as `beta` and `nightly-<date>` are not compared.
pub fn is_listed_release(listed: &str, release: &str) -> bool {
    !listed.starts_with(|c: char| c.is_ascii_digit())
        || release == listed
        || release
            .strip_prefix(listed)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// How long `cargo -V` and `rustc -vV` may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most a probe reads from each of a program's two outputs.
const PROBE_OUTPUT_MAX: usize = 64 * 1024;

fn run(program: &Path, args: &[&str]) -> Result<String, String> {
    run_within(program, args, PROBE_TIMEOUT)
}

fn run_within(program: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    run_with(program, args, limit, |_| {})
}

/// How long what a program wrote is waited for once it was ended: one that
/// left its process group may hold the output open.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// Runs a program with an empty environment from `/`, and gives its standard
/// output. A program that takes longer than `limit`, or writes more than
/// [`PROBE_OUTPUT_MAX`] bytes, is killed with its process group. Its standard
/// error is thrown away; [`run_hearing`] keeps it. `set` may give the program
/// variables and another directory.
pub(super) fn run_with(
    program: &Path,
    args: &[&str],
    limit: Duration,
    set: impl FnOnce(&mut Command),
) -> Result<String, String> {
    run_reading(program, args, limit, Stdio::null(), set).map_err(|failed| failed.why)
}

/// As [`run_with`], and a program that fails is given with what it wrote to
/// its standard error. That is read as its output is: a program that writes
/// more than [`PROBE_OUTPUT_MAX`] bytes there is killed too.
pub(super) fn run_hearing(
    program: &Path,
    args: &[&str],
    limit: Duration,
    set: impl FnOnce(&mut Command),
) -> Result<String, Failed> {
    run_reading(program, args, limit, Stdio::piped(), set)
}

/// A run that gave nothing to use.
#[derive(Debug)]
pub(super) struct Failed {
    pub why: String,
    /// The first [`PROBE_OUTPUT_MAX`] bytes of its standard error, if kept.
    pub errors: Vec<u8>,
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        let errors = Vec::new();
        Self { why, errors }
    }
}

/// One output of a program, read in a thread of its own.
struct Heard {
    text: Arc<Mutex<Vec<u8>>>,
    thread: std::thread::JoinHandle<()>,
}

impl Heard {
    /// Keeps the first [`PROBE_OUTPUT_MAX`] bytes of `from`, and says in
    /// `flooded` that there was more.
    fn new(mut from: impl Read + Send + 'static, flooded: &Arc<AtomicBool>) -> Self {
        let text = Arc::new(Mutex::new(Vec::new()));
        let (kept, flooded) = (text.clone(), flooded.clone());
        let thread = std::thread::spawn(move || {
            let mut part = [0; 8 * 1024];
            loop {
                let n = match from.read(&mut part) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                let room = PROBE_OUTPUT_MAX - kept.len();
                kept.extend_from_slice(&part[..n.min(room)]);
                if n > room {
                    flooded.store(true, Ordering::SeqCst);
                    return;
                }
            }
        });
        Self { text, thread }
    }

    /// What was read, waiting until `until` for the end of it.
    fn take(self, until: Instant) -> Vec<u8> {
        while !self.thread.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::mem::take(&mut *self.text.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn run_reading(
    program: &Path,
    args: &[&str],
    limit: Duration,
    errors: Stdio,
    set: impl FnOnce(&mut Command),
) -> Result<String, Failed> {
    let shown = program.display();
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .current_dir("/")
        // Its own process group, so that a kill reaches what it started.
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(errors);
    set(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| format!("{shown} does not run: {}", e.kind()))?;
    let flooded = Arc::new(AtomicBool::new(false));
    let output = child.stdout.take().map(|from| Heard::new(from, &flooded));
    let errors = child.stderr.take().map(|from| Heard::new(from, &flooded));
    let ended = wait_or_kill(&mut child, limit, &flooded);
    let until = Instant::now() + LAST_WORDS;
    let heard = |from: Option<Heard>| from.map(|from| from.take(until)).unwrap_or_default();
    let (output, errors) = (heard(output), heard(errors));
    let why = match ended {
        Err(e) => format!("{shown} cannot be waited for: {}", e.kind()),
        Ok(_) if flooded.load(Ordering::SeqCst) => format!("{shown} says too much"),
        Ok(None) => format!(
            "{shown} took longer than {} seconds",
            limit.as_secs().max(1)
        ),
        Ok(Some(status)) if !status.success() => {
            format!("{shown} {} failed: {status}", args.join(" "))
        }
        Ok(Some(_)) => return Ok(String::from_utf8_lossy(&output).into_owned()),
    };
    Err(Failed { why, errors })
}

/// Waits for a program that leads its own process group, and ends the group:
/// when the program ended, after `limit`, or once it is `flooded`. `None`: it
/// did not end by itself.
fn wait_or_kill(
    child: &mut Child,
    limit: Duration,
    flooded: &AtomicBool,
) -> std::io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    let Some(group) = rustix::process::Pid::from_raw(child.id() as i32) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(std::io::ErrorKind::NotFound.into());
    };
    let kill = || {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    };
    loop {
        // The end is looked at without reaping the child: until it is
        // reaped its process id is its own, so the group below is certainly
        // the program's and not a new process's of the same number.
        let ended = match rustix::process::waitid(
            rustix::process::WaitId::Pid(group),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOHANG
                | rustix::process::WaitIdOptions::NOWAIT,
        ) {
            Ok(seen) => seen.is_some(),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => {
                kill();
                let _ = child.wait();
                return Err(e.into());
            }
        };
        if ended || started.elapsed() >= limit || flooded.load(Ordering::SeqCst) {
            // Whatever the program started and left behind may hold its
            // output open: the group is ended first, then the child reaped.
            kill();
            let status = child.wait()?;
            return Ok(ended.then_some(status));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Where the C linker of a Rust build may be, the first choice first.
pub const LINKERS: [&str; 3] = ["/usr/bin/cc", "/usr/bin/gcc", "/usr/bin/clang"];

/// The C linker a Rust build links with.
pub fn find_linker() -> Option<PathBuf> {
    LINKERS.iter().map(PathBuf::from).find(|p| p.exists())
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

    /// A program in a session of its own is not ended with the group.
    #[test]
    fn one_that_left_the_group_with_the_output_does_not_hold_the_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let leaves = tmp.path().join("leaves");
        script(
            &leaves,
            "/usr/bin/setsid /bin/sleep 8 &\n/bin/sleep 0.3\necho done",
        );
        let started = Instant::now();
        let said = run_within(&leaves, &[], Duration::from_secs(5)).unwrap();
        assert_eq!(said, "done\n");
        assert!(started.elapsed() < Duration::from_secs(6));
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
