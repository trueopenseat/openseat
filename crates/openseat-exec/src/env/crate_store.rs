//! The crates that Rust builds downloaded, kept for later builds (RS-22).
//!
//! An archive is kept under its SHA-256, and is hashed again each time it is
//! given to a build: whoever fetched it, it is what the registry serves for
//! the checksum in the lockfile.
//!
//! Strangers write the archives, and the Hub unpacks them. So only regular
//! files and directories are taken, and only beneath `<name>-<version>/`.
//! Nothing is replaced, no link is ever made, and the directory they are
//! written to is new and the Hub's alone: a plain relative path cannot leave
//! it. What is read into memory and what is written to the disk are limited.
//! An archive that breaks a rule is not used, and then none is (RS-45).

use super::{disk_is_low, hex, remove_tree};
use flate2::read::GzDecoder;
use openseat_types::id::BuildId;
use openseat_types::paths::Layout;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, BufReader, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tar::EntryType;

/// The largest archive that is kept.
const MAX_ARCHIVE: u64 = 200 << 20;
/// What is taken in from one build, in files looked at and in bytes.
const MAX_INCOMING: usize = 10_000;
const MAX_INCOMING_BYTES: u64 = 4 << 30;
/// The files and directories of one crate.
const MAX_ENTRIES: u64 = 20_000;
/// The longest path in a crate, the longest part of one, and the most parts.
const MAX_PATH: usize = 1024;
const MAX_PART: usize = 255;
const MAX_DEPTH: usize = 64;
/// The most that one entry may have beside its data: its header and its
/// long name, which are held in memory.
const MAX_HEAD: u64 = 1 << 20;
/// What an archive may unpack to, as Cargo itself limits it: this much, or
/// this many times its own size if that is more.
const MAX_UNPACKED: u64 = 512 << 20;
const MAX_RATIO: u64 = 20;
/// The disk's block, for what a small file takes.
const BLOCK: u64 = 4096;
/// How the name of an archive begins while it is written.
pub const UNFINISHED: &str = ".new-";
/// The file that Cargo reads in each crate of a directory source, and the
/// one it writes itself and takes from no archive.
const CHECKSUM_FILE: &str = ".cargo-checksum.json";
const CARGO_OK: &str = ".cargo-ok";

/// The time of every file whose time must not change from build to build
/// (D21): the first second of the year 2000.
pub fn fixed_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800)
}

/// A crate that the lockfile takes from a registry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Wanted {
    pub name: String,
    pub version: String,
    pub sha256: String,
    /// `crates-io`, or the name of a listed registry.
    pub registry: String,
}

impl Wanted {
    /// `<name>-<version>`: the one directory of the archive.
    fn top(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }

    /// The name of the unpacked directory. It has a part of the checksum:
    /// other bytes under the same name and version have another path, and
    /// Cargo compiles them again (D21).
    fn dir(&self) -> String {
        format!("{}-{}", self.top(), &self.sha256[..16])
    }

    /// The texts come from a project's lockfile and become names of files.
    fn is_plain(&self) -> bool {
        let plain = |text: &str, also: &[u8]| {
            (1..=100).contains(&text.len())
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || also.contains(&b))
        };
        plain(&self.name, b"-_")
            && plain(&self.version, b"-+.")
            && plain(&self.registry, b"-_")
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

/// What was unpacked for a build.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unpacked {
    /// Each registry with the directory of its crates.
    pub registries: Vec<(String, PathBuf)>,
    pub crates: u64,
    /// What they take on the disk.
    pub bytes: u64,
}

/// Why the store is not used for a build. The text goes into the build's
/// log: it names no place of the Hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unusable(pub String);

impl Unusable {
    fn io(what: &str, e: &io::Error) -> Unusable {
        tracing::warn!("the store of crates: {what}: {e}");
        Unusable(format!("{what} ({})", e.kind()))
    }
}

/// The archives this Hub keeps.
#[derive(Clone, Debug)]
pub struct CrateStore {
    archives: PathBuf,
}

/// Makes a directory and those above it that are missing, for the Hub alone.
pub(super) fn make_private(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Opens a file to read, which must be a regular one and no link.
fn open_plain(path: &Path) -> io::Result<File> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// Copies at most `limit` bytes and says their SHA-256 and how many they
/// are. What is longer is an error.
fn copy_hashed(from: &mut impl Read, to: &mut impl Write, limit: u64) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = from.read(&mut buffer)?;
        if n == 0 {
            return Ok((hex(&hasher.finalize()), size));
        }
        size += n as u64;
        if size > limit {
            return Err(io::Error::other("larger than an archive may be"));
        }
        hasher.update(&buffer[..n]);
        to.write_all(&buffer[..n])?;
    }
}

impl CrateStore {
    pub fn new(layout: &Layout) -> CrateStore {
        CrateStore {
            archives: layout.cargo_archives(),
        }
    }

    fn archive(&self, sha256: &str) -> PathBuf {
        self.archives.join(format!("{sha256}.crate"))
    }

    /// Takes the files of `incoming` whose SHA-256 a wanted crate names,
    /// and removes the directory; how many are new. Their names say nothing,
    /// and their bytes came from a build: each is copied and hashed at once,
    /// through one open file.
    pub fn take_in(&self, incoming: &Path, wanted: &[Wanted]) -> io::Result<u64> {
        let taken = self.take(incoming, wanted);
        let removed = remove_tree(incoming);
        let taken = taken?;
        removed.map(|()| taken)
    }

