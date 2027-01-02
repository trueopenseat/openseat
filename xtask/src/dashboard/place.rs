//! The directory of a build, the copy of the sources in it, and the
//! environment of every program that runs there.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The one place. Every user may make it, without root, on any Linux; it is on
/// a disk, unlike `/tmp` on many systems.
pub const FIXED: &str = "/var/tmp/openseat-dashboard";

/// What of the repository the build reads. The TypeScript is not among it.
pub const INPUTS: &[&str] = &[
    "Cargo.toml",
    "rust-toolchain.toml",
    "crates/openseat-types",
    "dashboard/Cargo.toml",
    "dashboard/Cargo.lock",
    "dashboard/rust-toolchain.toml",
    "dashboard/tools.toml",
    "dashboard/core",
    "dashboard/app",
    "dashboard/static/rust.html",
    "dashboard/static/theme-init.js",
];

/// The variables of the caller that the programs of `--fetch` get: how to
/// reach the network, and which certificates to trust. None can turn a check
/// off.
pub const NETWORK_NAMES: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    "CARGO_HTTP_PROXY",
    "CARGO_HTTP_CAINFO",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceKind {
    /// [`FIXED`]: what is built there may be committed.
    One,
    Elsewhere,
}

/// A directory that belongs to this build until it is dropped.
#[derive(Debug)]
pub struct Place {
    pub root: PathBuf,
    pub kind: PlaceKind,
    _lock: File,
}

impl Place {
    /// The copy of the repository.
    pub fn sources(&self) -> PathBuf {
        self.root.join("src")
    }

    pub fn cargo_home(&self) -> PathBuf {
        self.root.join("cargo")
    }

    pub fn target(&self) -> PathBuf {
        self.root.join("target")
    }

    pub fn tools(&self) -> PathBuf {
        self.root.join("tools")
    }

    /// The toolchain `name`, such as `1.97.0-x86_64-unknown-linux-gnu`.
    pub fn toolchain(&self, name: &str) -> PathBuf {
        self.root.join("rustup/toolchains").join(name)
    }
}

/// Opens the place `root` for this user alone, and waits while another build is
/// in it.
pub fn open_place(root: &Path) -> Result<Place, String> {
    let shown = root.display();
    match std::fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("cannot make {shown}: {e}")),
    }
    let found = std::fs::symlink_metadata(root).map_err(|e| format!("{shown}: {e}"))?;
    if !found.is_dir() {
        return Err(format!("{shown} is a link or a file; remove it"));
    }
    let me = rustix::process::geteuid().as_raw();
    may_use(root, found.uid(), me, found.mode())?;
    let kind = if root == Path::new(FIXED) {
        PlaceKind::One
    } else {
        PlaceKind::Elsewhere
    };
    for problem in configurations_above(root) {
        eprintln!("dashboard: {problem}");
    }
    locked(root, kind)
}

/// Whether the user `me` may build in a directory of `owner` with `mode`.
pub fn may_use(root: &Path, owner: u32, me: u32, mode: u32) -> Result<(), String> {
    let shown = root.display();
    if owner != me {
        return Err(format!(
            "{shown} belongs to {}, who could change the build; that user has to remove it",
            user(owner)
        ));
    }
    if mode & 0o077 != 0 {
        return Err(format!(
            "other users may open {shown}: remove it, or `chmod 700` it if nobody else wrote there"
        ));
    }
    Ok(())
}

/// A user as a message names it: the name in the system's list, and the number.
fn user(number: u32) -> String {
    let list = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let name = list.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)?.parse() == Ok(number)).then_some(name)
    });
    match name {
        Some(name) => format!("the user {name} ({number})"),
        None => format!("the user with the number {number}"),
    }
}

/// Opens a directory of the repository for a build that is only a try.
pub fn open_elsewhere(root: &Path) -> Result<Place, String> {
    locked(root, PlaceKind::Elsewhere)
}

