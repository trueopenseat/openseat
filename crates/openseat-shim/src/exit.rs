//! The exit record: how the workload ended, written by the shim when it
//! has ended, and read by the Hub as claims (C94).
//!
//! The record is text, one `key=value` line each, at most
//! [`MAX_SIZE`] bytes:
//!
//! ```text
//! status=0          the workload's exit status, when it exited
//! signal=15         the signal that ended it, when one did
//! oom_kills=1       kills for memory in the container's cgroup while it ran
//! deadline=true     whether the shim ended it at its deadline
//! tree_limit=false  whether the shim ended it for a tree past its limits
//! failed=env        what failed before the command started: `log`, `env`,
//!                   `relay` or `start`; only then
//! ```
//!
//! The workload runs as the same id as the shim and can write in the same
//! directory, so whatever the record says is a claim of the workload's
//! about its own end: the Hub takes the exit status from Podman, and the
//! rest from here only as claims (C94). No record is better than a
//! planted one (C115): before the command starts the shim reserves the
//! record, a new file of its own (`O_CREAT | O_EXCL | O_NOFOLLOW`) whose
//! name has 128 random bits from the kernel, with its full size
//! ([`RESERVED_SIZE`]) written, and holds it open. When the workload and
//! every other process of the container have ended and been reaped, it
//! removes whatever lies at the record's name, checks that its own name
//! still leads to the file it holds (same device and inode, one link),
//! writes the record through the descriptor and renames it over the
//! record's name. So a full file system cannot stop the write once the
//! command runs, and if any step fails there is no record at all: a
//! record the command left is never what remains. Where the shim is not
//! the first process of a pid namespace, a process of the workload that
//! it could not end may still change the record afterwards. [`read_claims`] reads without
//! following a link or blocking, and only a regular file of the expected
//! owner.

use crate::names;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// The largest record.
pub const MAX_SIZE: u64 = 4096;

/// How the workload ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExitRecord {
    pub status: Option<i32>,
    pub signal: Option<i32>,
    pub oom_kills: u64,
    pub deadline: bool,
    /// Whether the end at the deadline was the moving deadline's (C112),
    /// named by `--deadline-file`, and not the fixed `--deadline`. Only
    /// ever true with `deadline`; written only when true.
    pub moved_deadline: bool,
    /// Whether the shim ended it for a tree past its limits (C140(2)),
    /// and so gave the status [`crate::watch::TREE_LIMIT_STATUS`], which
    /// a workload can also give itself (C157(3)). This release's shim
    /// always says it; `None` is a record without it, an older shim's,
    /// which says nothing either way.
    pub tree_limit: Option<bool>,
    /// What failed before the command started, if anything did.
    pub failed: Option<Failure>,
}

/// What failed before the command started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The log file could not be opened.
    Log,
    /// The environment file could not be read and removed.
    Env,
    /// The relay could not listen.
    Relay,
    /// The command could not be started.
    Start,
}

impl Failure {
    /// The word in the record.
    pub fn as_str(self) -> &'static str {
        match self {
            Failure::Log => "log",
            Failure::Env => "env",
            Failure::Relay => "relay",
            Failure::Start => "start",
        }
    }

    fn parse(word: &str) -> Option<Failure> {
        [Failure::Log, Failure::Env, Failure::Relay, Failure::Start]
            .into_iter()
            .find(|f| f.as_str() == word)
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn single(name: &str) -> io::Result<()> {
    if names::is_single(name.as_bytes()) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not a single name", names::show(name.as_bytes())),
        ))
    }
}

impl ExitRecord {
    /// The record as text.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        if let Some(status) = self.status {
            out.push_str(&format!("status={status}\n"));
        }
        if let Some(signal) = self.signal {
            out.push_str(&format!("signal={signal}\n"));
        }
        out.push_str(&format!("oom_kills={}\n", self.oom_kills));
        out.push_str(&format!("deadline={}\n", self.deadline));
        if self.moved_deadline {
            out.push_str("moved_deadline=true\n");
        }
        if let Some(tree_limit) = self.tree_limit {
            out.push_str(&format!("tree_limit={tree_limit}\n"));
        }
        if let Some(failed) = self.failed {
            out.push_str(&format!("failed={}\n", failed.as_str()));
        }
        out
    }

    /// A record from its text. An unknown key, a key twice, a value that
    /// is not one, and a line without `=` are refused.
    pub fn parse(text: &[u8]) -> io::Result<ExitRecord> {
        let text = std::str::from_utf8(text).map_err(|_| invalid("the exit record is not text"))?;
        let mut record = ExitRecord::default();
        let mut seen = Vec::new();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                return Err(invalid("a line of the exit record has no `=`"));
            };
            if seen.contains(&key) {
                return Err(invalid(format!("the exit record names `{key}` twice")));
            }
            let bad = || invalid(format!("the exit record's `{key}` is not a valid value"));
            match key {
                "status" => record.status = Some(value.parse().map_err(|_| bad())?),
                "signal" => record.signal = Some(value.parse().map_err(|_| bad())?),
                "oom_kills" => record.oom_kills = value.parse().map_err(|_| bad())?,
                "deadline" => record.deadline = value.parse().map_err(|_| bad())?,
                "moved_deadline" => record.moved_deadline = value.parse().map_err(|_| bad())?,
                "tree_limit" => record.tree_limit = Some(value.parse().map_err(|_| bad())?),
                "failed" => record.failed = Some(Failure::parse(value).ok_or_else(bad)?),
                _ => return Err(invalid("the exit record has a key it may not have")),
            }
            seen.push(key);
        }
        Ok(record)
    }

    /// Writes the record as `name` in `dir` at once: [`reserve`], then
    /// [`Reservation::commit`].
    pub fn write(&self, dir: BorrowedFd<'_>, name: &str) -> io::Result<()> {
        reserve(dir.try_clone_to_owned()?, name)?.commit(self)
    }
}

