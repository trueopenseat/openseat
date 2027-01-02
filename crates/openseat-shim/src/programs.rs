//! `shim selftest --programs`: what an image has for programs (RS10).
//!
//! ```text
//! shim selftest [--out <file>] --programs [--toolchain <cargo>...] [--library-dir <dir>...]
//!               [--linker <path>...] [--config <path>...] [--certificates <path>...]
//!               [--loader <path>...]
//! ```
//!
//! The shim reports and the Hub judges. The answer is one JSON object on a
//! line of its own:
//!
//! *   `toolchains`: for each `cargo` named, whether it is rustup's, which is
//!     then not run, or else what `cargo -V` and the `rustc -vV` beside it
//!     printed on their standard output (the first 64 KiB, given 10 s each),
//!     with `"undecided":true` as [`crate::selftest`] has it;
//! *   `linkers`, `loaders`, `configs`, `certificates`: those of the paths
//!     named that are there: a program that can be run (the first two),
//!     anything at all, a regular file that is not empty;
//! *   `libraries`: the names of the 64-bit libraries of this architecture in
//!     the directories named, at most [`MAX_LIBRARIES`], looked for during
//!     [`SCAN_TIME`]; `libraries_cut` says that there are more, and
//!     `libraries_late` that it was the time that ended;
//! *   `libc`: the path and the size of the first `libc.so.6` among them that
//!     is at most [`MAX_LIBC`] bytes, or null.
//!
//! The bytes of that `libc.so.6` follow the line. Which glibc it is the Hub
//! reads from them: this program has no reader for ELF files but the look at
//! the first 20 bytes that the loader takes too.
//!
//! Links are followed as the loader would follow them, and nothing but a
//! regular file is opened.

use crate::json;
use crate::selftest::{self, Said};
use openseat_shim::beneath;
use rustix::fs::{Mode, OFlags};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// The most names of libraries in an answer.
const MAX_LIBRARIES: usize = 8192;
/// The most entries of one directory looked at.
const MAX_ENTRIES: usize = 65_536;
/// How long the libraries are looked for.
const SCAN_TIME: Duration = Duration::from_secs(10);
/// The largest C library handed over.
const MAX_LIBC: u64 = 16 << 20;
/// How much of a program's output is kept.
const OUTPUT: u64 = 64 * 1024;
/// The largest `cargo` and `rustc` compared with each other. rustup's is
/// far smaller.
const MAX_COMPARED: u64 = 128 << 20;

/// What the command line names.
#[derive(Default)]
pub struct Asked {
    toolchains: Vec<OsString>,
    library_dirs: Vec<OsString>,
    linkers: Vec<OsString>,
    configs: Vec<OsString>,
    certificates: Vec<OsString>,
    loaders: Vec<OsString>,
}

impl Asked {
    /// Reads what follows `--programs`.
    pub fn read(args: &[OsString]) -> Result<Asked, String> {
        let mut asked = Asked::default();
        for pair in args.chunks(2) {
            let list = match pair.first().and_then(|flag| flag.to_str()) {
                Some("--toolchain") => &mut asked.toolchains,
                Some("--library-dir") => &mut asked.library_dirs,
                Some("--linker") => &mut asked.linkers,
                Some("--config") => &mut asked.configs,
                Some("--certificates") => &mut asked.certificates,
                Some("--loader") => &mut asked.loaders,
                _ => {
                    return Err(format!(
                        "`selftest --programs` takes `--toolchain`, `--library-dir`, `--linker`, \
                         `--config`, `--certificates` and `--loader`, each with a path, not \
                         `{}`",
                        pair.first()
                            .map(|flag| flag.to_string_lossy())
                            .unwrap_or_default()
                    ));
                }
            };
            match pair.get(1) {
                Some(path) if Path::new(path).is_absolute() => list.push(path.clone()),
                _ => {
                    return Err(
                        "every option of `selftest --programs` needs an absolute path".to_owned(),
                    );
                }
            }
        }
        Ok(asked)
    }
}

