//! The one archive in which trees cross between the Hub's ids and the
//! runtime's (C77, C90).
//!
//! The format is a subset of POSIX `ustar`: directories, regular files and
//! symbolic links kept as links, with their modes (set-user-id and
//! set-group-id bits never; the sticky bit is dropped) and the modification
//! time of files; every owner is 0 in the archive and the unpacking side
//! decides. A name is at most 255 bytes (the `prefix` and `name` fields), a
//! link's target at most 100. Nothing else is written or read: no hard
//! link, device, pipe, extended header of `pax` or GNU, or number in
//! base 256.
//!
//! Both sides apply the tree rules of [`crate::walk`]: `pack` walks the
//! tree by them, and refuses a tree whose sparse files hold more than
//! [`MAX_HOLES`] bytes of holes together (the archive has no sparse
//! entries, so a hole is written out as zeros); `unpack` refuses, naming the entry, a name that is
//! absolute, holds `..`, `.`, an empty part, a NUL or a control
//! character, an entry beneath a link or a file, a name already made, an
//! entry of another kind, a set-id bit, and more levels, entries or bytes
//! than its [`Limits`] allow. A size in a header is only ever counted:
//! content is copied through a fixed buffer, so a hostile size allocates
//! nothing, and the archive's end must come before the limits are passed.
//!
//! `unpack` makes every entry with `O_CREAT | O_EXCL | O_NOFOLLOW`
//! (`mkdirat`, `symlinkat`) relative to an open directory, and opens every
//! directory on the way with `O_DIRECTORY | O_NOFOLLOW`: a link in the
//! archive, or one made in the tree meanwhile, is never followed, and
//! nothing is made outside the tree. It never calls `mknodat` and never
//! sets a mode above 0777, so it makes no device and no set-id file. A
//! directory is made 0700 and given its own mode when the archive has
//! left it; a refused archive leaves directories 0700, and the caller
//! removes what was made.

pub use crate::{Limits, Refusal, Summary};

/// The file a refused `maint pack` writes beside the archive's name, in
/// the operation directory: the refusal, one line of at most
/// [`REFUSAL_MAX`] characters, for the Hub (a maintenance container has no
/// log).
pub const REFUSAL: &str = "refusal";

/// The most characters of a refusal written to [`REFUSAL`].
pub const REFUSAL_MAX: usize = 1024;

/// The exit status of a `maint pack` whose reading of the tree or writing
/// of the archive failed for a reason that is not the tree's content
/// (C139(4)): a fault of that side, which may be tried again; no
/// [`REFUSAL`] is written.
pub const PACK_FAULT: u8 = 6;
/// The exit status of a `maint pack` that found the disk or a quota full
/// while it wrote the archive (C139(4)); no [`REFUSAL`] is written.
pub const PACK_NO_SPACE: u8 = 7;

/// The first field of a [`REFUSAL`] of the tree's content.
pub const REFUSED_CONTENT: &str = "content: ";
/// The first field of a [`REFUSAL`] at a limit of size or entries.
pub const REFUSED_LIMIT: &str = "limit: ";

use crate::RefusalKind;
use crate::names;
use crate::walk::{self, Kind};
use rustix::fs::{FileType, Gid, Mode, OFlags, Timespec, Timestamps, Uid};
use rustix::io::Errno;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

const BLOCK: usize = 512;
/// The longest name a header holds: `prefix`, a slash, `name`.
pub const MAX_NAME: usize = 255;
/// The longest target of a link a header holds.
pub const MAX_LINK: usize = 100;
/// The most bytes of holes, in all the sparse files of a tree together,
/// that `pack` writes out as zeros: past it the tree is refused, so that
/// an archive is never much larger than what the tree really occupies.
pub const MAX_HOLES: u64 = 64 * 1024 * 1024;
/// The largest modification time an 11-digit octal field holds.
const MAX_TIME: i64 = 0o777_7777_7777;

