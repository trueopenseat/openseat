//! The check that a unit sees exactly the directories the helper checked.
//!
//! systemd mounts a unit's directories by name. The helper checks each
//! directory through a descriptor it opened without following a link, but
//! the Hub's user owns directories above them (`bundles/<space>`, the
//! runtime directory) and can swap a checked directory for a link between
//! the check and the mount. systemd follows such a link.
//!
//! Naming the open descriptor to systemd (`/proc/<helper pid>/fd/<n>`)
//! does not close this. systemd 255 accepts such a source, but reads the
//! link's text and mounts by that name again (traced: `readlinkat`, then
//! `mount("<the text>", ...)`), so the name is still resolved twice, and a
//! directory that was removed cannot be mounted at all.
//!
//! So the mount is checked after it was made, where nobody can change it
//! any more: inside the unit. The first program of every unit is this
//! helper's own (`mounted ... -- launch|relay|probe-inside ...`). The
//! helper passes it, as arguments only the helper sets, the device and
//! inode numbers of each directory it checked. Before anything else runs,
//! the program compares them with what is mounted in the unit. A unit
//! where they differ runs nothing: not the application, not a build
//! command.
//!
//! Why the numbers identify the directory: the helper keeps each checked
//! directory open from its check until systemd has made the unit's mounts
//! (for a build, whose every command gets mounts of its own, until the
//! build's unit is stopped or its directories are handed over or removed).
//! A mount keeps its directory alive too. So the checked directory and
//! the mounted one exist at the same moment, and two directories that
//! exist at the same moment never share both numbers.
//!
//! One limit is left. A helper that is restarted while a build runs no
//! longer holds that build's directories open. The later commands of the
//! build are still checked by the numbers, but a directory that was
//! removed in the meantime could have given its numbers to a new one. An
//! instance has no such moment: its mounts are made once, while the helper
//! waits.
//!
//! `verify` runs inside the sandbox, as the unit's user, with no
//! privilege.

use crate::files::{self, FileError};
use crate::unit::Checked;
use rustix::fs::{AtFlags, CWD};
use std::ffi::{OsStr, OsString};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The word before the list in a unit's command line.
pub const COMMAND: &str = "mounted";

/// What an open directory is, for the unit at `path`.
pub fn checked(path: &Path, dir: impl AsFd) -> Result<Checked<'_>, FileError> {
    let stat = files::stat_fd(dir)?;
    Ok(Checked {
        path,
        device: stat.st_dev,
        inode: stat.st_ino,
    })
}

/// One argument of the list: `DEVICE:INODE:PATH`. The path comes last
/// because it may hold any character.
pub fn argument(checked: &Checked<'_>) -> String {
    format!(
        "{}:{}:{}",
        checked.device,
        checked.inode,
        checked.path.to_string_lossy()
    )
}

/// A directory the unit must find at `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    pub device: u64,
    pub inode: u64,
    pub path: PathBuf,
}

fn parse(argument: &OsStr) -> Result<Expected, String> {
    let bad = || {
        format!(
            "`{}` is not `DEVICE:INODE:PATH` with an absolute path",
            argument.to_string_lossy().escape_debug()
        )
    };
    let mut parts = argument.as_bytes().splitn(3, |b| *b == b':');
    let mut number = || -> Option<u64> {
        let digits = std::str::from_utf8(parts.next()?).ok()?;
        // Digits only: `parse` alone would take a sign.
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    };
    let (device, inode) = (number().ok_or_else(bad)?, number().ok_or_else(bad)?);
    let path = PathBuf::from(OsStr::from_bytes(parts.next().ok_or_else(bad)?));
    if !path.is_absolute() {
        return Err(bad());
    }
    Ok(Expected {
        device,
        inode,
        path,
    })
}

