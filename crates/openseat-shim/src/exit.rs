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
//! failed=env        what failed before the command started: `log`, `env`,
//!                   `relay` or `start`; only then
//! ```
//!
//! The workload runs as the same id as the shim and can write in the same
//! directory, so whatever the record says is a claim of the workload's
//! about its own end: the Hub takes the exit status from Podman, and the
//! rest from here only as claims (C94). The shim makes the record hard to
//! get wrong all the same: it writes it only after the workload and every
//! other process of the container has ended and been reaped, into a new
//! file of its own (`O_CREAT | O_EXCL | O_NOFOLLOW`) whose name has 128
//! random bits from the kernel, so that content cannot take it in advance,
//! and then renames it over the record's name: a link or file the content
//! left at that name is replaced, never followed or appended to. Where the
//! shim is not the first process of a pid namespace, a process of the
//! workload that it could not end may still change the record afterwards. [`read_claims`] reads without
//! following a link or blocking, and only a regular file of the expected
//! owner.

use crate::names;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;

/// The largest record.
pub const MAX_SIZE: u64 = 4096;

/// How the workload ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExitRecord {
    pub status: Option<i32>,
    pub signal: Option<i32>,
    pub oom_kills: u64,
    pub deadline: bool,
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
                "failed" => record.failed = Some(Failure::parse(value).ok_or_else(bad)?),
                _ => return Err(invalid("the exit record has a key it may not have")),
            }
            seen.push(key);
        }
        Ok(record)
    }

    /// Writes the record as `name` in `dir`: into a new file with a random
    /// name (`.<name>.<32 hex digits>`; a name that is taken is replaced
    /// by another random one, as often as needed), then renamed over
    /// `name`, so that whatever was at that name is replaced and not
    /// followed. A directory at that name is removed first. The file is
    /// mode 0640, so that the Hub's entry on the directory (C91) reaches
    /// it.
    pub fn write(&self, dir: BorrowedFd<'_>, name: &str) -> io::Result<()> {
        single(name)?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let (fresh, fd) = loop {
            let fresh = format!(".{name}.{}", random_hex()?);
            match rustix::fs::openat(dir, fresh.as_str(), flags, Mode::from_bits_truncate(0o600)) {
                Ok(fd) => break (fresh, fd),
                // Taken: content cannot guess the next one.
                Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        };
        let written = (|| {
            rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o640))?;
            let mut file = std::fs::File::from(fd);
            file.write_all(self.to_text().as_bytes())?;
            file.sync_all()?;
            match rustix::fs::renameat(dir, fresh.as_str(), dir, name) {
                Err(Errno::ISDIR | Errno::NOTEMPTY | Errno::EXIST) => {
                    crate::walk::remove(dir, std::ffi::OsStr::new(name))?;
                    rustix::fs::renameat(dir, fresh.as_str(), dir, name).map_err(io::Error::from)
                }
                other => other.map_err(io::Error::from),
            }
        })();
        if written.is_err() {
            let _ = rustix::fs::unlinkat(dir, fresh.as_str(), AtFlags::empty());
        }
        written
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
/// refused and a pipe returns at once; then only a regular file owned by
/// `owner`, of at most [`MAX_SIZE`] bytes, is read.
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
                failed: None,
            },
            ExitRecord {
                status: None,
                signal: Some(15),
                oom_kills: 0,
                deadline: true,
                failed: None,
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
    }

    #[test]
    fn a_record_with_anything_else_is_refused() {
        for bad in [
            &b"status=x\n"[..],
            b"status=1\nstatus=2\n",
            b"exitcode=1\n",
            b"deadline=yes\n",
            b"oom_kills=-1\n",
            b"no equals\n",
            b"failed=other\n",
            b"\xff=1\n",
        ] {
            assert!(ExitRecord::parse(bad).is_err(), "{bad:?}");
        }
    }
}