fn locked(root: &Path, kind: PlaceKind) -> Result<Place, String> {
    let path = root.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            eprintln!("dashboard: another build is in {}; waiting", root.display());
            file.lock()
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Err(TryLockError::Error(e)) => return Err(format!("{}: {e}", path.display())),
    }
    for name in ["src", "cargo", "rustup", "tools", "target", "home"] {
        let dir = root.join(name);
        if dir.is_symlink() {
            return Err(format!("{} is a link; remove it", dir.display()));
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let place = Place {
        root: root.to_owned(),
        kind,
        _lock: file,
    };
    refuse_configuration(&place)?;
    Ok(place)
}

/// Cargo reads a configuration in its home, in the directory it runs in and in
/// each one above, and one can name another compiler. Our Cargo runs in `/`,
/// so that nobody can add one above while it runs. One that is already there,
/// in the place or in `/`, is refused; for the rest see
/// [`configurations_above`].
pub fn refuse_configuration(place: &Place) -> Result<(), String> {
    let workspace = place.sources().join("dashboard");
    let inside = workspace
        .ancestors()
        .filter(|dir| dir.starts_with(&place.root) || *dir == Path::new("/"));
    let dirs = inside
        .map(|dir| dir.join(".cargo"))
        .chain([place.cargo_home()]);
    match configurations(dirs).first() {
        None => Ok(()),
        Some(file) => Err(format!("{file} would change the build; remove it")),
    }
}

/// What to say of the configurations between `/` and the place. Our Cargo does
/// not read them, but Cargo that a person runs in the copy would.
pub fn configurations_above(root: &Path) -> Vec<String> {
    let dirs = root.ancestors().skip(1);
    let dirs = dirs.filter(|dir| *dir != Path::new("/"));
    configurations(dirs.map(|dir| dir.join(".cargo")))
        .iter()
        .map(|file| format!("{file} is not read here, but by Cargo that you run in the copy"))
        .collect()
}

/// The configurations in `dirs`, each with its owner.
fn configurations(dirs: impl Iterator<Item = PathBuf>) -> Vec<String> {
    dirs.flat_map(|dir| [dir.join("config"), dir.join("config.toml")])
        .filter_map(|file| {
            let found = file.symlink_metadata().ok()?;
            Some(format!("{} of {}", file.display(), user(found.uid())))
        })
        .collect()
}

/// Copies [`INPUTS`] of `repo` into the place, and removes what is there and
/// not among them. A file whose content is the same is left alone, so that
/// Cargo does not compile it again. Returns the files, sorted.
pub fn copy_inputs(repo: &Path, place: &Place) -> Result<Vec<PathBuf>, String> {
    let mut files = BTreeSet::new();
    for input in INPUTS {
        let input = Path::new(input);
        if let Some(link) = input.ancestors().find(|p| repo.join(p).is_symlink())
            && link != Path::new("")
        {
            return Err(format!(
                "{} is a link or no file",
                repo.join(link).display()
            ));
        }
        gather(repo, input, &mut files)?;
    }
    let sources = place.sources();
    let failed = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    forget(&sources, Path::new(""), &files)?;
    for file in &files {
        let (from, to) = (repo.join(file), sources.join(file));
        let bytes = std::fs::read(&from).map_err(|e| failed(&from, e))?;
        if std::fs::read(&to).is_ok_and(|there| there == bytes) {
            continue;
        }
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(|e| failed(dir, e))?;
        }
        std::fs::write(&to, bytes).map_err(|e| failed(&to, e))?;
    }
    Ok(files.into_iter().collect())
}

fn gather(repo: &Path, path: &Path, files: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let full = repo.join(path);
    let failed = |e: std::io::Error| format!("{}: {e}", full.display());
    let found = std::fs::symlink_metadata(&full).map_err(failed)?;
    if found.is_dir() {
        for entry in std::fs::read_dir(&full).map_err(failed)? {
            gather(repo, &path.join(entry.map_err(failed)?.file_name()), files)?;
        }
    } else if found.is_file() {
        files.insert(path.to_owned());
    } else {
        return Err(format!("{} is a link or no file", full.display()));
    }
    Ok(())
}

/// Removes what is under `path` of the copy and is not one of `files`.
fn forget(sources: &Path, path: &Path, files: &BTreeSet<PathBuf>) -> Result<(), String> {
    let full = sources.join(path);
    let failed = |e: std::io::Error| format!("{}: {e}", full.display());
    for entry in std::fs::read_dir(&full).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let name = path.join(entry.file_name());
        // Not through a link: it is removed, whatever it leads to.
        if entry.file_type().map_err(failed)?.is_dir() {
            if files.iter().any(|f| f.starts_with(&name) && *f != name) {
                forget(sources, &name, files)?;
            } else {
                std::fs::remove_dir_all(entry.path()).map_err(failed)?;
            }
        } else if !files.contains(&name) || !entry.file_type().map_err(failed)?.is_file() {
            std::fs::remove_file(entry.path()).map_err(failed)?;
        }
    }
    Ok(())
}

/// A program of the build: in `/`, with an environment of these names and no
/// others. What the caller has set does not reach it.
pub fn command(place: &Place, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir("/")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", place.root.join("home"))
        .env("CARGO_HOME", place.cargo_home())
        .env("RUSTUP_HOME", place.root.join("rustup"))
        .env("CARGO_TARGET_DIR", place.target())
        .env("LC_ALL", "C")
        .env("TZ", "UTC");
    command
}

/// The same for a program of `--fetch`, with [`NETWORK_NAMES`] of the caller.
pub fn network_command(place: &Place, program: &str) -> Command {
    let mut command = command(place, program);
    command.envs(
        NETWORK_NAMES
            .iter()
            .filter_map(|name| Some((name, std::env::var_os(name)?)))
            .collect::<Vec<(&&str, OsString)>>(),
    );
    command
}

/// Runs it, with its output on ours.
pub fn succeed(command: &mut Command, what: &str) -> Result<(), String> {
    match command.status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{what} failed ({status})")),
        Err(e) => Err(format!("cannot start {what}: {e}")),
    }
}

/// Runs it, and returns what it wrote.
pub fn read(command: &mut Command, what: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|e| format!("cannot start {what}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("{what} did not write text"))
}