/// The answer: the line, and the bytes of the C library.
pub fn look(asked: &Asked) -> Vec<u8> {
    let list = |paths: &[OsString], there: fn(&Path) -> bool| {
        let found: Vec<String> = paths
            .iter()
            .filter(|path| there(Path::new(path)))
            .map(|path| json::string(&path.to_string_lossy()))
            .collect();
        found.join(",")
    };
    // The files first: what the programs are is then not theirs to change.
    let linkers = list(&asked.linkers, can_run);
    let loaders = list(&asked.loaders, can_run);
    let configs = list(&asked.configs, |path| path.symlink_metadata().is_ok());
    let certificates = list(&asked.certificates, |path| {
        open(path)
            .and_then(|file| file.metadata().ok())
            .is_some_and(|m| m.len() > 0)
    });
    let found = libraries(&asked.library_dirs, Instant::now() + SCAN_TIME);
    let (cut, late) = (found.cut, found.late);
    let libraries: Vec<String> = found.names.iter().map(|name| json::string(name)).collect();
    let (libc, bytes) = match libc(&asked.library_dirs) {
        Some((path, bytes)) => (
            format!(
                "{{\"path\":{},\"size\":{}}}",
                json::string(&path),
                bytes.len()
            ),
            bytes,
        ),
        None => ("null".to_owned(), Vec::new()),
    };
    let toolchains: Vec<String> = asked.toolchains.iter().map(toolchain).collect();
    let mut answer = format!(
        "{{\"arch\":{},\"toolchains\":[{}],\"linkers\":[{linkers}],\"loaders\":[{loaders}],\
         \"configs\":[{configs}],\"certificates\":[{certificates}],\"libraries\":[{}],\
         \"libraries_cut\":{cut},\"libraries_late\":{late},\"libc\":{libc}}}\n",
        json::string(std::env::consts::ARCH),
        toolchains.join(","),
        libraries.join(","),
    )
    .into_bytes();
    answer.extend(bytes);
    answer
}

fn can_run(path: &Path) -> bool {
    path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

fn toolchain(cargo: &OsString) -> String {
    let path = Path::new(cargo);
    let rustc = path.with_file_name("rustc");
    let shown = json::string(&cargo.to_string_lossy());
    if is_rustups(path, &rustc) {
        return format!("{{\"cargo\":{shown},\"rustup\":true}}");
    }
    format!(
        "{{\"cargo\":{shown},\"rustup\":false,\"cargo_says\":{},\"rustc_says\":{}}}",
        said(selftest::ask(cargo, &["-V"], OUTPUT)),
        said(selftest::ask(rustc.as_os_str(), &["-vV"], OUTPUT)),
    )
}

fn said(said: Said) -> String {
    let output = json::string(&String::from_utf8_lossy(&said.out));
    let undecided = selftest::undecided_field(said.undecided);
    match said.failed {
        None => format!(
            "{{\"ran\":true,\"status\":{},\"output\":{output}{undecided}}}",
            said.status.map_or("null".to_owned(), |c| c.to_string())
        ),
        Some(why) => format!(
            "{{\"ran\":false,\"error\":{}{undecided}}}",
            json::string(&why)
        ),
    }
}

/// Whether `cargo` is rustup's one program under many names, as the Hub
/// decides it for a toolchain of the host (`env::toolchain`).
fn is_rustups(cargo: &Path, rustc: &Path) -> bool {
    if let Ok(real) = std::fs::canonicalize(cargo)
        && real
            .file_name()
            .is_some_and(|name| name == "rustup" || name == "rustup-init")
    {
        return true;
    }
    let (Ok(a), Ok(b)) = (std::fs::metadata(cargo), std::fs::metadata(rustc)) else {
        return false;
    };
    if a.dev() == b.dev() && a.ino() == b.ino() {
        return true;
    }
    a.len() == b.len() && a.len() <= MAX_COMPARED && equal(cargo, rustc).unwrap_or(false)
}

fn equal(one: &Path, other: &Path) -> Option<bool> {
    let (mut one, mut other) = (open(one)?, open(other)?);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    loop {
        a.clear();
        b.clear();
        one.by_ref().take(OUTPUT).read_to_end(&mut a).ok()?;
        other.by_ref().take(OUTPUT).read_to_end(&mut b).ok()?;
        if a != b {
            return Some(false);
        }
        if a.is_empty() {
            return Some(true);
        }
    }
}

/// The regular file `path`, links followed below `/`.
fn open(path: &Path) -> Option<std::fs::File> {
    let root = root()?;
    beneath::open_in_root(&root, path)
        .ok()
        .map(std::fs::File::from)
}

fn root() -> Option<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    rustix::fs::open("/", flags, Mode::empty()).ok()
}