    fn take(&self, incoming: &Path, wanted: &[Wanted]) -> io::Result<u64> {
        match std::fs::symlink_metadata(incoming) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            // Nothing was downloaded.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        }
        make_private(&self.archives)?;
        let (mut new, mut left) = (0, MAX_INCOMING_BYTES);
        for entry in std::fs::read_dir(incoming)?.take(MAX_INCOMING) {
            // A link, a pipe or a directory is left, and goes with the rest.
            let Ok(mut file) = open_plain(&entry?.path()) else {
                continue;
            };
            let size = file.metadata()?.len();
            if size > MAX_ARCHIVE.min(left) {
                continue;
            }
            left -= size;
            if disk_is_low(&self.archives) {
                return Err(io::ErrorKind::StorageFull.into());
            }
            // Another Hub may be storing the same archive.
            let unfinished = self
                .archives
                .join(format!("{UNFINISHED}{}", BuildId::new()));
            let mut copy = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&unfinished)?;
            let stored = copy_hashed(&mut file, &mut copy, MAX_ARCHIVE).and_then(|(sha256, _)| {
                if !wanted.iter().any(|w| w.sha256 == sha256) {
                    return Ok(false);
                }
                let place = self.archive(&sha256);
                let is_new = std::fs::symlink_metadata(&place).is_err();
                std::fs::rename(&unfinished, &place)?;
                Ok(is_new)
            });
            let _ = std::fs::remove_file(&unfinished);
            new += u64::from(stored?);
        }
        Ok(new)
    }

    /// Unpacks every wanted crate to `<into>/<registry>/<name>-<version>-<the
    /// first 16 characters of its SHA-256>/`, as Cargo reads a directory of
    /// crates. All or nothing: `Ok(None)` when one is missing. Each archive is
    /// hashed again; one whose bytes changed is removed and counts as missing.
    ///
    /// `into` must not be there; it is there afterwards only when all was
    /// unpacked. What is in it belongs to the Hub, and others may read it and
    /// not change it (`0755`, and `0644` for a file that is no program): a
    /// build runs as another user. Who may reach it is decided above it.
    pub fn unpack(
        &self,
        wanted: &[Wanted],
        into: &Path,
        max_bytes: u64,
    ) -> Result<Option<Unpacked>, Unusable> {
        let done = self.unpack_all(wanted, into, max_bytes);
        if !matches!(done, Ok(Some(_)))
            && let Err(e) = remove_tree(into)
        {
            return Err(Unusable::io("what was unpacked cannot be removed", &e));
        }
        done
    }

    fn unpack_all(
        &self,
        wanted: &[Wanted],
        into: &Path,
        max_bytes: u64,
    ) -> Result<Option<Unpacked>, Unusable> {
        if let Some(odd) = wanted.iter().find(|w| !w.is_plain()) {
            return Err(Unusable(format!(
                "the lockfile's `{}` has a name, a version or a checksum that the store does not take",
                odd.name.escape_debug()
            )));
        }
        // Nothing is unpacked for a store that lacks one.
        let there = |w: &Wanted| std::fs::symlink_metadata(self.archive(&w.sha256)).is_ok();
        if !wanted.iter().all(there) {
            return Ok(None);
        }
        let made = |e: io::Error| Unusable::io("the directory of the crates cannot be made", &e);
        shared_dir(into).map_err(made)?;
        let mut budget = Budget {
            bytes: 0,
            max: max_bytes,
        };
        let mut registries: BTreeMap<&str, PathBuf> = BTreeMap::new();
        for crate_ in wanted {
            if disk_is_low(into) {
                return Err(Unusable("the disk has too little free space".to_owned()));
            }
            let Some(mut archive) = self.checked(crate_)? else {
                return Ok(None);
            };
            if !registries.contains_key(crate_.registry.as_str()) {
                let dir = into.join(&crate_.registry);
                shared_dir(&dir).map_err(made)?;
                registries.insert(&crate_.registry, dir);
            }
            let dir = registries[crate_.registry.as_str()].join(crate_.dir());
            unpack_one(&mut archive, crate_, &dir, &mut budget)?;
        }
        Ok(Some(Unpacked {
            registries: registries
                .into_iter()
                .map(|(name, dir)| (name.to_owned(), dir))
                .collect(),
            crates: wanted.len() as u64,
            bytes: budget.bytes,
        }))
    }

    /// The archive of a crate, open at its start, when its bytes are still
    /// those of its checksum.
    fn checked(&self, wanted: &Wanted) -> Result<Option<File>, Unusable> {
        let path = self.archive(&wanted.sha256);
        let read = |e: io::Error| Unusable::io("an archive of the store cannot be read", &e);
        let mut file = match open_plain(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(read(e)),
        };
        let same = match copy_hashed(&mut file, &mut io::sink(), MAX_ARCHIVE) {
            Ok((sha256, _)) => sha256 == wanted.sha256,
            Err(e) => return Err(read(e)),
        };
        if !same {
            tracing::warn!(
                "the store's archive of {} does not have the bytes of its checksum; it is removed",
                wanted.top()
            );
            std::fs::remove_file(&path)
                .map_err(|e| Unusable::io("a changed archive cannot be removed", &e))?;
            return Ok(None);
        }
        // When it was last used, for whoever makes room. Only a hint.
        let _ = file.set_modified(SystemTime::now());
        file.rewind().map_err(read)?;
        Ok(Some(file))
    }
}