/// Reads the list from the arguments after `mounted`, up to and including
/// the `--` that ends it. What follows is left for the caller.
pub fn take(args: &mut impl Iterator<Item = OsString>) -> Result<Vec<Expected>, String> {
    let mut expected = Vec::new();
    for argument in args {
        if argument == "--" {
            return Ok(expected);
        }
        expected.push(parse(&argument)?);
    }
    Err(format!(
        "`{COMMAND}` is followed by a list that ends with `--`"
    ))
}

/// Fails unless every listed path is, in this mount namespace, the
/// directory with the listed numbers.
pub fn verify(expected: &[Expected]) -> Result<(), String> {
    for want in expected {
        let shown = want.path.display();
        // Not following a link: the last part must be the mount itself.
        let stat = rustix::fs::statat(CWD, &want.path, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| format!("cannot look at `{shown}`, which the unit must see: {e}"))?;
        if (stat.st_dev, stat.st_ino) != (want.device, want.inode) {
            return Err(format!(
                "`{shown}` is not the directory the helper checked: its name was given to \
                 something else while the unit started, and systemd mounted that. Nothing \
                 was run"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(args: &[&str]) -> Result<(Vec<Expected>, Vec<OsString>), String> {
        let mut args = args.iter().map(OsString::from);
        let expected = take(&mut args)?;
        Ok((expected, args.collect()))
    }

    #[test]
    fn the_list_ends_at_the_first_dashes_and_the_rest_is_left() {
        let (expected, rest) = list(&[
            "2049:77:/var/lib/openseat/bundles/s/b",
            "25:9:/run/openseat/i/a:b=c",
            "--",
            "launch",
            "--",
            "app",
        ])
        .unwrap();
        assert_eq!(
            expected,
            [
                Expected {
                    device: 2049,
                    inode: 77,
                    path: "/var/lib/openseat/bundles/s/b".into()
                },
                // A path may hold colons.
                Expected {
                    device: 25,
                    inode: 9,
                    path: "/run/openseat/i/a:b=c".into()
                },
            ]
        );
        assert_eq!(rest, ["launch", "--", "app"]);
    }

    #[test]
    fn a_list_that_is_cut_short_or_malformed_is_refused() {
        for args in [
            &["1:2:/a"][..],
            &["1:2:relative", "--"],
            &["1:/a", "--"],
            &["x:2:/a", "--"],
            &["1:-2:/a", "--"],
            &["+1:2:/a", "--"],
            &["1:2:", "--"],
            &["18446744073709551616:2:/a", "--"],
            &[":2:/a", "--"],
            &["launch", "--", "app"],
        ] {
            assert!(list(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn what_the_helper_writes_is_what_the_unit_reads() {
        let dir = tempfile::tempdir().unwrap();
        let fd = files::open_root(dir.path()).unwrap();
        let checked = checked(dir.path(), &fd).unwrap();
        let (expected, _) = list(&[&argument(&checked), "--"]).unwrap();
        assert_eq!(expected[0].path, dir.path());
        verify(&expected).unwrap();
    }

    #[test]
    fn another_directory_under_the_checked_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("bundle");
        let victim = dir.path().join("victim");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&victim).unwrap();
        let fd = files::open_root(&real).unwrap();
        let expected = [Expected {
            device: files::stat_fd(&fd).unwrap().st_dev,
            inode: files::stat_fd(&fd).unwrap().st_ino,
            path: real.clone(),
        }];
        verify(&expected).unwrap();

        // The name now belongs to another directory.
        std::fs::rename(&real, dir.path().join("moved")).unwrap();
        std::fs::rename(&victim, &real).unwrap();
        let why = verify(&expected).unwrap_err();
        assert!(
            why.contains("is not the directory the helper checked"),
            "{why}"
        );

        // A link to the right directory is not the directory either: in a
        // unit the name is a mount, never a link.
        std::fs::remove_dir(&real).unwrap();
        std::os::unix::fs::symlink(dir.path().join("moved"), &real).unwrap();
        assert!(verify(&expected).is_err());

        // And a name that is gone.
        std::fs::remove_file(&real).unwrap();
        let why = verify(&expected).unwrap_err();
        assert!(why.contains("cannot look at"), "{why}");
    }
}