fn octal(field: &mut [u8], value: u64) {
    // Digits, then a NUL: an 8-byte field holds 7 digits.
    let width = field.len().saturating_sub(1);
    let mut v = value;
    for at in (0..width).rev() {
        if let Some(byte) = field.get_mut(at) {
            *byte = b'0' + (v & 7) as u8;
        }
        v >>= 3;
    }
    if let Some(last) = field.last_mut() {
        *last = 0;
    }
}

/// The header of one entry. `name` is at most [`MAX_NAME`] bytes, already
/// checked.
fn header(
    name: &[u8],
    kind: u8,
    mode: u32,
    size: u64,
    mtime: i64,
    link: &[u8],
) -> Option<[u8; BLOCK]> {
    let mut h = [0u8; BLOCK];
    let (prefix, rest) = split_name(name)?;
    h.get_mut(..rest.len())?.copy_from_slice(rest);
    octal(h.get_mut(100..108)?, u64::from(mode & 0o777));
    octal(h.get_mut(108..116)?, 0);
    octal(h.get_mut(116..124)?, 0);
    octal(h.get_mut(124..136)?, size);
    octal(
        h.get_mut(136..148)?,
        u64::try_from(mtime.clamp(0, MAX_TIME)).unwrap_or(0),
    );
    *h.get_mut(156)? = kind;
    h.get_mut(157..157 + link.len())?.copy_from_slice(link);
    h.get_mut(257..263)?.copy_from_slice(b"ustar\0");
    h.get_mut(263..265)?.copy_from_slice(b"00");
    h.get_mut(345..345 + prefix.len())?.copy_from_slice(prefix);
    h.get_mut(148..156)?.copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
    let field = h.get_mut(148..156)?;
    octal(field.get_mut(..7)?, sum);
    *field.get_mut(7)? = b' ';
    Some(h)
}

/// `name` as the `prefix` and `name` fields: the name alone when it fits
/// in 100 bytes, else split at a slash with at most 155 bytes before it.
fn split_name(name: &[u8]) -> Option<(&[u8], &[u8])> {
    if name.len() <= 100 {
        return Some((&[], name));
    }
    if name.len() > MAX_NAME {
        return None;
    }
    let lowest = name.len().saturating_sub(101);
    (lowest..name.len().min(156))
        .filter(|at| name.get(*at) == Some(&b'/'))
        .map(|at| (name.get(..at), name.get(at + 1..)))
        .find_map(|(prefix, rest)| match (prefix, rest) {
            (Some(p), Some(r)) if !r.is_empty() && r.len() <= 100 && p.len() <= 155 => Some((p, r)),
            _ => None,
        })
}

fn write_all(out: &mut impl Write, bytes: &[u8], entry: &str) -> Result<(), Refusal> {
    out.write_all(bytes).map_err(|e| {
        Refusal::new(entry, format!("cannot be written to the archive: {e}"))
            .of(RefusalKind::of_write(&e))
    })
}

fn padding(size: u64) -> usize {
    let rest = (size % BLOCK as u64) as usize;
    if rest == 0 { 0 } else { BLOCK - rest }
}

