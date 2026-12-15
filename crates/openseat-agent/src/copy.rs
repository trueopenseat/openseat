//! `openseat-agent --copy-launcher <dest>`: what the first container of a
//! content pod runs (stage 6, §2 "A content pod"; C68 (8)).
//!
//! The application's image is the operator's and holds nothing of Open
//! Seat. Its first process is the launcher all the same, so the pod's
//! first container, which runs once from the agent's image, copies the
//! launcher into the pod's shared, memory-backed directory. The
//! application's container mounts that directory and starts the copy.
//!
//! The launcher is at [`LAUNCHER_SOURCE`] in the agent's image: a static
//! program, so that it runs with whatever C library the application's
//! image has, or with none.
//!
//! The copy is never partial. It is written under a temporary name in
//! the destination's directory, given mode 0555, synchronised and then
//! renamed over the destination, so no reader ever finds a part of it. It
//! is whole, or it is reported as failed: status 0 says that the whole
//! copy is at the destination. One failure comes after the rename (the
//! directory cannot be synchronised); the status is then 1 with the whole
//! copy in place, see [`copy_launcher`].
//!
//! A destination that exists is replaced only if it is a regular file of
//! this user (the copy of an earlier run of this container); a symbolic
//! link, a directory or anything else there is refused, and no symbolic
//! link at the destination is followed. Nothing is written outside the
//! destination's directory: the root file system may be read-only, the
//! user may be any, and no capability is needed where that directory is
//! writable to the user or to its group.
//!
//! That rule is hygiene, not a boundary. Every container of the pod runs
//! as the same user, so "a regular file of this user" tells a copy of an
//! earlier run from something stray and no more: it does not tell this
//! container from the application. The application can replace the
//! launcher in the shared directory, and gains nothing by it, since
//! nothing executes the launcher again once the application's container
//! has started; what it would put there runs, if ever, as itself.

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Where the launcher is in the agent's image
/// (`packaging/kubernetes/agent/Containerfile`).
pub const LAUNCHER_SOURCE: &str = "/usr/local/bin/openseat-launcher";

/// The argument that asks for the copy: the first one, and the
/// destination follows it.
pub const COPY_ARGUMENT: &str = "--copy-launcher";

/// The argument that names another source than [`LAUNCHER_SOURCE`].
pub const SOURCE_ARGUMENT: &str = "--launcher-source";

/// The mode of the copy: readable and executable by all, writable by none.
pub const LAUNCHER_MODE: u32 = 0o555;

/// How often another temporary name is tried when one is taken.
const NAME_TRIES: usize = 16;

/// Why the launcher was not copied.
#[derive(Debug)]
pub enum CopyError {
    /// The command line was not understood.
    Usage(String),
    /// The destination's path cannot be a launcher's.
    Destination(String),
    /// Something is at the destination that must not be replaced.
    Occupied(String),
    /// The launcher in the image is missing or is not a program.
    Source(String),
    /// A step failed: what it was, and the system's answer.
    Io(String, io::Error),
    /// The copy does not match the source.
    Incomplete(String),
}

impl fmt::Display for CopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyError::Usage(text)
            | CopyError::Destination(text)
            | CopyError::Occupied(text)
            | CopyError::Source(text)
            | CopyError::Incomplete(text) => f.write_str(text),
            CopyError::Io(what, e) => write!(f, "{what}: {e}"),
        }
    }
}

impl std::error::Error for CopyError {}

impl CopyError {
    /// The exit status: 2 for a command line not understood, 1 otherwise.
    pub fn status(&self) -> u8 {
        match self {
            CopyError::Usage(_) => 2,
            _ => 1,
        }
    }
}

/// What the copy mode was asked.
#[derive(Debug, PartialEq, Eq)]
pub struct CopyRequest {
    pub source: PathBuf,
    pub dest: PathBuf,
}

/// Whether a command line (without the program's name) asks for the copy
/// mode: its first argument is `--copy-launcher`. The word anywhere else
/// is a value or an error of the agent's own command line (an instance
/// could have that name), never a change of mode.
pub fn is_copy_request<S: AsRef<OsStr>>(args: &[S]) -> bool {
    args.first().is_some_and(|a| a.as_ref() == COPY_ARGUMENT)
}

/// Reads the copy mode's command line:
/// `--copy-launcher <dest> [--launcher-source <path>]`, in that order.
pub fn parse<S: AsRef<OsStr>>(args: &[S]) -> Result<CopyRequest, CopyError> {
    let usage = || {
        CopyError::Usage(format!(
            "usage: openseat-agent {COPY_ARGUMENT} <destination> [{SOURCE_ARGUMENT} <path>]"
        ))
    };
    if !is_copy_request(args) {
        return Err(usage());
    }
    let (mut source, mut dest) = (None, None);
    let mut rest = args.iter().map(AsRef::as_ref);
    while let Some(arg) = rest.next() {
        let slot = if arg == COPY_ARGUMENT {
            &mut dest
        } else if arg == SOURCE_ARGUMENT {
            &mut source
        } else {
            return Err(usage());
        };
        let value = rest.next().filter(|v| !v.is_empty()).ok_or_else(usage)?;
        if slot.replace(PathBuf::from(value)).is_some() {
            return Err(usage());
        }
    }
    Ok(CopyRequest {
        source: source.unwrap_or_else(|| PathBuf::from(LAUNCHER_SOURCE)),
        dest: dest.ok_or_else(usage)?,
    })
}