/// Removes what builds of a Hub that stopped left beside the archives: the
/// crates unpacked for them, those not looked at, and archives half written.
/// Call it at start, before anything is built, and only when no other member
/// uses the directory. How many were removed.
pub fn clear_leftovers(layout: &Layout) -> usize {
    let names = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    };
    let unfinished = names(&layout.cargo_archives()).into_iter().filter(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(UNFINISHED))
    });
    names(&layout.cargo_all_incoming())
        .into_iter()
        .chain(names(&layout.cargo_all_crates()))
        .chain(names(&layout.cargo_removing()))
        .chain(unfinished)
        .filter(|path| remove_tree(path).is_ok())
        .count()
}

/// What may still be written for a build.
struct Budget {
    bytes: u64,
    max: u64,
}

impl Budget {
    /// Counts a file or a directory before it is made.
    fn take(&mut self, size: u64) -> bool {
        let blocks = size.div_ceil(BLOCK).max(1);
        self.bytes = self.bytes.saturating_add(blocks.saturating_mul(BLOCK));
        self.bytes <= self.max
    }
}

/// Makes a new directory that everybody may read.
fn shared_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir(dir)?;
    // Set, not left to the umask.
    std::fs::set_permissions(dir, Permissions::from_mode(0o755))
}

/// Makes a new file that everybody may read, and run when it is a program.
fn shared_file(path: &Path, runs: bool) -> io::Result<File> {
    let mode = if runs { 0o755 } else { 0o644 };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(mode))?;
    Ok(file)
}

/// Writes a file of the Hub's own that everybody may read, in place of an
/// earlier one.
pub(super) fn put_shared(path: &Path, text: &str) -> io::Result<()> {
    let new = path.with_extension("new");
    shared_file(&new, false)?.write_all(text.as_bytes())?;
    std::fs::rename(&new, path)
}

/// Makes the new directory `dir` that a build's crates are unpacked beneath,
/// in one that is the Hub's alone.
pub(super) fn new_crates_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        make_private(parent)?;
    }
    shared_dir(dir)
}

/// Gives every file and directory of a tree of plain files the one
/// [`fixed_time`]. A directory gets it after what is in it.
pub(super) fn fix_times(path: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(path)?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            fix_times(&entry?.path())?;
        }
    }
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?
        .set_modified(fixed_time())
}

/// Unpacks one archive into the new directory `dir`.
fn unpack_one(
    archive: &mut File,
    wanted: &Wanted,
    dir: &Path,
    budget: &mut Budget,
) -> Result<(), Unusable> {
    let label = wanted.top();
    let refuse = |why: &str| Unusable(format!("the archive of `{label}` {why}"));
    let failed = |e: io::Error| Unusable::io(&format!("`{label}` cannot be unpacked"), &e);
    let packed = archive.metadata().map_err(failed)?.len();
    let meter = Meter::new(MAX_UNPACKED.max(packed.saturating_mul(MAX_RATIO)));
    let decoded = Metered {
        inner: GzDecoder::new(BufReader::new(archive)),
        meter: &meter,
    };
    let unreadable = |_: io::Error| {
        refuse(if meter.left.get() == 0 {
            "unpacks to more than Cargo allows"
        } else if meter.head_left.get() == 0 {
            "holds a name that is too long"
        } else {
            "cannot be read"
        })
    };
    let mut made = Made {
        entries: HashMap::new(),
        dir,
        budget,
    };
    made.directory("").map_err(|e| e.says(&label))?;
    let mut reader = tar::Archive::new(decoded);
    let mut entries = reader.entries().map_err(unreadable)?;
    loop {
        // Between the data of two entries the reader keeps what it reads in
        // memory.
        meter.head_left.set(MAX_HEAD);
        let Some(mut entry) = entries.next().transpose().map_err(unreadable)? else {
            break;
        };
        meter.head_left.set(u64::MAX);
        let kind = entry.header().entry_type();
        let is_dir = kind == EntryType::Directory;
        if !is_dir && kind != EntryType::Regular {
            return Err(refuse(
                "holds something that is neither a file nor a directory",
            ));
        }
        let Some(path) = path_below(&entry.path_bytes(), &label, is_dir) else {
            return Err(refuse(&format!(
                "holds a path that is not a plain one below `{label}/`"
            )));
        };
        // The Hub writes the one, and Cargo takes the other from no archive.
        if path == CHECKSUM_FILE || path.rsplit('/').next() == Some(CARGO_OK) {
            continue;
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            made.parents(parent).map_err(|e| e.says(&label))?;
        }
        if is_dir {
            made.explicit(&path).map_err(|e| e.says(&label))?;
            continue;
        }
        let runs = entry.header().mode().is_ok_and(|mode| mode & 0o111 != 0);
        let mut left = entry.size();
        let mut file = made.file(&path, left, runs).map_err(|e| e.says(&label))?;
        let mut buffer = [0; 64 * 1024];
        while left > 0 {
            match entry.read(&mut buffer).map_err(unreadable)? {
                0 => return Err(refuse("ends too early")),
                n => {
                    file.write_all(&buffer[..n]).map_err(failed)?;
                    left = left.saturating_sub(n as u64);
                }
            }
        }
    }
    let checksum = format!("{{\"files\":{{}},\"package\":\"{}\"}}", wanted.sha256);
    made.file(CHECKSUM_FILE, checksum.len() as u64, false)
        .map_err(|e| e.says(&label))?
        .write_all(checksum.as_bytes())
        .map_err(failed)?;
    fix_times(dir).map_err(failed)
}

/// Why a file or a directory of an archive is not made.
enum NotMade {
    Twice,
    TooMany,
    TooLarge,
    Io(io::Error),
}