/// Writes the tree as an archive into `out`, by the tree rules and within
/// `limits`. Nothing outside the tree is read: no link is followed and
/// every file is read through a descriptor opened without following one.
pub fn pack(
    tree: BorrowedFd<'_>,
    out: &mut impl Write,
    limits: Limits,
) -> Result<Summary, Refusal> {
    let zeros = [0u8; BLOCK];
    let mut holes = 0u64;
    let summary = walk::visit(tree, limits, &mut |entry| {
        let shown = entry.shown();
        let mut name = Vec::new();
        for (n, part) in entry.path.iter().enumerate() {
            if n > 0 {
                name.push(b'/');
            }
            name.extend_from_slice(part);
        }
        if entry.kind == Kind::Enter {
            name.push(b'/');
        }
        if name.len() > MAX_NAME {
            return Err(entry.refuse(format!(
                "has a name longer than the {MAX_NAME} bytes an archive holds"
            )));
        }
        let mode = entry.stat.st_mode;
        let mtime = entry.stat.st_mtime;
        let too_long = || entry.refuse("has a name the archive cannot hold");
        match entry.kind {
            Kind::Leave => Ok(()),
            Kind::Enter => {
                let h = header(&name, b'5', mode, 0, mtime, &[]).ok_or_else(too_long)?;
                write_all(out, &h, &shown)
            }
            // Never given by a walk with the archive's rules.
            Kind::Socket => Err(entry.refuse("is a socket, a pipe or a device")),
            Kind::Link => {
                let target =
                    rustix::fs::readlinkat(entry.parent, entry.name, Vec::new()).map_err(|e| {
                        entry
                            .refuse(format!("cannot be read: {e}"))
                            .of(RefusalKind::of_errno(e))
                    })?;
                let target = target.as_bytes();
                if target.len() > MAX_LINK {
                    return Err(entry.refuse(format!(
                        "is a link to a path longer than the {MAX_LINK} bytes an archive holds"
                    )));
                }
                if names::has_control(target) {
                    return Err(entry.refuse("is a link to a path with a control character"));
                }
                let h = header(&name, b'2', 0o777, 0, mtime, target).ok_or_else(too_long)?;
                write_all(out, &h, &shown)
            }
            Kind::File => {
                let file = walk::open_file(entry)?;
                let size = walk::size_of(entry.stat);
                let allowed = MAX_HOLES.saturating_sub(holes);
                match holes_in(file.as_fd(), entry.stat, size, allowed) {
                    Ok(Some(found)) => holes = holes.saturating_add(found),
                    Ok(None) => {
                        return Err(entry.refuse(format!(
                            "is a sparse file: the tree's holes come to more than the \
                             {MAX_HOLES} bytes an archive writes out"
                        )));
                    }
                    Err(e) => {
                        return Err(entry
                            .refuse(format!("cannot be read: {e}"))
                            .of(RefusalKind::of_io(&e)));
                    }
                }
                let h = header(&name, b'0', mode, size, mtime, &[]).ok_or_else(too_long)?;
                write_all(out, &h, &shown)?;
                let mut source = std::fs::File::from(file).take(size);
                let copied = io::copy(&mut source, out).map_err(|e| {
                    entry
                        .refuse(format!("cannot be copied into the archive: {e}"))
                        .of(RefusalKind::of_write(&e))
                })?;
                if copied != size {
                    return Err(entry.refuse("changed while it was packed"));
                }
                write_all(out, zeros.get(..padding(size)).unwrap_or(&[]), &shown)
            }
        }
    })?;
    write_all(out, &zeros, "")?;
    write_all(out, &zeros, "")?;
    out.flush().map_err(|e| {
        Refusal::new("", format!("the archive cannot be written: {e}"))
            .of(RefusalKind::of_write(&e))
    })?;
    Ok(summary)
}

/// The bytes of holes in the open file of `size` bytes, found with
/// `SEEK_DATA` and `SEEK_HOLE`; `None` once they are more than `allowed`.
/// A file with as many blocks as bytes has none and is not looked at
/// further; a file system that cannot tell says the whole file is data.
/// Leaves the file at its start.
fn holes_in(
    file: BorrowedFd<'_>,
    stat: &rustix::fs::Stat,
    size: u64,
    allowed: u64,
) -> io::Result<Option<u64>> {
    let blocks = u64::try_from(stat.st_blocks)
        .unwrap_or(0)
        .saturating_mul(512);
    if blocks >= size {
        return Ok(Some(0));
    }
    let mut at = 0u64;
    let mut holes = 0u64;
    while at < size {
        let data = match rustix::fs::seek(file, rustix::fs::SeekFrom::Data(at)) {
            Ok(data) => data.min(size),
            // No data after `at`: the rest is a hole.
            Err(Errno::NXIO) => size,
            Err(e) => return Err(e.into()),
        };
        holes = holes.saturating_add(data - at);
        if holes > allowed {
            return Ok(None);
        }
        if data >= size {
            break;
        }
        at = rustix::fs::seek(file, rustix::fs::SeekFrom::Hole(data))?.min(size);
        if at <= data {
            break;
        }
    }
    rustix::fs::seek(file, rustix::fs::SeekFrom::Start(0))?;
    Ok(Some(holes))
}