fn io_error(what: impl Into<String>) -> impl FnOnce(rustix::io::Errno) -> CopyError {
    let what = what.into();
    move |e| CopyError::Io(what, e.into())
}

/// Copies the launcher at `source` to `dest`, never in part. See the
/// module's text.
///
/// `Ok` says that the whole copy is at `dest`. An error says, with one
/// exception, that `dest` is as it was. The exception is the last step:
/// when the directory cannot be synchronised after the rename, the error
/// is returned with the whole copy in place. It is not taken away again:
/// what it replaced is gone already, the removal would need the same
/// directory to be written, and a whole launcher harms nobody. The pod's
/// first container fails then, and its next run replaces the copy.
pub fn copy_launcher(source: &Path, dest: &Path) -> Result<(), CopyError> {
    // `file_name` looks through a trailing `/` and a trailing `/.` to the
    // name before them, which is the directory's: a destination written
    // so is not a file's name. (It answers nothing for a trailing `..`.)
    let written = dest.as_os_str().as_bytes();
    let names_a_directory = written == b"."
        || written == b".."
        || [&b"/"[..], b"/.", b"/.."]
            .iter()
            .any(|end| written.ends_with(end));
    let name = match dest.file_name() {
        Some(name) if !names_a_directory => name,
        _ => {
            return Err(CopyError::Destination(format!(
                "`{}` does not name a file",
                dest.display()
            )));
        }
    };
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    // The source: a regular file with something in it.
    let from = rustix::fs::open(source, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).map_err(
        io_error(format!("cannot open the launcher `{}`", source.display())),
    )?;
    let from_stat = rustix::fs::fstat(&from).map_err(io_error(format!(
        "cannot read the state of the launcher `{}`",
        source.display()
    )))?;
    if FileType::from_raw_mode(from_stat.st_mode) != FileType::RegularFile || from_stat.st_size <= 0
    {
        return Err(CopyError::Source(format!(
            "the launcher `{}` is not a regular file with content",
            source.display()
        )));
    }
    let expected = from_stat.st_size.unsigned_abs();

    // The directory is opened once; everything else is done by name
    // inside it, so a path that changes under the copy changes nothing.
    let dir = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io_error(format!(
        "cannot open the directory `{}`",
        parent.display()
    )))?;

    check_destination(&dir, name, dest)?;

    let (temp, temp_name) = create_temporary(&dir, name, dest)?;
    let written = write_copy(from, temp, expected, &temp_name, dest).and_then(|()| {
        // `rename` replaces the name itself: a symbolic link that was put
        // there since the check is replaced, not followed.
        rustix::fs::renameat(&dir, &temp_name, &dir, name)
            .map_err(io_error(format!("cannot rename to `{}`", dest.display())))
    });
    if let Err(e) = written {
        // Nothing of a failed copy is left behind.
        let _ = rustix::fs::unlinkat(&dir, &temp_name, AtFlags::empty());
        return Err(e);
    }
    // The name itself must last as well as the bytes. A file system that
    // cannot synchronise a directory says `EINVAL`, which is no failure.
    // Any other answer is one, and the only one that leaves the copy at
    // the destination: whole, and reported as failed (see above).
    match rustix::fs::fsync(&dir) {
        Ok(()) | Err(rustix::io::Errno::INVAL) => Ok(()),
        Err(e) => Err(io_error(format!(
            "cannot synchronise the directory `{}`",
            parent.display()
        ))(e)),
    }
}

/// Refuses a destination that is anything but absent or a regular file of
/// this user. No symbolic link is followed.
fn check_destination(dir: &OwnedFd, name: &OsStr, dest: &Path) -> Result<(), CopyError> {
    let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(e) => {
            return Err(io_error(format!(
                "cannot read the state of `{}`",
                dest.display()
            ))(e));
        }
    };
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind != FileType::RegularFile {
        let what = match kind {
            FileType::Symlink => "a symbolic link",
            FileType::Directory => "a directory",
            _ => "not a regular file",
        };
        return Err(CopyError::Occupied(format!(
            "`{}` exists and is {what}: it is not replaced",
            dest.display()
        )));
    }
    let me = rustix::process::geteuid().as_raw();
    if stat.st_uid != me {
        return Err(CopyError::Occupied(format!(
            "`{}` exists and belongs to user {}, not to this user ({me}): it is not replaced",
            dest.display(),
            stat.st_uid
        )));
    }
    Ok(())
}