/// The names of libraries.
#[derive(Default)]
struct Libraries {
    names: BTreeSet<String>,
    /// There may be more.
    cut: bool,
    /// The time ended before all were looked at.
    late: bool,
}

/// The names of the libraries of `dirs`, looked for until `limit`.
fn libraries(dirs: &[OsString], limit: Instant) -> Libraries {
    let mut found = Libraries::default();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for (n, entry) in entries.flatten().enumerate() {
            found.late = Instant::now() >= limit;
            found.cut = found.late || n >= MAX_ENTRIES;
            if found.cut {
                return found;
            }
            // A name that is not plain text is no library a program of a
            // publisher can ask for.
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.contains(".so")
                || !name.bytes().all(|b| b.is_ascii_graphic())
                || found.names.contains(&name)
                || library(&entry.path()).is_none()
            {
                continue;
            }
            if found.names.len() >= MAX_LIBRARIES {
                found.cut = true;
                return found;
            }
            found.names.insert(name);
        }
    }
    found
}

/// Opens `path` if it begins as a 64-bit ELF file of this architecture.
fn library(path: &Path) -> Option<std::fs::File> {
    let machine: u16 = match std::env::consts::ARCH {
        "x86_64" => 62,
        "aarch64" => 183,
        "riscv64" => 243,
        "powerpc64" => 21,
        "loongarch64" => 258,
        _ => return None,
    };
    let mut head = [0u8; 20];
    let mut file = open(path)?;
    file.read_exact(&mut head).ok()?;
    let [_, _, _, _, class, data, .., low, high] = head;
    // ELFCLASS64 and ELFDATA2LSB, as the Hub's own look at the host.
    (head.starts_with(b"\x7fELF")
        && (class, data) == (2, 1)
        && u16::from_le_bytes([low, high]) == machine)
        .then_some(file)
}

/// The first C library of `dirs`: its path and its bytes.
fn libc(dirs: &[OsString]) -> Option<(String, Vec<u8>)> {
    dirs.iter().find_map(|dir| {
        let path = Path::new(dir).join("libc.so.6");
        library(&path)?;
        let file = open(&path)?;
        if file.metadata().ok()?.len() > MAX_LIBC {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_LIBC).read_to_end(&mut bytes).ok()?;
        Some((path.to_string_lossy().into_owned(), bytes))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that is slow or without an end does not hold the
    /// self-test: what was found until the limit is said, and that it is not
    /// all.
    #[test]
    fn the_libraries_are_looked_for_during_a_limited_time() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..3 {
            std::fs::write(dir.path().join(format!("lib{n}.so")), "text").unwrap();
        }
        let dirs = [dir.path().as_os_str().to_owned()];
        let over = libraries(&dirs, Instant::now());
        assert!(over.cut && over.late);
        let in_time = libraries(&dirs, Instant::now() + SCAN_TIME);
        assert!(!in_time.cut && !in_time.late);
    }
}