/// A number of a header: octal digits after optional spaces, ended by a
/// NUL, a space or the field's end. Base 256 and anything else: `None`.
fn parse_octal(field: &[u8]) -> Option<u64> {
    let mut value: u64 = 0;
    let mut digits = 0;
    let mut ended = false;
    for b in field {
        match *b {
            b' ' if digits == 0 && !ended => {}
            b'0'..=b'7' if !ended => {
                value = value.checked_mul(8)?.checked_add(u64::from(*b - b'0'))?;
                digits += 1;
            }
            0 | b' ' => ended = true,
            _ => return None,
        }
    }
    (digits > 0).then_some(value)
}

/// The text of a field up to its first NUL.
fn text(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
    field.get(..end).unwrap_or(&[])
}

/// What one header says.
struct Header {
    /// The name as written, for messages.
    raw: Vec<u8>,
    kind: u8,
    mode: u32,
    size: u64,
    mtime: i64,
    link: Vec<u8>,
}

fn parse_header(h: &[u8; BLOCK]) -> Result<Header, Refusal> {
    let field = |range: std::ops::Range<usize>| h.get(range).unwrap_or(&[]);
    let name = text(field(0..100));
    let prefix = text(field(345..500));
    let mut raw = Vec::new();
    if !prefix.is_empty() {
        raw.extend_from_slice(prefix);
        raw.push(b'/');
    }
    raw.extend_from_slice(name);
    let shown = names::show(&raw);
    let refuse = |why: &str| Refusal::new(shown.clone(), why.to_owned());
    let mut summed = *h;
    if let Some(sum) = summed.get_mut(148..156) {
        sum.copy_from_slice(b"        ");
    }
    let sum: u64 = summed.iter().map(|b| u64::from(*b)).sum();
    if parse_octal(field(148..156)) != Some(sum) {
        return Err(refuse(
            "has a header whose checksum is wrong: this is not an archive of the Hub's",
        ));
    }
    if field(257..263) != b"ustar\0" || field(263..265) != b"00" {
        return Err(refuse("has a header that is not POSIX ustar"));
    }
    let mode =
        parse_octal(field(100..108)).ok_or_else(|| refuse("has a mode that is not a number"))?;
    let size =
        parse_octal(field(124..136)).ok_or_else(|| refuse("has a size that is not a number"))?;
    let mtime =
        parse_octal(field(136..148)).ok_or_else(|| refuse("has a time that is not a number"))?;
    Ok(Header {
        raw,
        kind: h.get(156).copied().unwrap_or(0),
        mode: u32::try_from(mode).unwrap_or(u32::MAX),
        size,
        mtime: i64::try_from(mtime).unwrap_or(0),
        link: text(field(157..257)).to_vec(),
    })
}

/// Reads one block; `None` at the end of the input before any byte of it.
fn read_block(input: &mut impl Read) -> Result<Option<[u8; BLOCK]>, Refusal> {
    let mut block = [0u8; BLOCK];
    let mut done = 0;
    while done < BLOCK {
        let Some(rest) = block.get_mut(done..) else {
            break;
        };
        match input.read(rest) {
            Ok(0) if done == 0 => return Ok(None),
            Ok(0) => return Err(Refusal::new("", "the archive ends inside a block")),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                return Err(Refusal::new("", format!("the archive cannot be read: {e}"))
                    .of(RefusalKind::of_io(&e)));
            }
        }
    }
    Ok(Some(block))
}

/// An open directory on the way to the next entry.
struct Open {
    name: Vec<u8>,
    fd: OwnedFd,
    /// The mode to give it when the archive leaves it: `Some` for one
    /// this unpacking made.
    mode: Option<u32>,
}

