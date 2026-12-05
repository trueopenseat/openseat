//! The environment file: the Hub writes an instance's variables into the
//! runtime directory, and the shim reads them and removes the file before
//! the workload starts (C75, C91; S8-7). The variables never pass through
//! the container's stored configuration.
//!
//! The file is a sequence of `NAME=VALUE` entries, each ended by a NUL
//! byte. A name matches `[A-Za-z_][A-Za-z0-9_]*`; a value holds no NUL.
//! The whole file is at most [`MAX_SIZE`] bytes.

use crate::names;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStringExt;

/// The largest environment file.
pub const MAX_SIZE: u64 = 1024 * 1024;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Whether `name` may name a variable.
pub fn is_name(name: &[u8]) -> bool {
    match name.split_first() {
        Some((first, rest)) => {
            (first.is_ascii_alphabetic() || *first == b'_')
                && rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        }
        None => false,
    }
}

/// The file's content for these variables.
pub fn encode(vars: &BTreeMap<String, String>) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for (name, value) in vars {
        if !is_name(name.as_bytes()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{}` cannot name a variable", names::show(name.as_bytes())),
            ));
        }
        if value.as_bytes().contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the value of `{name}` holds a NUL byte"),
            ));
        }
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
        out.push(0);
    }
    if u64::try_from(out.len()).unwrap_or(u64::MAX) > MAX_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the variables take more than the {MAX_SIZE} bytes an environment file holds"),
        ));
    }
    Ok(out)
}

/// The variables of a file's content.
pub fn decode(content: &[u8]) -> io::Result<Vec<(OsString, OsString)>> {
    let Some(body) = content.strip_suffix(&[0]) else {
        return if content.is_empty() {
            Ok(Vec::new())
        } else {
            Err(invalid("the environment file does not end with a NUL byte"))
        };
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (n, entry) in body.split(|b| *b == 0).enumerate() {
        let Some(at) = entry.iter().position(|b| *b == b'=') else {
            return Err(invalid(format!(
                "entry {} of the environment file has no `=`",
                n + 1
            )));
        };
        let (name, value) = (
            entry.get(..at).unwrap_or(&[]),
            entry.get(at + 1..).unwrap_or(&[]),
        );
        if !is_name(name) {
            return Err(invalid(format!(
                "entry {} of the environment file has a name that cannot name a variable",
                n + 1
            )));
        }
        if !seen.insert(name.to_vec()) {
            return Err(invalid(format!(
                "the environment file names `{}` twice",
                names::show(name)
            )));
        }
        out.push((
            OsString::from_vec(name.to_vec()),
            OsString::from_vec(value.to_vec()),
        ));
    }
    Ok(out)
}

/// Writes the file `name` in `dir` with exactly `mode`. Fails if the name
/// exists, whatever it is; never follows a link.
pub fn write(
    dir: BorrowedFd<'_>,
    name: &str,
    vars: &BTreeMap<String, String>,
    mode: u32,
) -> io::Result<()> {
    if !names::is_single(name.as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not a single name", names::show(name.as_bytes())),
        ));
    }
    let content = encode(vars)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::from_bits_truncate(0o600))?;
    rustix::fs::fchmod(&fd, Mode::from_bits_truncate(mode & 0o777))?;
    let mut file = std::fs::File::from(fd);
    file.write_all(&content)?;
    file.sync_all()
}

/// Reads the file `name` in `dir` and removes it, then returns its
/// variables. A link, anything but a regular file (a pipe is opened
/// without blocking and refused), a file with more than one hard link and
/// one larger than [`MAX_SIZE`] are refused. The file is removed before
/// its content is decoded, so that a file that is refused for its content
/// is not left behind.
pub fn read_and_remove(dir: BorrowedFd<'_>, name: &str) -> io::Result<Vec<(OsString, OsString)>> {
    if !names::is_single(name.as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not a single name", names::show(name.as_bytes())),
        ));
    }
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP => invalid("the environment file is a link"),
        e => io::Error::new(
            io::Error::from(e).kind(),
            format!("cannot open the environment file: {e}"),
        ),
    })?;
    let stat = rustix::fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(invalid("the environment file is not a regular file"));
    }
    if stat.st_nlink != 1 {
        return Err(invalid("the environment file has more than one hard link"));
    }
    let mut content = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_SIZE + 1)
        .read_to_end(&mut content)?;
    rustix::fs::unlinkat(dir, name, AtFlags::empty()).map_err(|e| {
        io::Error::new(
            io::Error::from(e).kind(),
            format!("cannot remove the environment file: {e}"),
        )
    })?;
    if u64::try_from(content.len()).unwrap_or(u64::MAX) > MAX_SIZE {
        return Err(invalid(format!(
            "the environment file is larger than {MAX_SIZE} bytes"
        )));
    }
    decode(&content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_go_through_the_file_unchanged() {
        let vars = BTreeMap::from([
            ("A".to_owned(), "one".to_owned()),
            ("_B2".to_owned(), "x=y\nz".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ]);
        let content = encode(&vars).unwrap();
        let back: BTreeMap<String, String> = decode(&content)
            .unwrap()
            .into_iter()
            .map(|(n, v)| (n.into_string().unwrap(), v.into_string().unwrap()))
            .collect();
        assert_eq!(back, vars);
        assert_eq!(decode(b"").unwrap(), Vec::new());
    }

    #[test]
    fn a_bad_name_or_entry_is_refused() {
        for name in ["", "1A", "A-B", "A B", "Ä"] {
            let vars = BTreeMap::from([(name.to_owned(), "v".to_owned())]);
            assert!(encode(&vars).is_err(), "{name:?}");
        }
        let nul = BTreeMap::from([("A".to_owned(), "a\0b".to_owned())]);
        assert!(encode(&nul).is_err());
        let big = BTreeMap::from([("A".to_owned(), "x".repeat(1024 * 1024))]);
        assert!(encode(&big).is_err());
        for bad in [
            &b"A=1"[..],
            b"NOEQUALS\0",
            b"=v\0",
            b"A=1\0A=2\0",
            b"1=x\0",
            b"A=1\0\0",
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }
}