/// Creates the temporary file beside the destination: a new file under a
/// random name, never an existing one and never through a symbolic link.
fn create_temporary(
    dir: &OwnedFd,
    name: &OsStr,
    dest: &Path,
) -> Result<(OwnedFd, std::ffi::OsString), CopyError> {
    for _ in 0..NAME_TRIES {
        let mut random = [0u8; 8];
        rustix::rand::getrandom(&mut random, rustix::rand::GetRandomFlags::empty())
            .map_err(io_error("cannot read random bytes"))?;
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(".");
        for byte in random {
            temp_name.push(format!("{byte:02x}"));
        }
        temp_name.push(".tmp");
        match rustix::fs::openat(
            dir,
            &temp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(fd) => return Ok((fd, temp_name)),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(e) => {
                return Err(io_error(format!(
                    "cannot create a file beside `{}`",
                    dest.display()
                ))(e));
            }
        }
    }
    Err(CopyError::Io(
        format!("cannot create a file beside `{}`", dest.display()),
        io::Error::from(io::ErrorKind::AlreadyExists),
    ))
}

/// Writes the source into the temporary file, sets its mode, synchronises
/// it and checks that it is whole.
fn write_copy(
    from: OwnedFd,
    temp: OwnedFd,
    expected: u64,
    temp_name: &OsStr,
    dest: &Path,
) -> Result<(), CopyError> {
    let beside = || format!("the copy beside `{}`", dest.display());
    let mut from = std::fs::File::from(from);
    let mut to = std::fs::File::from(temp);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut copied: u64 = 0;
    loop {
        let n = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CopyError::Io("cannot read the launcher".to_owned(), e)),
        };
        to.write_all(buffer.get(..n).unwrap_or_default())
            .map_err(|e| CopyError::Io(format!("cannot write {}", beside()), e))?;
        copied = copied.saturating_add(n as u64);
    }
    // The mode is set on the file, so the process's mask does not matter.
    rustix::fs::fchmod(to.as_fd(), Mode::from_raw_mode(LAUNCHER_MODE))
        .map_err(io_error(format!("cannot set the mode of {}", beside())))?;
    to.sync_all()
        .map_err(|e| CopyError::Io(format!("cannot synchronise {}", beside()), e))?;
    let stat = rustix::fs::fstat(to.as_fd())
        .map_err(io_error(format!("cannot read the state of {}", beside())))?;
    let size = stat.st_size.unsigned_abs();
    let mode = stat.st_mode & 0o7777;
    if copied != expected || size != expected || mode != LAUNCHER_MODE {
        return Err(CopyError::Incomplete(format!(
            "the copy `{}` is not whole: {size} bytes of {expected}, mode {mode:o}",
            Path::new(temp_name).display()
        )));
    }
    Ok(())
}

/// The copy mode as the program runs it: reads the command line, copies,
/// and answers the exit status. Errors go to standard error.
pub fn run<S: AsRef<OsStr>>(args: &[S]) -> u8 {
    let result = parse(args).and_then(|request| {
        copy_launcher(&request.source, &request.dest)?;
        Ok(request)
    });
    match result {
        Ok(request) => {
            eprintln!(
                "openseat-agent: the launcher is at {}",
                request.dest.display()
            );
            0
        }
        Err(e) => {
            eprintln!("openseat-agent: cannot copy the launcher: {e}");
            e.status()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_of_the_pod_is_read() {
        // What the pod builder writes: the mode, then the destination.
        let request = parse(&["--copy-launcher", "/run/openseat/openseat-launcher"]).unwrap();
        assert_eq!(request.source, Path::new(LAUNCHER_SOURCE));
        assert_eq!(request.dest, Path::new("/run/openseat/openseat-launcher"));
        let request = parse(&["--copy-launcher", "/b", "--launcher-source", "/a"]).unwrap();
        assert_eq!((request.source, request.dest), ("/a".into(), "/b".into()));
    }

    #[test]
    fn a_command_line_not_understood_is_status_two() {
        for args in [
            &["--copy-launcher"][..],
            &["--copy-launcher", ""],
            &["--copy-launcher", "/a", "/b"],
            &["--copy-launcher", "/a", "--copy-launcher", "/b"],
            &["--copy-launcher", "/a", "--launcher-source"],
            &["--copy-launcher", "/a", "--instance", "i"],
            &["--copy-launcher", "/a", "--launcher-source", "/b", "/c"],
            &["--launcher-source", "/a"],
            // The mode's word is the first one.
            &["--launcher-source", "/a", "--copy-launcher", "/b"],
            &[],
        ] {
            let e = parse(args).unwrap_err();
            assert!(matches!(e, CopyError::Usage(_)), "{args:?}");
            assert_eq!(e.status(), 2);
        }
    }

    #[test]
    fn only_the_word_itself_as_the_first_argument_asks_for_the_copy() {
        assert!(is_copy_request(&["--copy-launcher", "/a"]));
        assert!(is_copy_request(&["--copy-launcher"]));
        // Anywhere else it is a value of the agent's own command line.
        assert!(!is_copy_request(&["--instance", "--copy-launcher"]));
        assert!(!is_copy_request(&[
            "--launcher-source",
            "/a",
            "--copy-launcher",
            "/b"
        ]));
        assert!(!is_copy_request(&["--instance", "i", "--nonce", "n"]));
        assert!(!is_copy_request(&["--copy-launcher=/a"]));
        assert!(!is_copy_request::<&str>(&[]));
    }
}