/// Leaves a directory: one this unpacking made gets its owner and its
/// mode only now, so that its new owner cannot write into it while the
/// archive does.
fn close(
    open: Open,
    owner: Option<(Uid, Gid)>,
    refuse: impl Fn(String) -> Refusal,
) -> Result<(), Refusal> {
    if let Some(mode) = open.mode {
        if let Some((uid, gid)) = owner {
            rustix::fs::fchown(&open.fd, Some(uid), Some(gid)).map_err(|e| {
                refuse(format!("cannot be given its owner: {e}")).of(RefusalKind::of_make(e))
            })?;
        }
        rustix::fs::fchmod(&open.fd, Mode::from_bits_truncate(mode)).map_err(|e| {
            refuse(format!("cannot be given its mode: {e}")).of(RefusalKind::of_make(e))
        })?;
    }
    Ok(())
}

/// Unpacks the archive into the directory `into`, as the caller's own.
pub fn unpack(
    input: &mut impl Read,
    into: BorrowedFd<'_>,
    limits: Limits,
) -> Result<Summary, Refusal> {
    unpack_as(input, into, limits, None)
}

/// Unpacks the archive into the directory `into`, which must be empty;
/// with `owner`, every entry made is given to that user and group (links
/// themselves, what they point to not looked at).
pub fn unpack_as(
    input: &mut impl Read,
    into: BorrowedFd<'_>,
    limits: Limits,
    owner: Option<(u32, u32)>,
) -> Result<Summary, Refusal> {
    let mut summary = Summary::default();
    let mut stack: Vec<Open> = Vec::new();
    let owner = owner.map(|(u, g)| (Uid::from_raw(u), Gid::from_raw(g)));
    // Into an empty directory only: every directory an entry lies in is
    // then one the archive made.
    match walk::is_empty(into) {
        Ok(true) => {}
        Ok(false) => {
            return Err(Refusal::new(
                "",
                "the directory to unpack into is not empty",
            ));
        }
        Err(e) => {
            return Err(Refusal::new(
                "",
                format!("the directory to unpack into cannot be read: {e}"),
            ));
        }
    }
    loop {
        let Some(block) = read_block(input)? else {
            return Err(Refusal::new("", "the archive ends before its end marker"));
        };
        if block.iter().all(|b| *b == 0) {
            // The end: a second block of zeros, or the input's end.
            match read_block(input)? {
                Some(second) if second.iter().all(|b| *b == 0) => break,
                None => break,
                Some(_) => {
                    return Err(Refusal::new(
                        "",
                        "the archive has an entry after a block of zeros",
                    ));
                }
            }
        }
        let h = parse_header(&block)?;
        let shown = names::show(&h.raw);
        let refuse = |why: String| Refusal::new(shown.clone(), why);
        if summary.entries >= limits.max_entries {
            return Err(refuse(format!(
                "is one entry more than the {} allowed",
                limits.max_entries
            ))
            .of(RefusalKind::Limit));
        }
        let kind = match h.kind {
            b'0' | 0 => Kind::File,
            b'5' => Kind::Enter,
            b'2' => Kind::Link,
            b'1' => return Err(refuse("is a hard link".to_owned())),
            b'3' | b'4' => return Err(refuse("is a device".to_owned())),
            b'6' => return Err(refuse("is a pipe".to_owned())),
            _ => return Err(refuse("is of a kind the archive may not hold".to_owned())),
        };
        if h.mode & 0o6000 != 0 {
            return Err(refuse("has a set-user-id or set-group-id bit".to_owned()));
        }
        if kind != Kind::File && h.size != 0 {
            return Err(refuse("has content but is not a regular file".to_owned()));
        }
        // The name: relative, plain parts, no control character.
        let mut raw = h.raw.as_slice();
        if kind == Kind::Enter {
            raw = raw.strip_suffix(b"/").unwrap_or(raw);
        }
        if raw.first() == Some(&b'/') {
            return Err(refuse("has an absolute name".to_owned()));
        }
        let parts: Vec<&[u8]> = raw.split(|b| *b == b'/').collect();
        if parts.iter().any(|p| *p == b"..") {
            return Err(refuse("has `..` in its name".to_owned()));
        }
        if parts.iter().any(|p| !names::is_single(p)) {
            return Err(refuse("has an empty part or `.` in its name".to_owned()));
        }
        if names::has_control(raw) {
            return Err(refuse("has a control character in its name".to_owned()));
        }
        let depth = u32::try_from(parts.len()).unwrap_or(u32::MAX);
        if depth > limits.depth() {
            return Err(refuse(format!(
                "is deeper than the {} levels allowed",
                limits.depth()
            )));
        }
        let (Some((last, dirs)), true) = (parts.split_last(), depth > 0) else {
            return Err(refuse("has no name".to_owned()));
        };
        if kind == Kind::File {
            let bytes = summary.bytes.saturating_add(h.size);
            if bytes > limits.max_bytes {
                return Err(refuse(format!(
                    "makes the tree larger than the {} bytes allowed",
                    limits.max_bytes
                ))
                .of(RefusalKind::Limit));
            }
        }
        // Leave the directories the entry is not in; open those it is in.
        let common = stack
            .iter()
            .zip(dirs.iter())
            .take_while(|(open, part)| open.name.as_slice() == **part)
            .count();
        while stack.len() > common {
            if let Some(open) = stack.pop() {
                let name = names::show(&open.name);
                close(open, owner, |why| Refusal::new(name.clone(), why))?;
            }
        }
        // Every directory an entry lies in is one the archive made and
        // has not left: the target was empty, and a directory the archive
        // has left already has its owner and mode, so nothing more is
        // written into it.
        if let Some(part) = dirs.get(common) {
            let parent = stack.last().map_or(into, |open| open.fd.as_fd());
            return Err(
                match rustix::fs::statat(parent, *part, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) if walk::file_type(&stat) == FileType::Directory => {
                        refuse("lies in a directory the archive has left already".to_owned())
                    }
                    Ok(_) => refuse("lies beneath a link or a file".to_owned()),
                    Err(_) => {
                        refuse("lies in a directory the archive has not made before it".to_owned())
                    }
                },
            );
        }
        let parent = stack.last().map_or(into, |open| open.fd.as_fd());
        let made = |e: Errno| match e {
            Errno::EXIST => refuse("is in the archive twice, or is in the tree already".to_owned()),
            e => refuse(format!("cannot be made: {e}")).of(RefusalKind::of_make(e)),
        };
        let mode = h.mode & 0o777;
        match kind {
            Kind::Enter | Kind::Leave => {
                rustix::fs::mkdirat(parent, *last, Mode::from_bits_truncate(0o700))
                    .map_err(made)?;
                let fd = rustix::fs::openat(parent, *last, walk::DIR_FLAGS, Mode::empty())
                    .map_err(|_| {
                        refuse("was swapped for something else while it was made".to_owned())
                    })?;
                stack.push(Open {
                    name: last.to_vec(),
                    fd,
                    mode: Some(mode),
                });
                summary.directories += 1;
            }
            // An archive's header never names a socket.
            Kind::Socket => return Err(refuse("is a socket, a pipe or a device".to_owned())),
            Kind::Link => {
                if h.link.is_empty() {
                    return Err(refuse("is a link to nothing".to_owned()));
                }
                if names::has_control(&h.link) {
                    return Err(refuse(
                        "is a link to a path with a control character".to_owned(),
                    ));
                }
                rustix::fs::symlinkat(h.link.as_slice(), parent, *last).map_err(made)?;
                if let Some((uid, gid)) = owner {
                    walk::chown_link_at(parent, last, None, uid, gid).map_err(refuse)?;
                }
                summary.links += 1;
            }
            Kind::File => {
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::NOCTTY
                    | OFlags::CLOEXEC;
                let fd = rustix::fs::openat(parent, *last, flags, Mode::from_bits_truncate(0o600))
                    .map_err(made)?;
                let stat = rustix::fs::fstat(&fd).map_err(|e| {
                    refuse(format!("cannot be looked at: {e}")).of(RefusalKind::of_make(e))
                })?;
                if walk::file_type(&stat) != FileType::RegularFile {
                    return Err(refuse(
                        "was swapped for something else while it was made".to_owned(),
                    ));
                }
                let mut file = std::fs::File::from(fd);
                let copied =
                    io::copy(&mut input.by_ref().take(h.size), &mut file).map_err(|e| {
                        refuse(format!("cannot be written: {e}")).of(RefusalKind::of_write(&e))
                    })?;
                if copied != h.size {
                    return Err(refuse(
                        "is cut short: the archive ends inside it".to_owned(),
                    ));
                }
                let mut pad = [0u8; BLOCK];
                input
                    .read_exact(pad.get_mut(..padding(h.size)).unwrap_or(&mut []))
                    .map_err(|_| refuse("is cut short: the archive ends inside it".to_owned()))?;
                let time = Timespec {
                    tv_sec: h.mtime,
                    tv_nsec: 0,
                };
                let _ = rustix::fs::futimens(
                    &file,
                    &Timestamps {
                        last_access: time,
                        last_modification: time,
                    },
                );
                if let Some((uid, gid)) = owner {
                    rustix::fs::fchown(&file, Some(uid), Some(gid)).map_err(|e| {
                        refuse(format!("cannot be given its owner: {e}"))
                            .of(RefusalKind::of_make(e))
                    })?;
                }
                rustix::fs::fchmod(&file, Mode::from_bits_truncate(mode)).map_err(|e| {
                    refuse(format!("cannot be given its mode: {e}")).of(RefusalKind::of_make(e))
                })?;
                summary.files += 1;
                summary.bytes = summary.bytes.saturating_add(h.size);
            }
        }
        summary.entries += 1;
        summary.depth = summary.depth.max(depth);
    }
    while let Some(open) = stack.pop() {
        let name = names::show(&open.name);
        close(open, owner, |why| Refusal::new(name.clone(), why))?;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_octal_and_nothing_else() {
        assert_eq!(parse_octal(b"0000755\0"), Some(0o755));
        assert_eq!(parse_octal(b"  755 \0"), Some(0o755));
        assert_eq!(parse_octal(b"\0\0\0"), None);
        assert_eq!(parse_octal(b"0008\0"), None);
        assert_eq!(parse_octal(b"\x80\0\0\0\0\0\0\x01"), None);
        assert_eq!(parse_octal(b"7 7"), None);
        assert_eq!(parse_octal(&[b'7'; 40]), None);
    }

    #[test]
    fn a_long_name_is_split_at_a_slash() {
        let name = [vec![b'a'; 150], b"/".to_vec(), vec![b'b'; 99]].concat();
        let (prefix, rest) = split_name(&name).unwrap();
        assert_eq!((prefix.len(), rest.len()), (150, 99));
        assert!(split_name(&[b'a'; 200]).is_none());
        assert!(split_name(&[b'a'; 256]).is_none());
        let h = header(&name, b'0', 0o644, 5, 0, &[]).unwrap();
        let parsed = parse_header(&h).unwrap();
        assert_eq!(parsed.raw, name);
        assert_eq!((parsed.mode, parsed.size), (0o644, 5));
    }

    /// A writer whose every write fails with `errno`.
    struct Failing(i32);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(self.0))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(self.0))
        }
    }

    fn tree_dir(path: &std::path::Path) -> OwnedFd {
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    }

    const WIDE: Limits = Limits {
        max_bytes: u64::MAX,
        max_entries: u64::MAX,
        max_depth: 128,
    };

    /// C139(4), H5: a refusal at a limit and one of the content are told
    /// apart by the refusal's kind, never by its words: an entry whose
    /// name holds a limit's words, refused for its kind of file, is the
    /// content's; a tree over the bytes or the entries allowed is a
    /// limit's. Mutation caught: a limit's refusal left of the content's
    /// kind (it would be "refused", not "too large").
    #[test]
    fn a_refusal_says_whether_a_limit_or_the_content_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"0123456789ab").unwrap();
        let fd = tree_dir(dir.path());
        let small = Limits {
            max_bytes: 10,
            ..WIDE
        };
        let r = pack(fd.as_fd(), &mut Vec::new(), small).unwrap_err();
        assert_eq!(r.kind, RefusalKind::Limit, "{r}");
        let few = Limits {
            max_entries: 0,
            ..WIDE
        };
        let r = pack(fd.as_fd(), &mut Vec::new(), few).unwrap_err();
        assert_eq!(r.kind, RefusalKind::Limit, "{r}");

        let hostile = tempfile::tempdir().unwrap();
        let name = "makes the tree larger than the 10 bytes allowed";
        let made = rustix::fs::mknodat(
            rustix::fs::CWD,
            hostile.path().join(name),
            FileType::Fifo,
            Mode::from_bits_truncate(0o600),
            0,
        );
        made.unwrap();
        let r = pack(tree_dir(hostile.path()).as_fd(), &mut Vec::new(), WIDE).unwrap_err();
        assert!(r.to_string().contains("bytes allowed"), "{r}");
        assert_eq!(r.kind, RefusalKind::Content, "{r}");
    }

    /// C139(4), H3: a write of the archive that fails is the writing side's
    /// fault, never the tree's refusal: a full disk is told apart, and any
    /// other error is a fault to be tried again. Mutation caught: the
    /// writer's error left of the content's kind.
    #[test]
    fn a_failed_write_of_the_archive_is_not_the_trees_refusal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"data").unwrap();
        let fd = tree_dir(dir.path());
        for (errno, kind) in [
            (rustix::io::Errno::NOSPC, RefusalKind::NoSpace),
            (rustix::io::Errno::DQUOT, RefusalKind::NoSpace),
            (rustix::io::Errno::IO, RefusalKind::Io),
            (rustix::io::Errno::ACCESS, RefusalKind::Io),
        ] {
            let r = pack(fd.as_fd(), &mut Failing(errno.raw_os_error()), WIDE).unwrap_err();
            assert_eq!(r.kind, kind, "{errno}: {r}");
        }
        // Reading: an error of the kernel is a fault, a permission the
        // content's.
        assert_eq!(
            RefusalKind::of_errno(rustix::io::Errno::IO),
            RefusalKind::Io
        );
        assert_eq!(
            RefusalKind::of_errno(rustix::io::Errno::ACCESS),
            RefusalKind::Content
        );
        // R12: making or changing an entry in the unpacker's own tree: a
        // permission, a read-only system or a fault is the unpacker's;
        // only a name the system cannot take is the archive's.
        for (errno, kind) in [
            (rustix::io::Errno::ACCESS, RefusalKind::Io),
            (rustix::io::Errno::PERM, RefusalKind::Io),
            (rustix::io::Errno::ROFS, RefusalKind::Io),
            (rustix::io::Errno::IO, RefusalKind::Io),
            (rustix::io::Errno::NOSPC, RefusalKind::NoSpace),
            (rustix::io::Errno::NAMETOOLONG, RefusalKind::Content),
        ] {
            assert_eq!(RefusalKind::of_make(errno), kind, "{errno}");
        }
    }

    /// [R12] Unpacking into a tree the unpacker cannot write is its own
    /// fault, never the content's refusal. Mutation caught: `of_errno`
    /// for the unpacker's own writes.
    #[test]
    fn an_unpacking_that_cannot_write_its_own_tree_is_a_fault() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("index.html"), "ok").unwrap();
        let fd = rustix::fs::open(&src, walk::DIR_FLAGS, Mode::empty()).unwrap();
        let mut archive = Vec::new();
        pack(fd.as_fd(), &mut archive, WIDE).unwrap();
        let into = tmp.path().join("into");
        std::fs::create_dir(&into).unwrap();
        std::fs::set_permissions(&into, std::fs::Permissions::from_mode(0o500)).unwrap();
        let target = rustix::fs::open(&into, walk::DIR_FLAGS, Mode::empty()).unwrap();
        if rustix::fs::mkdirat(target.as_fd(), "probe", Mode::from_bits_truncate(0o700)).is_ok() {
            // Root writes it anyway: nothing to try here.
            return;
        }
        let r = unpack(&mut archive.as_slice(), target.as_fd(), WIDE).unwrap_err();
        assert_eq!(r.kind, RefusalKind::Io, "{r}");
    }
}
