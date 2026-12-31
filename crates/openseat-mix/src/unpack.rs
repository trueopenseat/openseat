//! Unpacks an archive of the Hex repository into its directory in `deps/`.
//!
//! The archive is an uncompressed tar of four members; one of them,
//! `contents.tar.gz`, is the package. Only regular files and directories
//! are taken. No link is ever made and the directory is new, so a plain
//! relative path cannot leave it.

use crate::budget::{Budget, Limits};
use crate::{Code, Failure};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use tar::EntryType;

/// The file beside the package's own that Mix and Hex read.
const METADATA: &str = "hex_metadata.config";
/// The largest `metadata.config`, and the most that one entry may have
/// beside its data: its header and its long name, which are held in memory.
const MAX_HEAD: u64 = 1 << 20;
/// The longest path in a package.
const MAX_PATH: usize = 1024;

/// Unpacks `archive` into the new directory `into`. `label` names the
/// package in messages.
pub fn unpack(
    archive: impl Read,
    into: &Path,
    label: &str,
    limits: &Limits,
    budget: &Budget,
) -> Result<(), Failure> {
    std::fs::create_dir(into)
        .map_err(|e| Failure::io(&format!("cannot make the directory of {label}"), &e))?;
    let refuse = |why: String| Failure::new(Code::PackageBuildFailed, why);
    let meter = Meter::new(limits.packed);
    let mut outer = tar::Archive::new(meter.over(archive));
    let mut metadata = None;
    let mut seen = BTreeSet::new();
    let unreadable = |e: io::Error| unreadable(label, &meter, limits, &e);
    let mut entries = outer.entries().map_err(unreadable)?;
    loop {
        meter.head();
        let Some(mut entry) = entries.next().transpose().map_err(unreadable)? else {
            break;
        };
        meter.data();
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let known = matches!(
            name.as_str(),
            "VERSION" | "CHECKSUM" | "metadata.config" | "contents.tar.gz"
        );
        if !known || entry.header().entry_type() != EntryType::Regular || !seen.insert(name.clone())
        {
            return Err(refuse(format!(
                "the archive of {label} is not one Hex makes: `{name}` does not belong in it, or is there twice"
            )));
        }
        match name.as_str() {
            "metadata.config" => {
                if entry.size() > MAX_HEAD {
                    return Err(refuse(format!(
                        "the metadata of {label} is larger than 1 MiB"
                    )));
                }
                let mut text = Vec::new();
                entry.read_to_end(&mut text).map_err(unreadable)?;
                metadata = Some(text);
            }
            "contents.tar.gz" => {
                contents(&mut entry, into, label, limits, budget)?;
                // What follows the end of the package inside its member.
                io::copy(&mut entry, &mut io::sink()).map_err(unreadable)?;
            }
            // Hex's format number and an old checksum. The checksum of the
            // whole archive, already compared, covers both.
            _ => {
                io::copy(&mut entry, &mut io::sink()).map_err(unreadable)?;
            }
        }
    }
    let metadata = metadata.filter(|_| seen.len() == 4).ok_or_else(|| {
        refuse(format!(
            "the archive of {label} cannot be read: a part that Hex writes is missing"
        ))
    })?;
    budget.write(metadata.len() as u64)?;
    // The package may hold a file of this name; Hex too writes over it.
    std::fs::write(into.join(METADATA), metadata)
        .map_err(|e| Failure::io(&format!("cannot unpack {label}"), &e))
}

