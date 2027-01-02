//! `shim take-program`: the last step of a Rust build in an image (RS-12).
//!
//! ```text
//! shim take-program --from <file> --env <tree> --name <bin> --max-bytes <n>
//! ```
//!
//! Copies the built program to `<tree>/bin/<bin>`, mode 0555. It runs in a
//! container of its own, after the one in which the project's code ran is
//! gone, and only there is the environment mounted: so the environment holds
//! this one file, whatever that code did.
//!
//! The project's code wrote everything on the way to the file. No link is
//! followed there, and nothing but a regular file is opened. Of the file only
//! its bytes are taken: no mode, owner or attribute. A file larger than
//! `--max-bytes` is refused, and what was written of it is removed.

use crate::{beneath, names};
use rustix::fs::{AtFlags, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

const USAGE: &str =
    "`take-program` takes --from <file> --env <tree> --name <bin> --max-bytes <number>";

/// Runs `take-program`: 0, 1 when the program is refused or cannot be
/// copied, 2 for a command line that is not one.
pub fn run(args: &[OsString]) -> u8 {
    let [f, from, e, env, n, name, m, max] = args else {
        eprintln!("openseat-shim: {USAGE}");
        return 2;
    };
    let max = max.to_str().and_then(|t| t.parse::<u64>().ok());
    let (true, Some(name), Some(max)) = (
        f == "--from" && e == "--env" && n == "--name" && m == "--max-bytes",
        name.to_str(),
        max,
    ) else {
        eprintln!("openseat-shim: {USAGE}");
        return 2;
    };
    match take(Path::new(from), Path::new(env), name, max) {
        Ok(_) => 0,
        Err(why) => {
            eprintln!("openseat-shim: {why}");
            1
        }
    }
}

/// Copies the regular file `from`, at most `max_bytes` bytes, to
/// `env/bin/<name>`, and gives its size. `env` has no `bin` yet. After an
/// error the environment is as it was.
pub fn take(from: &Path, env: &Path, name: &str, max_bytes: u64) -> Result<u64, String> {
    let shown = names::show(from.as_os_str().as_bytes());
    if !names::is_single(name.as_bytes()) || names::has_control(name.as_bytes()) {
        return Err(format!(
            "`{}` is not a name for a program",
            names::show(name.as_bytes())
        ));
    }
    let source =
        open_source(from).map_err(|e| format!("the built program {shown} cannot be taken: {e}"))?;
    let failed = |what: &str, e: std::io::Error| format!("cannot {what}: {e}");
    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let env = rustix::fs::open(env, directory, Mode::empty())
        .map_err(|e| failed("open the environment", e.into()))?;
    rustix::fs::mkdirat(&env, "bin", Mode::from(0o755))
        .map_err(|e| failed("make `bin` in the environment", e.into()))?;
    let copied = (|| {
        let bin = rustix::fs::openat(&env, "bin", directory, Mode::empty())
            .map_err(|e| failed("open `bin` of the environment", e.into()))?;
        let copied = copy(source, &bin, name, max_bytes, &shown);
        if copied.is_err() {
            let _ = rustix::fs::unlinkat(&bin, name, AtFlags::empty());
        }
        copied
    })();
    let synced = copied.and_then(|size| {
        rustix::fs::fsync(&env)
            .map(|()| size)
            .map_err(|e| failed("write the environment to the disk", e.into()))
    });
    if synced.is_err() {
        let _ = rustix::fs::unlinkat(&env, "bin", AtFlags::REMOVEDIR);
    }
    synced
}

/// Opens the file one name at a time from `/`: no link, no `..`, and
/// nothing but directories and, last, a regular file.
fn open_source(from: &Path) -> Result<OwnedFd, String> {
    let mut parts: Vec<&OsStr> = Vec::new();
    for part in from.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(part) => parts.push(part),
            _ => return Err("its path is not an absolute and plain one".to_owned()),
        }
    }
    let Some(file) = parts.pop().filter(|_| from.is_absolute()) else {
        return Err("its path is not an absolute and plain one".to_owned());
    };
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = rustix::fs::open("/", flags, Mode::empty())
        .map_err(|e| std::io::Error::from(e).to_string())?;
    for part in parts {
        dir = rustix::fs::openat(&dir, part, flags, Mode::empty()).map_err(|e| {
            format!(
                "`{}` on the way to it is not a directory that can be entered ({})",
                names::show(part.as_bytes()),
                std::io::Error::from(e)
            )
        })?;
    }
    beneath::open_file(&dir, file).map_err(|e| e.to_string())
}

/// Writes the program into `bin`, on the disk with its name.
fn copy(
    source: OwnedFd,
    bin: &OwnedFd,
    name: &str,
    max_bytes: u64,
    shown: &str,
) -> Result<u64, String> {
    let failed = |e: std::io::Error| format!("cannot copy the built program {shown}: {e}");
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut target = std::fs::File::from(
        rustix::fs::openat(bin, name, flags, Mode::from(0o600)).map_err(|e| failed(e.into()))?,
    );
    // One byte more than is allowed says that there is more.
    let mut source = std::fs::File::from(source).take(max_bytes.saturating_add(1));
    let size = std::io::copy(&mut source, &mut target).map_err(failed)?;
    if size > max_bytes {
        return Err(format!(
            "the built program {shown} is larger than {max_bytes} bytes, the most that is allowed"
        ));
    }
    // The umask has no part in either mode.
    rustix::fs::fchmod(&target, Mode::from(0o555)).map_err(|e| failed(e.into()))?;
    rustix::fs::fchmod(bin, Mode::from(0o755)).map_err(|e| failed(e.into()))?;
    target.sync_all().map_err(failed)?;
    rustix::fs::fsync(bin).map_err(|e| failed(e.into()))?;
    Ok(size)
}
