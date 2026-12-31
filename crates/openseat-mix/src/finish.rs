//! Names the release at the end of the compile phase.
//!
//! The name of a release is known only to `mix.exs`, and the Hub starts
//! every environment the same way, so a script with a fixed name starts the
//! release's own program.

use crate::{Code, Failure, RELEASE_SCRIPT};
use std::fs::{DirEntry, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Writes `bin/openseat-release` into the environment. The project's code
/// ran before: no link is followed, and nothing that is there is replaced.
pub fn finish(environment: &Path) -> Result<(), Failure> {
    let refuse = |why: String| Err(Failure::new(Code::PackageBuildFailed, why));
    let bin = environment.join("bin");
    for (dir, what) in [(environment, "the release"), (&bin, "`bin` of the release")] {
        let is_dir = std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
        if !is_dir {
            return refuse(format!("{what} is not there, or is not a directory"));
        }
    }
    let programs = programs(&bin)?;
    // `mix phx.gen.release` adds the scripts `server` and `migrate` beside
    // the release's program. Mix writes `releases/<version>/<name>.rel` for
    // the release alone.
    let mut releases = programs.clone();
    if programs.len() > 1 {
        releases.retain(|name| has_release_file(environment, name));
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
    let path = bin.join(RELEASE_SCRIPT);
    let failed =
        |e: std::io::Error| Failure::io(&format!("cannot write `bin/{RELEASE_SCRIPT}`"), &e);
    // `create_new` fails on whatever has the name, a link too.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o500)
        .open(&path)
        .map_err(failed)?;
    file.write_all(script.as_bytes()).map_err(failed)?;
    // Set on the open file, whatever the mask.
    file.set_permissions(Permissions::from_mode(0o555))
        .map_err(failed)
}

/// The names of the programs in `bin` that a release may have, sorted.
/// Whatever else is there is left out: links, other names, `hello.bat`.
fn programs(bin: &Path) -> Result<Vec<String>, Failure> {
    let failed = |e: std::io::Error| Failure::io("cannot read `bin` of the release", &e);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(bin).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        if let Some(name) = entry.file_name().to_str()
            && is_release_name(name)
            && is_program(&entry)
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// `metadata` of a directory entry does not follow a link.
fn is_program(entry: &DirEntry) -> bool {
    entry
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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

fn has_release_file(environment: &Path, name: &str) -> bool {
    let Ok(versions) = std::fs::read_dir(environment.join("releases")) else {
        return false;
    };
    versions.flatten().any(|version| {
        let file = version.path().join(format!("{name}.rel"));
        std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file())
    })
}