impl NotMade {
    fn says(self, label: &str) -> Unusable {
        let why = match self {
            NotMade::Twice => "names a place twice",
            NotMade::TooMany => "holds more than 20,000 files and directories",
            NotMade::TooLarge => "does not fit in what a build may write (`builds.rust.disk`)",
            NotMade::Io(e) => return Unusable::io(&format!("`{label}` cannot be unpacked"), &e),
        };
        Unusable(format!("the archive of `{label}` {why}"))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    File,
    /// A directory that an entry names.
    Named,
    /// A directory that only the path of another entry names.
    Implied,
}

/// What has been made of an archive. An entry is looked up here and not on
/// the disk.
struct Made<'a> {
    entries: HashMap<String, Entry>,
    dir: &'a Path,
    budget: &'a mut Budget,
}

impl Made<'_> {
    fn count(&mut self, size: u64) -> Result<(), NotMade> {
        if self.entries.len() as u64 >= MAX_ENTRIES {
            return Err(NotMade::TooMany);
        }
        if !self.budget.take(size) {
            return Err(NotMade::TooLarge);
        }
        Ok(())
    }

    fn directory(&mut self, path: &str) -> Result<(), NotMade> {
        self.count(0)?;
        shared_dir(&self.dir.join(path)).map_err(NotMade::Io)?;
        self.entries.insert(path.to_owned(), Entry::Implied);
        Ok(())
    }

    /// Makes the directories of `path` one by one: a long path names many
    /// that have no entry, and each counts.
    fn parents(&mut self, path: &str) -> Result<(), NotMade> {
        let ends = path.match_indices('/').map(|(at, _)| at);
        for end in ends.chain([path.len()]) {
            match self.entries.get(&path[..end]) {
                Some(Entry::File) => return Err(NotMade::Twice),
                Some(_) => {}
                None => self.directory(&path[..end])?,
            }
        }
        Ok(())
    }

    fn explicit(&mut self, path: &str) -> Result<(), NotMade> {
        match self.entries.get(path) {
            Some(Entry::File | Entry::Named) => return Err(NotMade::Twice),
            Some(Entry::Implied) => {}
            None => self.directory(path)?,
        }
        self.entries.insert(path.to_owned(), Entry::Named);
        Ok(())
    }

    fn file(&mut self, path: &str, size: u64, runs: bool) -> Result<File, NotMade> {
        if self.entries.contains_key(path) {
            return Err(NotMade::Twice);
        }
        self.count(size)?;
        let file = shared_file(&self.dir.join(path), runs).map_err(NotMade::Io)?;
        self.entries.insert(path.to_owned(), Entry::File);
        Ok(file)
    }
}

/// The path of an entry below the archive's one directory `top`, or none
/// when it is not a plain one. Empty for the directory itself.
fn path_below(raw: &[u8], top: &str, is_dir: bool) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    let text = match text.strip_suffix('/') {
        Some(without) if is_dir => without,
        Some(_) => return None,
        None => text,
    };
    if text.len() > MAX_PATH || text.contains(char::is_control) {
        return None;
    }
    if text == top {
        return is_dir.then(String::new);
    }
    let path = text.strip_prefix(top)?.strip_prefix('/')?;
    let mut depth = 0;
    for part in path.split('/') {
        depth += 1;
        if matches!(part, "" | "." | "..") || part.len() > MAX_PART || depth > MAX_DEPTH {
            return None;
        }
    }
    Some(path.to_owned())
}

/// Limits what is read from an archive: in all, and between the data of two
/// entries.
struct Meter {
    left: Cell<u64>,
    head_left: Cell<u64>,
}

impl Meter {
    fn new(limit: u64) -> Meter {
        Meter {
            left: Cell::new(limit),
            head_left: Cell::new(MAX_HEAD),
        }
    }
}

struct Metered<'a, R> {
    inner: R,
    meter: &'a Meter,
}

impl<R: Read> Read for Metered<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let (left, head) = (self.meter.left.get(), self.meter.head_left.get());
        let most = usize::try_from(left.min(head)).unwrap_or(usize::MAX);
        if most == 0 && !buffer.is_empty() {
            return Err(io::Error::other("the archive is over its limit"));
        }
        let most = most.min(buffer.len());
        let n = self.inner.read(&mut buffer[..most])?;
        self.meter.left.set(left - n as u64);
        if head != u64::MAX {
            self.meter.head_left.set(head - n as u64);
        }
        Ok(n)
    }
}