/// The size of a reserved record: every record fits (the longest is
/// under 128 bytes), so writing it never needs more room.
pub const RESERVED_SIZE: usize = 256;

/// A record's place, taken before the command starts (C115): a new file
/// of the shim's under a random name, with [`RESERVED_SIZE`] bytes
/// written, held open.
#[derive(Debug)]
pub struct Reservation {
    dir: OwnedFd,
    name: String,
    temporary: String,
    file: OwnedFd,
    device: u64,
    inode: u64,
}

/// Reserves the record `name` in `dir`: a new file
/// `.<name>.<32 hex digits>` (`O_CREAT | O_EXCL | O_NOFOLLOW`; a name that
/// is taken is replaced by another random one, as often as needed), with
/// its full size written and synced, kept open. On failure nothing is
/// left of it.
pub fn reserve(dir: OwnedFd, name: &str) -> io::Result<Reservation> {
    single(name)?;
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let (temporary, file) = loop {
        let temporary = format!(".{name}.{}", random_hex()?);
        match rustix::fs::openat(
            &dir,
            temporary.as_str(),
            flags,
            Mode::from_bits_truncate(0o600),
        ) {
            Ok(file) => break (temporary, file),
            // Taken: content cannot guess the next one.
            Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
    };
    let filled = (|| {
        let mut out = std::fs::File::from(file.try_clone()?);
        out.write_all(&[b'\n'; RESERVED_SIZE])?;
        out.sync_all()?;
        let stat = rustix::fs::fstat(&file)?;
        Ok::<_, io::Error>((stat.st_dev, stat.st_ino))
    })();
    match filled {
        Ok((device, inode)) => Ok(Reservation {
            dir,
            name: name.to_owned(),
            temporary,
            file,
            device,
            inode,
        }),
        Err(e) => {
            let _ = rustix::fs::unlinkat(&dir, temporary.as_str(), AtFlags::empty());
            Err(e)
        }
    }
}

/// Removes whatever lies at `name` in `dir`, a directory and what it
/// holds too, without following a link.
pub fn clear(dir: BorrowedFd<'_>, name: &str) -> io::Result<()> {
    single(name)?;
    crate::walk::remove(dir, std::ffi::OsStr::new(name))
}

impl Reservation {
    /// Writes `record` into the reserved file and makes it the record:
    ///
    /// 1.  whatever lies at the record's name is removed (a file, a link,
    ///     a directory with what it holds);
    /// 2.  the reserved name must still lead to the file held open: same
    ///     device and inode, one link;
    /// 3.  the record is written through the descriptor from the start,
    ///     the file cut to its length, given mode 0640 and no ACL, and
    ///     synced;
    /// 4.  it is renamed over the record's name, and that name must then
    ///     lead to it.
    ///
    /// If any step fails there is no record: the reserved name and the
    /// record's name are removed as far as they can be, and the error is
    /// returned. A record the command left is never what remains.
    pub fn commit(self, record: &ExitRecord) -> io::Result<()> {
        let done = self.steps(record);
        if done.is_err() {
            self.discard();
        }
        done
    }

    /// Gives the reservation up: no record. The reserved name and
    /// whatever lies at the record's name are removed as far as they can
    /// be.
    pub fn discard(&self) {
        let _ = rustix::fs::unlinkat(&self.dir, self.temporary.as_str(), AtFlags::empty());
        let _ = clear(self.dir.as_fd(), &self.name);
    }

    fn is_ours(&self, name: &str) -> io::Result<()> {
        let stat = rustix::fs::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_dev != self.device
            || stat.st_ino != self.inode
            || stat.st_nlink != 1
        {
            return Err(invalid(format!(
                "`{name}` is no longer the file the shim reserved"
            )));
        }
        Ok(())
    }

    fn steps(&self, record: &ExitRecord) -> io::Result<()> {
        clear(self.dir.as_fd(), &self.name)?;
        self.is_ours(&self.temporary)?;
        let text = record.to_text();
        let bytes = text.as_bytes();
        if bytes.len() > RESERVED_SIZE {
            return Err(invalid("the record is larger than its reservation"));
        }
        let mut at = 0;
        while let Some(rest) = bytes.get(at..).filter(|rest| !rest.is_empty()) {
            match rustix::io::pwrite(&self.file, rest, at as u64) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => at += n,
                Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        rustix::fs::ftruncate(&self.file, bytes.len() as u64)?;
        for acl in ["system.posix_acl_access", "system.posix_acl_default"] {
            let _ = rustix::fs::fremovexattr(&self.file, acl);
        }
        rustix::fs::fchmod(&self.file, Mode::from_bits_truncate(0o640))?;
        rustix::fs::fsync(&self.file)?;
        rustix::fs::renameat(
            &self.dir,
            self.temporary.as_str(),
            &self.dir,
            self.name.as_str(),
        )?;
        self.is_ours(&self.name)
    }
}

/// 128 random bits from the kernel, as hexadecimal digits.
fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = bytes.get_mut(filled..).unwrap_or(&mut []);
        match rustix::rand::getrandom(rest, rustix::rand::GetRandomFlags::empty()) {
            Ok(n) => filled += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Reads the record `name` in `dir` as the Hub does (C94): opened with
/// `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY`, so that a link is
/// refused and a pipe returns at once; then only a regular file with one
/// name, owned by `owner`, of at most [`MAX_SIZE`] bytes, is read.
pub fn read_claims(dir: BorrowedFd<'_>, name: &str, owner: u32) -> io::Result<ExitRecord> {
    single(name)?;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP => invalid("the exit record is a link"),
        e => io::Error::new(
            io::Error::from(e).kind(),
            format!("cannot open the exit record: {e}"),
        ),
    })?;
    let stat = rustix::fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(invalid("the exit record is not a regular file"));
    }
    // A second name may be anywhere its maker could write, and changed
    // there (C120(6)): no claim.
    if stat.st_nlink != 1 {
        return Err(invalid(format!(
            "the exit record has {} names; a record has one",
            stat.st_nlink
        )));
    }
    if stat.st_uid != owner {
        return Err(invalid(format!(
            "the exit record belongs to user {}, not {owner}",
            stat.st_uid
        )));
    }
    if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > MAX_SIZE {
        return Err(invalid(format!(
            "the exit record is larger than {MAX_SIZE} bytes"
        )));
    }
    let mut content = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_SIZE + 1)
        .read_to_end(&mut content)?;
    if u64::try_from(content.len()).unwrap_or(u64::MAX) > MAX_SIZE {
        return Err(invalid(format!(
            "the exit record is larger than {MAX_SIZE} bytes"
        )));
    }
    ExitRecord::parse(&content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back_as_written() {
        for record in [
            ExitRecord::default(),
            ExitRecord {
                status: Some(3),
                signal: None,
                oom_kills: 2,
                deadline: false,
                moved_deadline: false,
                tree_limit: Some(false),
                failed: None,
            },
            ExitRecord {
                status: None,
                signal: Some(15),
                oom_kills: 0,
                deadline: true,
                moved_deadline: false,
                tree_limit: None,
                failed: None,
            },
            ExitRecord {
                status: Some(0),
                tree_limit: Some(true),
                ..ExitRecord::default()
            },
            ExitRecord {
                status: Some(143),
                deadline: true,
                moved_deadline: true,
                ..ExitRecord::default()
            },
            ExitRecord {
                status: Some(126),
                failed: Some(Failure::Env),
                ..ExitRecord::default()
            },
        ] {
            assert_eq!(
                ExitRecord::parse(record.to_text().as_bytes()).unwrap(),
                record
            );
        }
        assert!(ExitRecord::default().to_text().contains("deadline=false\n"));
        // C157(3): a record without the field (an older shim's) says
        // nothing of the tree limit either way.
        let older = ExitRecord::parse(b"status=251\noom_kills=0\ndeadline=false\n").unwrap();
        assert_eq!(older.tree_limit, None);
        assert_eq!(older.status, Some(251));
    }

    #[test]
    fn the_longest_record_fits_its_reservation() {
        let longest = ExitRecord {
            status: Some(i32::MIN),
            signal: Some(i32::MIN),
            oom_kills: u64::MAX,
            deadline: false,
            moved_deadline: false,
            tree_limit: Some(false),
            failed: Some(Failure::Relay),
        };
        assert!(longest.to_text().len() < 128, "{}", longest.to_text());
        assert!(longest.to_text().len() <= RESERVED_SIZE);
    }

    #[test]
    fn a_record_with_anything_else_is_refused() {
        for bad in [
            &b"status=x\n"[..],
            b"status=1\nstatus=2\n",
            b"exitcode=1\n",
            b"deadline=yes\n",
            b"tree_limit=1\n",
            b"tree_limit=true\ntree_limit=true\n",
            b"oom_kills=-1\n",
            b"no equals\n",
            b"failed=other\n",
            b"\xff=1\n",
        ] {
            assert!(ExitRecord::parse(bad).is_err(), "{bad:?}");
        }
    }
}