/// Unpacks `contents.tar.gz`.
fn contents(
    packed: &mut impl Read,
    into: &Path,
    label: &str,
    limits: &Limits,
    budget: &Budget,
) -> Result<(), Failure> {
    let refuse = |why: String| Err(Failure::new(Code::PackageBuildFailed, why));
    // The files, and a header and the padding for each.
    let meter = Meter::new(limits.unpacked + 1024 * (limits.entries + 2));
    let mut inner = tar::Archive::new(meter.over(flate2::read::GzDecoder::new(packed)));
    let unreadable = |e: io::Error| unreadable(label, &meter, limits, &e);
    let mut entries = inner.entries().map_err(unreadable)?;
    let mut seen = BTreeSet::new();
    let (mut count, mut bytes) = (0u64, 0u64);
    loop {
        meter.head();
        let Some(mut entry) = entries.next().transpose().map_err(unreadable)? else {
            return Ok(());
        };
        meter.data();
        let written = String::from_utf8_lossy(&entry.path_bytes())
            .escape_debug()
            .to_string();
        let kind = entry.header().entry_type();
        let is_dir = kind == EntryType::Directory;
        if !is_dir && kind != EntryType::Regular {
            return refuse(format!(
                "{label} holds `{written}`, which is neither a file nor a directory. The Hub does not unpack links or devices"
            ));
        }
        let Some(path) = plain_path(&entry.path_bytes(), is_dir) else {
            return refuse(format!(
                "{label} holds `{written}`, which is not a plain path inside the package"
            ));
        };
        count += 1;
        bytes = bytes.saturating_add(entry.size());
        if count > limits.entries {
            return refuse(format!(
                "{label} has more than {} files and directories",
                limits.entries
            ));
        }
        if bytes > limits.unpacked {
            return refuse(too_large(label, limits));
        }
        // The package's own directory, as `./`.
        if path.is_empty() {
            continue;
        }
        if !seen.insert(path.clone()) {
            return refuse(format!("{label} holds `{written}` twice"));
        }
        budget.write(entry.size())?;
        let target = into.join(&path);
        let failed =
            |e: io::Error| Failure::io(&format!("cannot unpack `{written}` of {label}"), &e);
        if is_dir {
            std::fs::create_dir_all(&target).map_err(failed)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        let runs = entry.header().mode().is_ok_and(|mode| mode & 0o111 != 0);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if runs { 0o755 } else { 0o644 })
            .open(&target)
            .map_err(failed)?;
        let mut buffer = [0; 64 * 1024];
        let mut left = entry.size();
        while left > 0 {
            match entry.read(&mut buffer).map_err(unreadable)? {
                0 => return Err(unreadable(io::ErrorKind::UnexpectedEof.into())),
                n => {
                    file.write_all(&buffer[..n]).map_err(failed)?;
                    left = left.saturating_sub(n as u64);
                }
            }
        }
    }
}

fn too_large(label: &str, limits: &Limits) -> String {
    format!(
        "{label} is larger than {} MiB when it is unpacked",
        limits.unpacked >> 20
    )
}

fn unreadable(label: &str, meter: &Meter, limits: &Limits, error: &io::Error) -> Failure {
    let why = if meter.head_spent.get() {
        format!("{label} holds a name that is too long")
    } else if meter.left.get() == 0 {
        too_large(label, limits)
    } else {
        format!("the archive of {label} cannot be read: {error}")
    };
    Failure::new(Code::PackageBuildFailed, why)
}

/// The path without `.` parts, or none if it is not a plain relative one.
/// Empty for the package's own directory.
fn plain_path(raw: &[u8], is_dir: bool) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?;
    if text.len() > MAX_PATH || text.starts_with('/') || text.contains(char::is_control) {
        return None;
    }
    if !is_dir && (text.ends_with('/') || text.is_empty()) {
        return None;
    }
    let mut parts = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => parts.push(part),
        }
    }
    (is_dir || !parts.is_empty()).then(|| parts.join("/"))
}

/// Limits what is read from an archive: in all, and between the data of two
/// entries, where the reader keeps what it reads in memory.
struct Meter {
    left: Cell<u64>,
    head_left: Cell<u64>,
    head_spent: Cell<bool>,
}

impl Meter {
    fn new(limit: u64) -> Meter {
        Meter {
            left: Cell::new(limit),
            head_left: Cell::new(MAX_HEAD),
            head_spent: Cell::new(false),
        }
    }

    /// The next entry's header is read from here.
    fn head(&self) {
        self.head_left.set(MAX_HEAD);
    }

    /// The entry's data is read from here.
    fn data(&self) {
        self.head_left.set(u64::MAX);
    }

    fn over<R: Read>(&self, inner: R) -> Metered<'_, R> {
        Metered { inner, meter: self }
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
            self.meter.head_spent.set(head == 0);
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
