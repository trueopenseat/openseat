//! Names the release at the end of the compile phase.
//!
//! The name of a release is known only to `mix.exs`, and the Hub starts
//! every environment the same way, so a script with a fixed name starts the
//! release's own program.

use crate::{Code, Failure, RELEASE_SCRIPT};
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, statat};
use std::fs::{File, Permissions};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Writes `bin/openseat-release` into the environment. The project's code
/// ran before, and a process of it may still run: every directory is opened
/// once, without following a link, and used by its handle. Nothing that is
/// there is replaced.
pub fn finish(environment: &Path) -> Result<(), Failure> {
    let refuse = |why: String| Err(Failure::new(Code::PackageBuildFailed, why));
    let missing = |what: &str| {
        Failure::new(
            Code::PackageBuildFailed,
            format!("{what} is not there, or is not a directory"),
        )
    };
    let environment = open_dir(CWD, environment).ok_or_else(|| missing("the release"))?;
    let bin = open_dir(&environment, "bin").ok_or_else(|| missing("`bin` of the release"))?;
    let programs = programs(&bin)?;
    // `mix phx.gen.release` adds the scripts `server` and `migrate` beside
    // the release's program. Mix writes `releases/<version>/<name>.rel` for
    // the release alone.
    let mut releases = programs.clone();
    if programs.len() > 1 {
        releases.retain(|name| has_release_file(&environment, name));
    }
    let name = match releases.as_slice() {
        [name] => name,
        [] if programs.is_empty() => {
            return refuse(
                "`mix release` left no program in `bin` whose name is a release's: a lower-case letter, then at most 63 lower-case letters, digits and `_`".into(),
            );
        }
        _ => {
            let several = if releases.is_empty() {
                programs
            } else {
                releases
            };
            let shown: Vec<String> = several.iter().take(10).map(|n| format!("`{n}`")).collect();
            return refuse(format!(
                "the build made several programs, and the Hub cannot tell which one is the release: {}. Name one release with `[runtime] release` in `openseat.toml`",
                shown.join(", ")
            ));
        }
    };
    let script = format!(
        "#!/bin/sh\n\
         if [ -n \"$RELEASE_TMP\" ]; then mkdir -p -m 0700 \"$RELEASE_TMP\" || exit 1; fi\n\
         exec \"$(dirname \"$0\")/{name}\" \"$@\"\n"
    );
    let failed =
        |e: std::io::Error| Failure::io(&format!("cannot write `bin/{RELEASE_SCRIPT}`"), &e);
    // `EXCL` fails on whatever has the name, a link too.
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    let mut file: File = openat(&bin, RELEASE_SCRIPT, flags, Mode::RWXU)
        .map_err(|e| failed(e.into()))?
        .into();
    file.write_all(script.as_bytes()).map_err(failed)?;
    // Set on the open file, whatever the mask.
    file.set_permissions(Permissions::from_mode(0o555))
        .map_err(failed)
}

/// Opens a directory, but not through a link in the last part of its path.
fn open_dir(beneath: impl AsFd, path: impl rustix::path::Arg) -> Option<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(beneath, path, flags, Mode::empty()).ok()
}

/// The names of the programs in `bin` that a release may have, sorted.
/// Whatever else is there is left out: links, other names, `hello.bat`.
fn programs(bin: &OwnedFd) -> Result<Vec<String>, Failure> {
    let failed = |e: rustix::io::Errno| Failure::io("cannot read `bin` of the release", &e.into());
    let mut names = Vec::new();
    for entry in Dir::read_from(bin).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        if let Ok(name) = entry.file_name().to_str()
            && is_release_name(name)
            && file_mode(bin, name).is_some_and(|mode| mode & 0o111 != 0)
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// The mode of a regular file. None for anything else, a link too.
fn file_mode(beneath: &OwnedFd, name: &str) -> Option<u32> {
    let stat = statat(beneath, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    (FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile).then_some(stat.st_mode)
}

/// What Mix itself demands of a release's name, and a limit. It goes into a
/// shell script.
fn is_release_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn has_release_file(environment: &OwnedFd, name: &str) -> bool {
    let Some(releases) = open_dir(environment, "releases") else {
        return false;
    };
    let Ok(versions) = Dir::read_from(&releases) else {
        return false;
    };
    let file = format!("{name}.rel");
    versions.flatten().any(|version| {
        !version.file_name().to_bytes().starts_with(b".")
            && open_dir(&releases, version.file_name())
                .is_some_and(|version| file_mode(&version, &file).is_some())
    })
}