#[cfg(test)]
#[path = "../../tests/support/toolchain.rs"]
mod toolchain;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// An entry of an archive as its raw parts.
    struct Raw<'a> {
        kind: u8,
        name: &'a [u8],
        mode: u32,
        link: &'a str,
        data: &'a [u8],
    }

    fn file<'a>(name: &'a str, data: &'a [u8]) -> Raw<'a> {
        Raw {
            kind: b'0',
            name: name.as_bytes(),
            mode: 0o644,
            link: "",
            data,
        }
    }

    fn special<'a>(kind: u8, name: &'a str, link: &'a str) -> Raw<'a> {
        Raw {
            kind,
            link,
            ..file(name, b"")
        }
    }

    /// The header is written byte by byte: no library then refuses it.
    fn tar_of(entries: &[Raw<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in entries {
            let mut head = [0u8; 512];
            head[..entry.name.len()].copy_from_slice(entry.name);
            head[100..107].copy_from_slice(format!("{:07o}", entry.mode).as_bytes());
            head[124..135].copy_from_slice(format!("{:011o}", entry.data.len()).as_bytes());
            head[136..147].copy_from_slice(format!("{:011o}", 1_900_000_000).as_bytes());
            head[148..156].copy_from_slice(b"        ");
            head[156] = entry.kind;
            head[157..157 + entry.link.len()].copy_from_slice(entry.link.as_bytes());
            head[257..265].copy_from_slice(b"ustar\x0000");
            let sum: u32 = head.iter().map(|b| u32::from(*b)).sum();
            head[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            out.extend_from_slice(&head);
            out.extend_from_slice(entry.data);
            out.resize(out.len().next_multiple_of(512), 0);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(bytes).unwrap();
        packed.finish().unwrap()
    }

    fn sum(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    struct Tried {
        tmp: tempfile::TempDir,
        store: CrateStore,
    }

    impl Tried {
        fn new() -> Tried {
            let tmp = tempfile::tempdir().unwrap();
            let layout = Layout::new(tmp.path().join("data"), tmp.path().join("run"));
            Tried {
                store: CrateStore::new(&layout),
                tmp,
            }
        }

        fn incoming(&self, files: &[&[u8]]) -> PathBuf {
            let dir = self.tmp.path().join("incoming");
            std::fs::create_dir_all(&dir).unwrap();
            for (n, bytes) in files.iter().enumerate() {
                std::fs::write(dir.join(n.to_string()), bytes).unwrap();
            }
            dir
        }

        /// Keeps an archive as the crate `a 1.0.0`.
        fn keep(&self, name: &str, archive: &[u8]) -> Wanted {
            let wanted = Wanted {
                name: name.to_owned(),
                version: "1.0.0".to_owned(),
                sha256: sum(archive),
                registry: "crates-io".to_owned(),
            };
            let incoming = self.incoming(&[archive]);
            self.store
                .take_in(&incoming, std::slice::from_ref(&wanted))
                .unwrap();
            wanted
        }

        fn place(&self) -> PathBuf {
            self.tmp.path().join("into")
        }

        fn unpack(&self, wanted: &[Wanted], max: u64) -> Result<Option<Unpacked>, Unusable> {
            self.store.unpack(wanted, &self.place(), max)
        }

        /// Unpacks an archive that is not to be used, and says why not.
        fn refused(&self, archive: &[u8]) -> String {
            let wanted = self.keep("a", archive);
            let why = self.unpack(&[wanted], 1 << 30).unwrap_err().0;
            assert!(!self.place().exists(), "{why}");
            assert!(!why.contains("/data"), "{why}");
            why
        }
    }

    const GIB: u64 = 1 << 30;

    fn plain(name: &str, text: &[u8]) -> Vec<u8> {
        gz(&tar_of(&[file(&format!("{name}-1.0.0/src/lib.rs"), text)]))
    }

    #[test]
    fn an_archive_is_kept_once_under_its_checksum() {
        let t = Tried::new();
        let (good, other) = (plain("a", b"1"), plain("b", b"2"));
        let wanted = Wanted {
            name: "a".into(),
            version: "1.0.0".into(),
            sha256: sum(&good),
            registry: "crates-io".into(),
        };
        let wanted = [wanted];
        let dir = t.incoming(&[&good, &good, &other]);
        assert_eq!(t.store.take_in(&dir, &wanted).unwrap(), 1);
        assert!(!dir.exists(), "what was looked at goes");
        let kept = || {
            let names = std::fs::read_dir(&t.store.archives).unwrap();
            names
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(kept(), [format!("{}.crate", sum(&good))]);
        assert_eq!(t.store.take_in(&t.incoming(&[&good]), &wanted).unwrap(), 0);
        assert_eq!(kept().len(), 1);
        // Nothing was downloaded.
        assert_eq!(t.store.take_in(&dir, &wanted).unwrap(), 0);
        // All of it is the Hub's alone.
        let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o777;
        for dir in t.store.archives.ancestors().take(4) {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        assert_eq!(mode(&t.store.archive(&wanted[0].sha256)), 0o600);
    }

    /// The files of `incoming` came from a build.
    #[test]
    fn nothing_but_a_plain_file_is_taken_in() {
        use std::os::unix::fs::symlink;
        let t = Tried::new();
        let good = plain("a", b"1");
        let outside = t.tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("x.crate"), &good).unwrap();
        let wanted = [Wanted {
            name: "a".into(),
            version: "1.0.0".into(),
            sha256: sum(&good),
            registry: "crates-io".into(),
        }];
        let dir = t.incoming(&[]);
        symlink(outside.join("x.crate"), dir.join("link")).unwrap();
        symlink(&outside, dir.join("linked-dir")).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/x.crate"), &good).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            dir.join("pipe"),
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
        File::create(dir.join("huge"))
            .unwrap()
            .set_len(MAX_ARCHIVE + 1)
            .unwrap();
        assert_eq!(t.store.take_in(&dir, &wanted).unwrap(), 0);
        assert!(!dir.exists());
        assert!(outside.join("x.crate").exists(), "no link was followed");
        // A link in place of the directory itself.
        symlink(&outside, &dir).unwrap();
        assert!(t.store.take_in(&dir, &wanted).is_err());
        assert!(std::fs::symlink_metadata(&dir).is_err());
        assert!(outside.join("x.crate").exists());
        assert!(t.unpack(&wanted, GIB).unwrap().is_none());
    }

    #[test]
    fn what_is_unpacked_can_be_read_by_a_build_and_has_one_time() {
        let t = Tried::new();
        let mut runs = file("a-1.0.0/configure", b"#!/bin/sh");
        runs.mode = 0o6777;
        let mut secret = file("a-1.0.0/deep/er/x", b"x");
        secret.mode = 0o600;
        let archive = gz(&tar_of(&[
            special(b'5', "a-1.0.0/", ""),
            runs,
            secret,
            // Of a crate that was made from an unpacked one.
            file("a-1.0.0/.cargo-checksum.json", b"{}"),
            file("a-1.0.0/.cargo-ok", b"ok"),
        ]));
        let wanted = t.keep("a", &archive);
        let same = t.keep("b", &plain("b", b"b"));
        let other = Wanted {
            registry: "corp".into(),
            ..same.clone()
        };
        let done = t
            .unpack(&[wanted.clone(), other, same.clone()], GIB)
            .unwrap()
            .unwrap();
        assert_eq!(done.crates, 3);
        // 4 directories and 3 files, and twice 2 and 2.
        assert_eq!(done.bytes, 4096 * (7 - 1 + 2 * 4));
        let names: Vec<&str> = done.registries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["corp", "crates-io"]);
        let dir = t
            .place()
            .join("crates-io")
            .join(format!("a-1.0.0-{}", &wanted.sha256[..16]));
        let mut seen = Vec::new();
        let mut look = vec![dir.clone()];
        while let Some(path) = look.pop() {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(meta.modified().unwrap(), fixed_time(), "{path:?}");
            let name = path.strip_prefix(&dir).unwrap().to_str().unwrap();
            seen.push(format!("{name} {:o}", meta.mode() & 0o7777));
            if meta.is_dir() {
                look.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            }
        }
        seen.sort();
        assert_eq!(
            seen,
            [
                " 755",
                ".cargo-checksum.json 644",
                "configure 755",
                "deep 755",
                "deep/er 755",
                "deep/er/x 644"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(CHECKSUM_FILE)).unwrap(),
            format!("{{\"files\":{{}},\"package\":\"{}\"}}", wanted.sha256)
        );
    }

    #[test]
    fn an_archive_whose_bytes_changed_is_removed_and_not_used() {
        let t = Tried::new();
        let (a, b) = (
            t.keep("a", &plain("a", b"1")),
            t.keep("b", &plain("b", b"2")),
        );
        let both = [a.clone(), b.clone()];
        assert!(t.unpack(&both, GIB).unwrap().is_some());
        remove_tree(&t.place()).unwrap();
        // Another good archive in its place: only the hash tells.
        std::fs::write(t.store.archive(&b.sha256), plain("b", b"3")).unwrap();
        assert_eq!(t.unpack(&both, GIB).unwrap(), None);
        assert!(!t.place().exists());
        assert!(!t.store.archive(&b.sha256).exists());
        assert!(t.store.archive(&a.sha256).exists());
    }

    #[test]
    fn one_missing_archive_means_the_store_is_not_used() {
        let t = Tried::new();
        let a = t.keep("a", &plain("a", b"1"));
        let missing = Wanted {
            sha256: "0".repeat(64),
            name: "b".into(),
            ..a.clone()
        };
        assert_eq!(t.unpack(&[a.clone(), missing], GIB).unwrap(), None);
        assert!(!t.place().exists());
        // No crate at all is all of them.
        assert_eq!(t.unpack(&[], GIB).unwrap().unwrap().crates, 0);
    }

    #[test]
    fn an_archive_cannot_write_outside_its_directory() {
        let t = Tried::new();
        let of = |entries: &[Raw<'_>]| t.refused(&gz(&tar_of(entries)));
        for path in [
            "../x",
            "/x",
            "x",
            "a-1.0.0",
            "a-1.0.0/../x",
            "a-1.0.0/../../x",
            "a-1.0.0/b/../c",
            "./a-1.0.0/x",
            "a-1.0.0/./x",
            "a-1.0.0//x",
            "a-1.0.0/x/",
            "a-1.0.0/x\ny",
            "A-1.0.0/x",
            "a-1.0.00/x",
            "b-1.0.0/x",
        ] {
            let why = of(&[file("a-1.0.0/good", b""), file(path, b"out")]);
            assert!(why.contains("not a plain one below"), "{path:?}: {why}");
        }
        let why = of(&[Raw {
            name: b"a-1.0.0/\xff\xfe",
            ..file("", b"")
        }]);
        assert!(why.contains("not a plain one"), "{why}");
        let out = t.tmp.path().join("out");
        for (kind, link) in [
            (b'1', "a-1.0.0/good"),
            (b'2', out.to_str().unwrap()),
            (b'3', ""),
            (b'4', ""),
            (b'6', ""),
            (b'7', ""),
            (b'g', ""),
        ] {
            let why = of(&[
                file("a-1.0.0/good", b""),
                special(kind, "a-1.0.0/l", link),
                file("a-1.0.0/l/x", b"out"),
            ]);
            assert!(why.contains("neither a file nor a directory"), "{why}");
        }
        of(&[special(b'S', "a-1.0.0/sparse", "")]);
        assert!(!out.exists());
        // One place twice, in every way.
        let (x, x_dir) = ("a-1.0.0/x", special(b'5', "a-1.0.0/x/", ""));
        for entries in [
            [file(x, b"1"), file(x, b"2")],
            [file(x, b"1"), special(b'5', "a-1.0.0/x", "")],
            [x_dir, file(x, b"1")],
            [file("a-1.0.0/x/y", b"1"), file(x, b"1")],
            [file(x, b"1"), file("a-1.0.0/x/y", b"1")],
            [
                special(b'5', "a-1.0.0/x/", ""),
                special(b'5', "a-1.0.0/x", ""),
            ],
        ] {
            let why = of(&entries);
            assert!(why.contains("a place twice"), "{why}");
        }
    }

    #[test]
    fn an_archive_is_limited_in_every_measure() {
        let t = Tried::new();
        // A long name and a pax header are read into memory: 1 MiB at most.
        let long = vec![b'x'; (MAX_HEAD + 1) as usize];
        for kind in *b"Lx" {
            let mut name = file("././@LongLink", &long);
            name.kind = kind;
            let why = t.refused(&gz(&tar_of(&[name, file("a-1.0.0/x", b"")])));
            assert!(why.contains("a name that is too long"), "{why}");
        }
        // Names that fit in it, and are too long or too deep for a file.
        let deep = format!("a-1.0.0/{}x", "d/".repeat(MAX_DEPTH));
        for path in [
            deep,
            format!("a-1.0.0/{}", "y".repeat(MAX_PART + 1)),
            format!("a-1.0.0/{}z", "yyyyyyy/".repeat(MAX_PATH / 8)),
        ] {
            let mut name = file("././@LongLink", path.as_bytes());
            name.kind = b'L';
            let why = t.refused(&gz(&tar_of(&[name, file("a-1.0.0/x", b"")])));
            assert!(why.contains("not a plain one"), "{why}");
        }
        // The path of a pax header counts, not the plain one beside it.
        let mut pax = file("pax", b"18 path=../../out\n");
        pax.kind = b'x';
        let why = t.refused(&gz(&tar_of(&[pax, file("a-1.0.0/x", b"")])));
        assert!(why.contains("not a plain one"), "{why}");

        // Directories that only a path names count as well.
        let names: Vec<String> = (0..MAX_ENTRIES / 2)
            .map(|n| format!("a-1.0.0/{n}/x"))
            .collect();
        let many: Vec<Raw<'_>> = names.iter().map(|n| file(n, b"")).collect();
        let why = t.refused(&gz(&tar_of(&many)));
        assert!(why.contains("more than 20,000"), "{why}");

        // A file says that it is larger than what follows.
        let mut short = tar_of(&[file("a-1.0.0/x", &[1; 4096])]);
        short.truncate(1024);
        assert!(t.refused(&gz(&short)).contains("ends too early"));
        assert!(t.refused(b"no archive").contains("cannot be read"));
        let mut cut = plain("a", &[7; 9000]);
        cut.truncate(cut.len() / 2);
        t.refused(&cut);

        // What a build may still write, blocks and directories counted: two
        // directories, the file and the checksum.
        let one = t.keep("a", &plain("a", &[0; 5000]));
        let need = 4096 * (2 + 2 + 1);
        let why = t
            .unpack(std::slice::from_ref(&one), need - 1)
            .unwrap_err()
            .0;
        assert!(why.contains("builds.rust.disk"), "{why}");
        assert!(!t.place().exists());
        let done = t.unpack(std::slice::from_ref(&one), need).unwrap().unwrap();
        assert_eq!(done.bytes, need);
        // The crates of a build share it.
        remove_tree(&t.place()).unwrap();
        let two = t.keep("b", &plain("b", b"2"));
        assert!(t.unpack(&[one, two], need + 4096).is_err());
    }

    /// 600 MiB of zeros in 600 KiB: more than Cargo unpacks, whatever a build
    /// may write.
    #[test]
    fn a_bomb_is_stopped_at_cargos_own_limit() {
        let t = Tried::new();
        let size = MAX_UNPACKED + (88 << 20);
        let mut tar = tar_of(&[file("a-1.0.0/zeros", b"")]);
        tar.truncate(512);
        tar[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        tar[148..156].copy_from_slice(b"        ");
        let check: u32 = tar.iter().map(|b| u32::from(*b)).sum();
        tar[148..156].copy_from_slice(format!("{check:06o}\0 ").as_bytes());
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        packed.write_all(&tar).unwrap();
        io::copy(&mut io::repeat(0).take(size), &mut packed).unwrap();
        let bomb = packed.finish().unwrap();
        assert!(bomb.len() < 4 << 20);
        let why = t.refused(&bomb);
        assert!(why.contains("more than Cargo allows"), "{why}");
        // With less room it ends before anything of it is written.
        let wanted = t.keep("a", &bomb);
        let why = t.unpack(&[wanted], 1 << 20).unwrap_err().0;
        assert!(why.contains("builds.rust.disk"), "{why}");
    }

    /// The texts of a lockfile become names of files.
    #[test]
    fn a_name_of_the_lockfile_that_is_no_name_is_not_looked_for() {
        let t = Tried::new();
        let good = t.keep("a", &plain("a", b"1"));
        let odd = |change: &dyn Fn(&mut Wanted)| {
            let mut wanted = good.clone();
            change(&mut wanted);
            let why = t.unpack(&[wanted], GIB).unwrap_err().0;
            assert!(why.contains("does not take"), "{why}");
            assert!(!t.place().exists());
        };
        for bad in ["", "..", "../a", "a/b", "a\0", "é", &"a".repeat(101)] {
            odd(&|w| w.name = bad.to_owned());
            odd(&|w| w.version = format!("1/{bad}"));
            odd(&|w| w.registry = bad.to_owned());
            odd(&|w| w.sha256 = bad.to_owned());
        }
        odd(&|w| w.sha256 = w.sha256.to_uppercase());
    }

    #[test]
    fn two_hubs_store_the_same_archive_at_once() {
        let t = Tried::new();
        let bytes = plain("a", &[9; 300_000]);
        let wanted = [Wanted {
            name: "a".into(),
            version: "1.0.0".into(),
            sha256: sum(&bytes),
            registry: "crates-io".into(),
        }];
        std::thread::scope(|scope| {
            for hub in 0..4 {
                let (t, bytes, wanted) = (&t, &bytes, &wanted);
                scope.spawn(move || {
                    for n in 0..20 {
                        let dir = t.tmp.path().join(format!("in-{hub}-{n}"));
                        std::fs::create_dir(&dir).unwrap();
                        std::fs::write(dir.join("x"), bytes).unwrap();
                        t.store.take_in(&dir, wanted).unwrap();
                        let into = t.tmp.path().join(format!("out-{hub}-{n}"));
                        assert!(t.store.unpack(wanted, &into, GIB).unwrap().is_some());
                    }
                });
            }
        });
        let left = std::fs::read_dir(&t.store.archives).unwrap().count();
        assert_eq!(left, 1, "no unfinished file stays");
    }

    #[test]
    fn what_a_stopped_hub_left_is_cleared_and_the_archives_stay() {
        let t = Tried::new();
        let layout = Layout::new(t.tmp.path().join("data"), t.tmp.path().join("run"));
        assert_eq!(clear_leftovers(&layout), 0);
        let kept = t.keep("a", &plain("a", b"1"));
        let build = BuildId::new();
        let crates = layout.cargo_crates(build);
        new_crates_dir(&crates).unwrap();
        t.store
            .unpack(std::slice::from_ref(&kept), &crates.join("x"), GIB)
            .unwrap();
        // Only the Hub reaches what everybody may read.
        let mode = |dir: &Path| std::fs::metadata(dir).unwrap().mode() & 0o777;
        assert_eq!(mode(&crates), 0o755);
        assert_eq!(mode(&layout.cargo_all_crates()), 0o700);
        std::fs::create_dir_all(layout.cargo_incoming(build)).unwrap();
        let half = layout.cargo_archives().join(format!("{UNFINISHED}x"));
        std::fs::write(&half, "half").unwrap();
        assert_eq!(clear_leftovers(&layout), 3);
        assert!(!crates.exists() && !half.exists());
        assert!(!layout.cargo_incoming(build).exists());
        assert!(t.store.archive(&kept.sha256).exists());
    }

    /// A crate of crates.io and one of another registry, both only in the
    /// store. Cargo takes the directories for the registries of the lockfile.
    #[test]
    fn cargo_builds_from_the_unpacked_source() {
        use crate::env::cargo_lock::{self, CRATES_IO_SOURCE, CargoRegistry};
        let Some(toolchain) = toolchain::toolchain_or_skip("cargo_builds_from_the_unpacked") else {
            return;
        };
        const INDEX: &str = "sparse+https://cargo.example.test/index/";
        let t = Tried::new();
        let packed = |name: &str| {
            let manifest =
                format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2021\"\n");
            let lib = format!("pub const NAME: &str = \"{name}\";\n");
            gz(&tar_of(&[
                file(&format!("{name}-1.0.0/Cargo.toml"), manifest.as_bytes()),
                file(&format!("{name}-1.0.0/src/lib.rs"), lib.as_bytes()),
            ]))
        };
        let (one, two) = (packed("one"), packed("two"));
        let lock = format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"one\",\n \"two\",\n]\n\n\
             [[package]]\nname = \"one\"\nversion = \"1.0.0\"\nsource = \"{CRATES_IO_SOURCE}\"\nchecksum = \"{}\"\n\n\
             [[package]]\nname = \"two\"\nversion = \"1.0.0\"\nsource = \"{INDEX}\"\nchecksum = \"{}\"\n",
            sum(&one),
            sum(&two)
        );
        let registries = [CargoRegistry {
            name: "corp".into(),
            index: INDEX.into(),
            token: false,
        }];
        let wanted = cargo_lock::read(&lock)
            .unwrap()
            .wanted_archives(&registries);
        let from: Vec<(&str, &str)> = wanted
            .iter()
            .map(|w| (w.name.as_str(), w.registry.as_str()))
            .collect();
        assert_eq!(from, [("one", "crates-io"), ("two", "corp")]);
        t.store
            .take_in(&t.incoming(&[&one, &two]), &wanted)
            .unwrap();
        let unpacked = t.unpack(&wanted, GIB).unwrap().unwrap();

        let app = t.tmp.path().join("app");
        std::fs::create_dir_all(app.join("src")).unwrap();
        for (name, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n\
                 [dependencies]\none = \"1\"\ntwo = { version = \"1\", registry = \"corp\" }\n",
            ),
            ("Cargo.lock", &lock),
            (
                "src/main.rs",
                "fn main() { println!(\"{} {}\", one::NAME, two::NAME); }\n",
            ),
            (
                "crates.toml",
                &super::super::rust_cargo::crates_config(&unpacked.registries, &registries),
            ),
        ] {
            std::fs::write(app.join(name), text).unwrap();
        }
        let home = t.tmp.path().join("cargo-home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!("[registries.corp]\nindex = \"{INDEX}\"\n"),
        )
        .unwrap();
        let out = std::process::Command::new(&toolchain.cargo)
            .args(["run", "--locked", "--offline", "--config", "crates.toml"])
            .current_dir(&app)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("RUSTC", &toolchain.rustc)
            .env("CARGO_HOME", &home)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        assert_eq!(out.stdout, b"one two\n", "{said}");
    }
}
