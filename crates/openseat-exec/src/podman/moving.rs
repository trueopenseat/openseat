//! The three operations of a move on the `podman` kind (piece 4.3-K, C78,
//! C142): a space's data crosses between the runtime's tree
//! `data/spaces/<space>`, owned by the space's container-side id, and the
//! neutral form `<data dir>/moving/<space>`, the Hub's user's, which the
//! `systemd` kind hands over and takes through its helper.
//!
//! *   **Hand-over**: maintenance packs `data/spaces/<space>` by the
//!     archive's rules of a move ([`Maint::cross_out_by`]); the Hub
//!     unpacks it, as its own, into `moving/.<space>.partial`, checks it
//!     again, syncs its file system, and renames it to `moving/<space>`;
//!     the note then says `handed-over`, and maintenance removes the
//!     space's tree.
//! *   **Take**: the Hub archives `moving/<space>` by the same rules
//!     ([`Maint::cross_in_by`]); maintenance unpacks it into the space's
//!     new, empty tree, giving every entry to the space's container-side
//!     id, and syncs its file system; the note then says `taken`, and the
//!     Hub removes `moving/<space>`.
//!
//! **One whole copy at every instant, and the note says which (C142(1)).**
//! Each operation keeps a note, `<data dir>/podman-moves/<space>`, written
//! whole before its first change and removed after its last. While it
//! says `hand-over` or `take`, the copy being made may be partial and the
//! other one is whole. Before a side removes the copy it no longer needs,
//! the note says that the other copy is whole (`handed-over`, `taken`),
//! and the new copy is synced to its file system before the note is
//! written (C142(2)). In that state a repeat, or the reverse operation of
//! an undo, only goes on with the removal: it never reads or removes the
//! whole copy. A removal cut off, by a stop of the Hub or by its own
//! bound, is continued from the note. Without a note, data here and a
//! neutral form together are refused, as the helper refuses them.
//!
//! **A step that cleaned up says so (C142(5)).** A hand-over or a take
//! that failed and removed what it made, and its note, answers a typed
//! refusal (the archive's rules, no space, a limit of time): the frame
//! then gives the space back. Only a failure that left something is
//! answered as one that may have changed something, and is asked again.
//! A note that cannot be read is such an error, naming its path (C139(5)).
//!
//! **The kind holds what the frame holds (C142(7)).** While a note of a
//! move of a space exists, this kind refuses starts, runs, builds and the
//! preparation of the space, and its removal while the space still
//! exists, across a restart of the Hub ([`PodmanBackend::not_moving`]).
//! So it does while the neutral form `moving/<space>` exists, as the
//! helper does (C145(1)): the space's data is not simply here then. A
//! neutral form found with a data directory that holds data here and no
//! note is a state the note cannot explain: refused, kept, named.
//!
//! The archive's rules (`openseat_shim::archive`, with
//! `openseat_shim::archive::Rules::MOVE`) are the rules of the crossing in
//! both directions: permission bits and the set-group-id bit of
//! directories are kept, set-user-id bits and the set-group-id bit of
//! files are refused, the sticky bit is dropped; links are kept as links,
//! their targets untouched, at most 100 bytes; names at most 255 bytes; a
//! file of 8 GiB or more is refused (Q74); hard links, pipes, sockets and
//! devices, extended attributes of the `user` and `trusted` namespaces and
//! POSIX ACLs are refused, naming the entry; owners are not carried, every
//! entry becomes the receiver's (the Hub's user, or the space's
//! container-side id); holes of sparse files are written out, at most
//! 64 MiB of them in all; modification times of files, directories and
//! links are kept to the second, from 1970; [`MOVE_LIMITS`] bound bytes,
//! entries and depth. A refusal is the archive's typed
//! [`openseat_shim::Refusal`], never read from words.

use super::{Live, PodmanBackend, SPACE_LABEL, lock, shown_name};
use crate::backend::io_error;
use crate::podman::maint::{self, MaintError, MaintOp, Tree};
use crate::podman::spec::{Category, HUB_LABEL};
use crate::podman::transfer::{self, TransferError};
use crate::podman::trees;
use openseat_shim::{Limits, Refusal, RefusalKind};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::SpaceId;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The Hub's directory of the notes of moves under way on this kind.
pub const MOVES_DIR: &str = "podman-moves";

/// What stands in a refusal of a move where it named a path of the host
/// (C159(1)).
pub const HOST_PATH: &str = "(a path on the host; the Hub's log names it)";

/// The schemes of an address that names a path of the host. Such an
/// address is taken out whole, its scheme included (C160(2)).
const PATH_SCHEMES: [&str; 2] = ["unix://", "file://"];

/// `text` without the paths of the host it names (C157(1), C159(1),
/// C160(2)): each is replaced by [`HOST_PATH`]. `None` when it names
/// none.
///
/// A path is found only where a path begins: at the start of the text,
/// or after a character that is neither part of a name nor a `/`. So
/// the relative name `docs/data/x.csv` stays whole, also when `/data`
/// is a directory of the host. What begins there is a path of the host
/// when it is one of these:
///
/// *   a directory in `roots` (the Hub's data directory and the like),
///     also when its name holds a space, with what follows it. A
///     relative directory counts only when a `/` follows it;
/// *   `~/` and a name: a path in a home directory;
/// *   any other absolute path, found by its form: a `/`, or several,
///     followed by a name;
/// *   an address `unix://` or `file://` in front of one of these. The
///     address is replaced whole;
/// *   what follows `://` of any other scheme when it begins with a
///     `/`: such an address names no host, and the rest is an absolute
///     path of this machine, as in `http+unix:///run/x.sock` (C161).
///     The scheme stays and the path is replaced.
///
/// A path also begins after a line break, a tab or a carriage return
/// that is written out as `\n`, `\t` or `\r`, as in a message that a
/// program quoted (C161).
///
/// A relative path such as `docs/podman.md` is not a path of the host
/// and stays, and so does an address that names a host, such as
/// `https://example.org/docs`. Nothing but [`HOST_PATH`] is put into
/// the text: no mark of the replacement can be left in it.
pub fn without_host_paths(text: &str, roots: &[&Path]) -> Option<String> {
    let mut roots: Vec<Vec<char>> = roots
        .iter()
        .map(|root| root.display().to_string())
        .map(|root| root.trim_end_matches('/').chars().collect::<Vec<char>>())
        .filter(|root| !root.is_empty())
        .collect();
    roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '~' | '+' | '@');
    let ends_path = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | ':'
            )
    };
    let chars: Vec<char> = text.chars().collect();
    // How many characters at `at` begin a path of the host, whatever
    // stands before them: a known directory, `~/`, or the slashes of an
    // absolute path.
    let path_at = |at: usize| -> Option<usize> {
        let rest = chars.get(at..)?;
        let first = *rest.first()?;
        for root in &roots {
            if !rest.starts_with(root) {
                continue;
            }
            let absolute = root[0] == '/';
            let whole = match rest.get(root.len()) {
                Some('/') => true,
                // A relative directory is a path only with what follows.
                None => absolute,
                Some(next) => absolute && !in_name(*next),
            };
            if whole {
                return Some(root.len());
            }
        }
        if first == '~' && rest.get(1) == Some(&'/') && rest.get(2).is_some_and(|c| in_name(*c)) {
            return Some(2);
        }
        if first == '/' {
            let slashes = rest.iter().take_while(|c| **c == '/').count();
            // `://` and a name is the mark of an address with a host,
            // not the start of a path. `:///` is an address without a
            // host: an absolute path follows (C161).
            let address = slashes == 2 && at > 0 && chars[at - 1] == ':';
            if !address && rest.get(slashes).is_some_and(|c| in_name(*c)) {
                return Some(slashes);
            }
        }
        None
    };
    let mut out = String::with_capacity(text.len());
    let mut found = false;
    let mut at = 0;
    while at < chars.len() {
        // A written `\n`, `\t` or `\r` ends a line or a word as the
        // character itself does (C161).
        let after_escape =
            at >= 2 && chars[at - 2] == '\\' && matches!(chars[at - 1], 'n' | 't' | 'r');
        let begins = at == 0 || after_escape || !(in_name(chars[at - 1]) || chars[at - 1] == '/');
        let begun = begins
            .then(|| {
                PATH_SCHEMES
                    .iter()
                    .find_map(|scheme| {
                        let scheme: Vec<char> = scheme.chars().collect();
                        let after = at + scheme.len();
                        chars[at..]
                            .starts_with(&scheme)
                            .then(|| path_at(after).map(|n| after + n))
                            .flatten()
                    })
                    .or_else(|| path_at(at).map(|n| at + n))
            })
            .flatten();
        let Some(mut end) = begun else {
            out.push(chars[at]);
            at += 1;
            continue;
        };
        while end < chars.len() && !ends_path(chars[end]) {
            end += 1;
        }
        // The full stop of a sentence is not the path's.
        while end > at + 1 && chars[end - 1] == '.' {
            end -= 1;
        }
        out.push_str(HOST_PATH);
        found = true;
        at = end;
    }
    found.then_some(out)
}

/// What a moved space's data may hold: the limits of maintenance's
/// archives (`shim maint`'s default).
pub const MOVE_LIMITS: Limits = Limits {
    max_bytes: 64 * 1024 * 1024 * 1024,
    max_entries: 1_000_000,
    max_depth: 128,
};

/// The least time limit of each maintenance container of a move: a pack,
/// an unpack or a count. [`move_limit`] adds time for the data's size.
pub const MOVE_LIMIT: Duration = Duration::from_secs(30 * 60);

/// The bytes counted for each entry beyond its content: its header and
/// padding in the archive (1 KiB at most), and the block a copy of it
/// takes on a file system (4 KiB) (C142(6)).
pub const ENTRY_OVERHEAD: u64 = 1024 + 4096;

/// The bytes of a move's copy of a tree of `bytes` in its regular files
/// and `entries` entries: an estimate of what an archive of it, and a copy
/// of it on a file system, each need (C142(6)).
pub fn estimate(bytes: u64, entries: u64) -> u64 {
    bytes.saturating_add(entries.saturating_mul(ENTRY_OVERHEAD))
}

/// The time limit of a maintenance container that packs, unpacks or
/// counts `estimate` bytes: [`MOVE_LIMIT`] and one second for each 8 MiB.
pub fn move_limit(estimate: u64) -> Duration {
    MOVE_LIMIT.saturating_add(Duration::from_secs(estimate / (8 * 1024 * 1024)))
}

/// What an operation of a move noted (C142(1)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Noted {
    /// A hand-over began: the data here is whole; the neutral form is not
    /// there, or (once renamed into place) whole.
    HandOver,
    /// The neutral form is whole and synced: what is left here goes.
    HandedOver,
    /// A take began: the neutral form is whole; the data here is partial.
    Take,
    /// The data here is whole and synced: what is left of the neutral
    /// form goes.
    Taken,
}

impl Noted {
    /// The note's word, as it is written.
    pub fn word(self) -> &'static str {
        match self {
            Noted::HandOver => "hand-over",
            Noted::HandedOver => "handed-over",
            Noted::Take => "take",
            Noted::Taken => "taken",
        }
    }
}

/// The path of a space's note of a move.
pub fn note_path(data_dir: &Path, space: SpaceId) -> PathBuf {
    data_dir.join(MOVES_DIR).join(space.to_string())
}

/// The most bytes of a note read: its word and a newline fit.
const NOTE_MAX: u64 = 64;

/// The directory of the notes, when it is there, must be a directory (not
/// a link) of the Hub's user's, closed to others (C142(7)). `Ok(false)`
/// when it is not there.
fn moves_dir_checked(dir: &Path) -> std::io::Result<bool> {
    dir_checked(dir, "the notes of moves in it are not read")
}

/// A directory of the Hub's own for moves (`podman-moves`, `moving`), when
/// it is there: a directory (not a link) of the Hub's user's, closed to
/// others (C142(7), KF9). `Ok(false)` when it is not there; `refused` says
/// what is not done while it is open.
fn dir_checked(dir: &Path, refused: &str) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let found = match std::fs::symlink_metadata(dir) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let me = rustix::process::geteuid().as_raw();
    if !found.file_type().is_dir() || found.uid() != me || found.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(format!(
            "{} is not a directory of the Hub's user's with mode 0700 (it has mode {:o}, owner \
             {}); {refused}. Give it mode 0700 and the Hub's user",
            dir.display(),
            found.mode() & 0o7777,
            found.uid()
        )));
    }
    Ok(true)
}

/// Reads a space's note of a move: `None` when there is none. A note that
/// cannot be read, holds another word, or lies in a directory open to
/// others, is an error that names it (C139(5), C142(5)): nothing is
/// decided from it. At most [`NOTE_MAX`] bytes are read.
pub fn read_note(data_dir: &Path, space: SpaceId) -> std::io::Result<Option<Noted>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let path = note_path(data_dir, space);
    let named = |e: std::io::Error| {
        std::io::Error::new(
            e.kind(),
            format!("the note {} of a move cannot be read: {e}", path.display()),
        )
    };
    if !moves_dir_checked(&data_dir.join(MOVES_DIR)).map_err(named)? {
        return Ok(None);
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_nofollow())
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(named(e)),
    };
    let mut text = Vec::new();
    file.take(NOTE_MAX).read_to_end(&mut text).map_err(named)?;
    match text.trim_ascii() {
        b"hand-over" => Ok(Some(Noted::HandOver)),
        b"handed-over" => Ok(Some(Noted::HandedOver)),
        b"take" => Ok(Some(Noted::Take)),
        b"taken" => Ok(Some(Noted::Taken)),
        _ => Err(std::io::Error::other(format!(
            "the note {} of a move holds none of `hand-over`, `handed-over`, `take` or \
             `taken`; nothing is decided from it. Look at the file; once the space's move is \
             settled, remove it by hand",
            path.display()
        ))),
    }
}

/// `O_NOFOLLOW`, as `std` takes it: a note that is a link is not read.
fn libc_nofollow() -> i32 {
    i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).unwrap_or(0)
}

/// Writes a space's note of a move whole (a new file, synced, renamed
/// into place, its directory synced), making the directory, mode 0700,
/// or checking the one there.
pub fn write_note(data_dir: &Path, space: SpaceId, noted: Noted) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = data_dir.join(MOVES_DIR);
    if !moves_dir_checked(&dir)? {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)?;
        moves_dir_checked(&dir)?;
    }
    let path = note_path(data_dir, space);
    let new = dir.join(format!(".{space}.new"));
    let _ = std::fs::remove_file(&new);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(noted.word().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&new, &path)?;
    std::fs::File::open(&dir)?.sync_all()
}

/// Removes a space's note of a move; none there is not an error.
pub fn remove_note(data_dir: &Path, space: SpaceId) -> std::io::Result<()> {
    let path = note_path(data_dir, space);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            if let Some(dir) = path.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The spaces with a note of a move, by the names in the notes'
/// directory; files being written (`.<space>.new`) are left out.
pub fn noted_spaces(data_dir: &Path) -> std::io::Result<Vec<SpaceId>> {
    let dir = data_dir.join(MOVES_DIR);
    if !moves_dir_checked(&dir)? {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        if let Ok(space) = entry?.file_name().to_string_lossy().parse() {
            out.push(space);
        }
    }
    out.sort();
    Ok(out)
}

/// What `unreadable_notes` says of the notes of moves (C139(5),
/// C142(7)): each note that cannot be read, named with its path; and,
/// given the spaces of `gone` (noted spaces the records no longer know),
/// each such note, which the space's removal removes.
pub fn notes_to_name(data_dir: &Path, gone: &[SpaceId]) -> Vec<String> {
    let spaces = match noted_spaces(data_dir) {
        Ok(spaces) => spaces,
        Err(e) => {
            return vec![format!(
                "the notes of moves in {} cannot be looked at: {e}",
                data_dir.join(MOVES_DIR).display()
            )];
        }
    };
    let mut out = Vec::new();
    for space in spaces {
        if let Err(e) = read_note(data_dir, space) {
            out.push(format!("{e}"));
        } else if gone.contains(&space) {
            out.push(format!(
                "the note {} of a move names a space that no longer exists; the space's \
                 removal removes it, or remove it by hand once nothing of the space is left",
                note_path(data_dir, space).display()
            ));
        }
    }
    out
}

/// For tests ([`PodmanBackend::cut_hub_removals_after`]): removes at most
/// `entries` entries of the Hub's tree `path`, deepest first, and fails
/// as a removal cut off does. A `path` not there is not an error.
fn remove_some(path: &Path, entries: u64) -> std::io::Result<()> {
    fn walk(dir: &Path, left: &mut u64) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let mut names: Vec<_> = std::fs::read_dir(dir)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?;
        names.sort();
        for name in names {
            if *left == 0 {
                return Ok(());
            }
            if std::fs::symlink_metadata(&name)?.file_type().is_dir() {
                walk(&name, left)?;
                if *left == 0 {
                    return Ok(());
                }
                std::fs::remove_dir(&name)?;
            } else {
                std::fs::remove_file(&name)?;
            }
            *left -= 1;
        }
        Ok(())
    }
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let mut left = entries;
    walk(path, &mut left)?;
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!(
            "the removal of {} was cut off after {entries} entries",
            path.display()
        ),
    ))
}

/// The free bytes for an unprivileged user on the file system of `path`
/// (`statvfs`: available blocks times the fragment size), and its device.
fn free_on(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let device = std::fs::metadata(path)?.dev();
    let stat = rustix::fs::statvfs(path).map_err(std::io::Error::from)?;
    Ok((stat.f_bavail.saturating_mul(stat.f_frsize), device))
}

/// Whether each set of places has the room asked of it: `places` names,
/// for one direction of a move, each place a copy is written and its
/// bytes; places on one file system are counted together. The first file
/// system without room is the answer, naming its places.
pub fn room_in(places: &[(&Path, u64)]) -> std::io::Result<std::result::Result<(), String>> {
    let mut by_device: Vec<(u64, u64, u64, Vec<String>)> = Vec::new();
    for (path, bytes) in places {
        let (free, device) = free_on(path)?;
        match by_device.iter_mut().find(|(d, ..)| *d == device) {
            Some((_, _, needed, names)) => {
                *needed = needed.saturating_add(*bytes);
                names.push(path.display().to_string());
            }
            None => by_device.push((device, free, *bytes, vec![path.display().to_string()])),
        }
    }
    for (_, free, needed, names) in by_device {
        if needed > free {
            return Ok(Err(format!(
                "{} has {free} bytes free, and the move's copies need {needed}",
                names.join(" and ")
            )));
        }
    }
    Ok(Ok(()))
}

/// A detail of an error without the paths of the host its texts name;
/// `None` when they name none.
fn detail_without_host_paths(
    detail: &serde_json::Value,
    roots: &[&Path],
) -> Option<serde_json::Value> {
    use serde_json::Value;
    match detail {
        Value::String(text) => without_host_paths(text, roots).map(Value::String),
        Value::Array(items) => {
            let cleaned: Vec<_> = items
                .iter()
                .map(|item| detail_without_host_paths(item, roots))
                .collect();
            cleaned.iter().any(Option::is_some).then(|| {
                Value::Array(
                    cleaned
                        .into_iter()
                        .zip(items)
                        .map(|(cleaned, item)| cleaned.unwrap_or_else(|| item.clone()))
                        .collect(),
                )
            })
        }
        Value::Object(fields) => {
            let cleaned: Vec<_> = fields
                .iter()
                .map(|(key, value)| (key, value, detail_without_host_paths(value, roots)))
                .collect();
            cleaned.iter().any(|(_, _, c)| c.is_some()).then(|| {
                Value::Object(
                    cleaned
                        .into_iter()
                        .map(|(key, value, c)| (key.clone(), c.unwrap_or_else(|| value.clone())))
                        .collect(),
                )
            })
        }
        _ => None,
    }
}

/// What the Hub's log says of a move's refusal whose paths are left out
/// of what the owner reads (C159(1), C160(3)): the message as it was,
/// and the detail as it was when `detail_changed` says that a path
/// stood in it. A path that stood in the detail only is then named in
/// the log too.
fn original_for_log(error: &Error, detail_changed: bool) -> String {
    match &error.detail {
        Some(detail) if detail_changed => format!("{}; detail: {detail}", error.message),
        _ => error.message.clone(),
    }
}

/// The refusal of a move's operation by the archive's rules, by its kind:
/// changed nothing, as the operation removed what it had made.
fn refusal_error(what: &str, refusal: &Refusal) -> Error {
    let kind = match refusal.kind {
        RefusalKind::Content => "its content is refused",
        RefusalKind::Limit => "it is past a limit of a move",
        RefusalKind::NoSpace => "the disk or a quota is full",
        RefusalKind::Io => "it could not be read or written",
    };
    crate::error::refused(
        what,
        format!(
            "{what}: {kind}: {refusal}; nothing of the space was changed. The rules of a move \
             are in docs/podman.md, \"Moving between the two kinds\""
        ),
    )
}

/// An error of a step taken while a note of the move is there: one that
/// would read as "nothing changed" (a refusal, nothing found) is answered
/// as one that may have changed something, so that the frame asks again
/// and never goes past a note (C142(5)).
fn not_settled(e: Error) -> Error {
    match crate::error::Error::of(&e) {
        Some(crate::error::Error::Refused(_) | crate::error::Error::NotFound(_)) => Error::new(
            ErrorCode::BackendRuntimeRefused,
            format!(
                "{}; a move of the space is noted on this backend, so the step is asked again",
                e.message
            ),
        ),
        _ => e,
    }
}

/// The failure of a crossing whose operation removed what it made and its
/// note, as a typed refusal (C142(5)): the archive's own refusal, a full
/// disk, a limit of time, or else a fault that may be tried again.
fn cleaned_up(what: &str, e: &MaintError) -> Error {
    let refusal = match e {
        MaintError::Transfer(TransferError::Refused(r)) => r.clone(),
        MaintError::Transfer(TransferError::Io(io))
            if io.kind() == std::io::ErrorKind::StorageFull =>
        {
            Refusal {
                entry: String::new(),
                reason: io.to_string(),
                kind: RefusalKind::NoSpace,
            }
        }
        MaintError::TimedOut { .. } | MaintError::OutOfTime { .. } => Refusal {
            entry: String::new(),
            reason: e.to_string(),
            kind: RefusalKind::Limit,
        },
        other => Refusal {
            entry: String::new(),
            reason: other.to_string(),
            kind: RefusalKind::Io,
        },
    };
    refusal_error(what, &refusal)
}

impl PodmanBackend {
    fn moves_data_dir(&self) -> PathBuf {
        self.settings.layout.data_dir().to_path_buf()
    }

    /// The answer of an operation of a move as it leaves this backend
    /// (C159(1)): no refusal of a move tells the owner a path of the
    /// host. The error of a move becomes the failure of a deployment and
    /// a line of its log, which the space's owner reads. The rule is
    /// applied here, once, to every error of every operation of a move,
    /// and not where each error is made: a path in the message or in its
    /// detail is replaced by [`HOST_PATH`], and the message as it was
    /// goes to the Hub's log, for the operator, with the detail as it
    /// was where a path stood in it (C160(3)). What the error is (busy,
    /// refused, not found) is not changed. The preparation and the
    /// removal of a space that a move asked for pass it too (C160(1),
    /// `Backend::move_refusal`).
    pub(super) fn move_answer<T>(
        &self,
        asked: &str,
        space: Option<SpaceId>,
        answer: Result<T>,
    ) -> Result<T> {
        let mut error = match answer {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        // The directories of the host this kind works in: the Hub's and
        // the runtime's. A path under none of them is found by its form.
        let layout = &self.settings.layout;
        let trees = &self.host.trees;
        let roots = [
            layout.data_dir(),
            layout.run_dir(),
            trees.data.as_path(),
            trees.transfer.as_path(),
            trees.logs.as_path(),
            trees.run_i.as_path(),
            trees.run_h.as_path(),
            trees.run_b.as_path(),
        ];
        let message = without_host_paths(&error.message, &roots);
        let detail = error
            .detail
            .as_ref()
            .and_then(|detail| detail_without_host_paths(detail, &roots));
        if message.is_none() && detail.is_none() {
            return Err(error);
        }
        let space = space.map(|space| space.to_string()).unwrap_or_default();
        let busy = matches!(
            crate::error::Error::of(&error),
            Some(crate::error::Error::Busy(_))
        );
        // The error as it was, for the operator: the message, and the
        // detail too where a path stood in it (C160(3)).
        let original = original_for_log(&error, detail.is_some());
        if busy {
            // Asked again every few seconds: not a warning each time.
            tracing::info!(
                backend = %self.settings.name,
                space = %space,
                "{asked} is busy; the paths are left out of what the owner reads: {original}"
            );
        } else {
            tracing::warn!(
                backend = %self.settings.name,
                space = %space,
                "{asked} failed; the paths are left out of what the owner reads: {original}"
            );
        }
        if let Some(message) = message {
            error.message = message;
        }
        if detail.is_some() {
            error.detail = detail;
        }
        Err(error)
    }

    /// The space's container-side id, when it has one; none for a space
    /// this kind never held.
    async fn known_uid(&self, space: SpaceId) -> Result<Option<u32>> {
        match self.records.container_uid(space).await {
            Ok(uid) => Ok(uid),
            Err(e) if e.code == ErrorCode::RequestNotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Holds the space for one operation of a move in this process: a
    /// second one at once is `busy`, as is one while the space is being
    /// removed (C134(3)).
    fn hold_move(&self, space: SpaceId) -> Result<MoveHold<'_>> {
        let mut lifetimes = lock(&self.lifetimes);
        if lifetimes.removing.contains_key(&space) {
            return Err(crate::error::busy(
                "space",
                "the space is being removed on this backend",
            ));
        }
        if lifetimes.counting.contains(&space) {
            return Err(crate::error::busy(
                "space",
                "the space's data is being counted for its move on this backend",
            ));
        }
        // A start that is making its container now (KF3): the move waits
        // for it, and sees its container once it is made.
        if lifetimes.starting.values().any(|s| *s == space) {
            return Err(crate::error::busy(
                "space",
                "an instance of the space is being started on this backend",
            ));
        }
        // A run, a build or a preparation that passed its look (A3): the
        // move waits for it, and sees its container once it is made.
        if lifetimes.working.get(&space).is_some_and(|n| *n > 0) {
            return Err(crate::error::busy(
                "space",
                "a run, a build or a preparation of the space is under way on this backend",
            ));
        }
        if !lifetimes.moving.insert(space) {
            return Err(crate::error::busy(
                "space",
                "another operation of the space's move runs on this backend",
            ));
        }
        Ok(MoveHold(self, space))
    }

    /// The hold of the count before a move (C144(1)). The space still
    /// serves: its starts, runs and builds go on, and only the move's own
    /// operations wait for the count. One count of a space at a time.
    fn hold_count(&self, space: SpaceId) -> Result<CountHold<'_>> {
        let mut lifetimes = lock(&self.lifetimes);
        if lifetimes.removing.contains_key(&space) {
            return Err(crate::error::busy(
                "space",
                "the space is being removed on this backend",
            ));
        }
        if lifetimes.moving.contains(&space) {
            return Err(crate::error::busy(
                "space",
                "an operation of the space's move runs on this backend",
            ));
        }
        if !lifetimes.counting.insert(space) {
            return Err(crate::error::busy(
                "space",
                "the space's data is being counted already on this backend",
            ));
        }
        Ok(CountHold(self, space))
    }

    /// The space's note of a move. One that cannot be read is an error
    /// naming its path, never a refusal read as "nothing changed"
    /// (C142(5)).
    async fn move_note(&self, space: SpaceId) -> Result<Option<Noted>> {
        let data = self.moves_data_dir();
        maint::blocking(move || read_note(&data, space))
            .await
            .map_err(|e| self.maint_error("the note of the space's move", e))?
            .map_err(|e| {
                Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("{e}; nothing of the space's move goes on here until it can be read"),
                )
            })
    }

    /// The space's note of a move, for a step whose answer the space's
    /// owner reads (`what`: the removal of the space, the look at its
    /// data): one that cannot be read is told without its path, which is
    /// the Hub's and goes to its log (C147(3), C149(6)).
    async fn move_note_for_owner(&self, space: SpaceId, what: &str) -> Result<Option<Noted>> {
        self.move_note(space).await.map_err(|e| {
            if e.code != ErrorCode::BackendRuntimeRefused {
                return e;
            }
            tracing::warn!(
                backend = %self.settings.name,
                space = %space,
                "{what} is refused: {}",
                e.message
            );
            Error::new(
                e.code,
                format!(
                    "{what} is refused: the note of the move of space `{space}` cannot be read; \
                     nothing of the space's move goes on here until the operator has made it \
                     readable"
                ),
            )
        })
    }

    /// Refuses a step on the space (`what`: a start, a run, a build, its
    /// preparation or its removal) while a move of the space runs here or
    /// is noted here, across a restart of the Hub (C142(7)). A note that
    /// cannot be read refuses it too, naming the note.
    pub(super) async fn not_moving(&self, space: SpaceId, what: &str) -> Result<()> {
        if lock(&self.lifetimes).moving.contains(&space) {
            return Err(crate::error::busy(
                "space",
                format!("{what} waits: an operation of the space's move runs on this backend"),
            ));
        }
        // A note that cannot be read refuses before anything was made
        // (C148(4)): its path is the Hub's, for its log; the owner is told
        // the space and the state.
        let noted = self.move_note(space).await.map_err(|e| {
            if e.code != ErrorCode::BackendRuntimeRefused {
                return e;
            }
            tracing::warn!(
                backend = %self.settings.name,
                space = %space,
                "{what} is refused: {}",
                e.message
            );
            crate::error::mark_not_started(Error::new(
                e.code,
                format!(
                    "{what} is refused, and nothing was started: the note of the move of space \
                     `{space}` cannot be read; nothing of the space's move goes on here until \
                     the operator has made it readable"
                ),
            ))
        })?;
        match noted {
            None => {
                // The neutral form counts as the helper counts it: the
                // space's data is not simply here while it exists
                // (C145(1)).
                let neutral = self.settings.layout.moving(space);
                if self.hub_has(neutral.clone()).await? {
                    // The path is the Hub's, for its log; the owner is told
                    // the state (C147(3)).
                    tracing::warn!(
                        backend = %self.settings.name,
                        space = %space,
                        "{what} is refused: the space's data is in the neutral form {} of a \
                         move",
                        neutral.display()
                    );
                    return Err(crate::error::mark_not_started(Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!(
                            "{what} is refused: the data of space `{space}` is in the middle of \
                             a move; the move's next step settles it, or, with no move under \
                             way, the operator decides which copy is the space's"
                        ),
                    )));
                }
                Ok(())
            }
            Some(noted) => {
                tracing::warn!(
                    backend = %self.settings.name,
                    space = %space,
                    "{what} is refused: the note {} of the space's move says `{}`",
                    note_path(&self.moves_data_dir(), space).display(),
                    noted.word()
                );
                Err(crate::error::mark_not_started(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "{what} is refused: a move of space `{space}` is not settled on this \
                         backend (its note says `{}`); the move's next step settles it",
                        noted.word()
                    ),
                )))
            }
        }
    }

    /// [`PodmanBackend::not_moving`] for a run, a build or a preparation
    /// of the space, with its hold: taken first, under the lock a move's
    /// operation takes its hold with, so that an operation that begins
    /// later waits for it, and one that ended is seen by its note or its
    /// neutral form (C145(1), A3).
    pub(super) async fn work_on(&self, space: SpaceId, what: &str) -> Result<WorkHold<'_>> {
        let hold = {
            let mut lifetimes = lock(&self.lifetimes);
            if lifetimes.moving.contains(&space) {
                return Err(crate::error::busy(
                    "space",
                    format!("{what} waits: an operation of the space's move runs on this backend"),
                ));
            }
            *lifetimes.working.entry(space).or_default() += 1;
            WorkHold(self, space)
        };
        self.not_moving(space, what).await?;
        Ok(hold)
    }

    /// The removal of a space while a note of its move is there (C142(7)):
    /// refused while the space exists (the move settles first); for a
    /// space the records no longer know, `Ok(true)`: the removal goes on,
    /// and removes the note after the data.
    pub(super) async fn removal_with_note(&self, space: SpaceId) -> Result<bool> {
        if lock(&self.lifetimes).moving.contains(&space) {
            return Err(crate::error::busy(
                "space",
                "an operation of the space's move runs on this backend",
            ));
        }
        let Some(noted) = self
            .move_note_for_owner(space, "the removal of the space")
            .await?
        else {
            return Ok(false);
        };
        if self.records.space(space).await?.is_some() {
            // The path is the Hub's, for its log (C149(6)).
            tracing::info!(
                backend = %self.settings.name,
                space = %space,
                "the removal of the space waits: its note of a move {} says `{}`",
                note_path(&self.moves_data_dir(), space).display(),
                noted.word()
            );
            return Err(crate::error::busy(
                "space",
                format!(
                    "a move of the space is not settled on this backend (its note says `{}`); \
                     the removal waits for the move's next step",
                    noted.word()
                ),
            ));
        }
        Ok(true)
    }

    /// Removes the space's note of a move after its removal.
    pub(super) async fn forget_move_note(&self, space: SpaceId) -> Result<()> {
        self.set_move_note(space, None).await
    }

    /// What `unreadable_notes` says of the notes of moves (C142(7)).
    pub(super) async fn move_notes_to_name(&self) -> Vec<String> {
        let data = self.moves_data_dir();
        let spaces = {
            let data = data.clone();
            maint::blocking(move || noted_spaces(&data))
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .unwrap_or_default()
        };
        let mut gone = Vec::new();
        for space in spaces {
            if matches!(self.records.space(space).await, Ok(None)) {
                gone.push(space);
            }
        }
        let mut out = {
            let gone = gone.clone();
            maint::blocking(move || notes_to_name(&data, &gone))
                .await
                .unwrap_or_else(|e| vec![format!("the notes of moves cannot be looked at: {e}")])
        };
        out.extend(self.neutral_forms_to_name().await);
        out
    }

    /// The neutral forms `moving/<space>` that no move explains (C147(4)):
    /// of a space on this backend, with no note of a move here and no move
    /// of it under way in the records. Each refuses every start of its
    /// space until the operator decides which copy is the space's. Records
    /// that cannot say whether a move is under way have it named with that
    /// condition.
    async fn neutral_forms_to_name(&self) -> Vec<String> {
        let dir = self.settings.layout.moving_dir();
        let notes = self.moves_data_dir();
        let listed = {
            let dir = dir.clone();
            maint::blocking(move || -> std::io::Result<Vec<(SpaceId, bool)>> {
                let entries = match std::fs::read_dir(&dir) {
                    Ok(entries) => entries,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                    Err(e) => return Err(e),
                };
                let mut out = Vec::new();
                for entry in entries {
                    let Ok(space) = entry?.file_name().to_string_lossy().parse::<SpaceId>() else {
                        continue;
                    };
                    let noted = std::fs::symlink_metadata(note_path(&notes, space)).is_ok();
                    out.push((space, noted));
                }
                out.sort();
                Ok(out)
            })
            .await
        };
        let listed = match listed {
            Ok(Ok(listed)) => listed,
            Ok(Err(e)) => {
                return vec![format!(
                    "the neutral forms of moves in {} cannot be looked at: {e}",
                    dir.display()
                )];
            }
            Err(e) => {
                return vec![format!(
                    "the neutral forms of moves cannot be looked at: {e}"
                )];
            }
        };
        let mut out = Vec::new();
        for (space, noted) in listed {
            if noted {
                continue;
            }
            match self.records.space(space).await {
                Ok(Some(name)) if name == self.settings.name => {}
                _ => continue,
            }
            let why = match self.records.move_under_way(space).await {
                Ok(Some(true)) => continue,
                Ok(Some(false)) => "no move of the space is under way",
                Ok(None) | Err(_) => {
                    "the records cannot say whether a move of the space is under way; if none \
                     is"
                }
            };
            out.push(format!(
                "the neutral form {} of space `{space}` is here with no note of a move on this \
                 backend, and {why}, nothing explains it: the space's starts, runs and builds \
                 are refused while it is there. The operator decides which copy is the \
                 space's, and removes the other",
                dir.join(space.to_string()).display()
            ));
        }
        out
    }

    async fn set_move_note(&self, space: SpaceId, noted: Option<Noted>) -> Result<()> {
        let data = self.moves_data_dir();
        maint::blocking(move || match noted {
            Some(noted) => write_note(&data, space, noted),
            None => remove_note(&data, space),
        })
        .await
        .map_err(|e| self.maint_error("the note of the space's move", e))?
        .map_err(|e| io_error("cannot write the note of the space's move", &e))
    }

    /// Whether the Hub's path is there (not following a link), on a thread
    /// for blocking work.
    async fn hub_has(&self, path: PathBuf) -> Result<bool> {
        let shown = path.display().to_string();
        maint::blocking(move || {
            // The neutral forms' directory is checked before a hand-over
            // writes into it and before a take reads from it (KF9).
            if let Some(dir) = path.parent() {
                dir_checked(dir, "no neutral form in it is written or read")?;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|e| self.maint_error("the neutral form", e))?
        .map_err(|e| io_error(&format!("cannot look at {shown}"), &e))
    }

    /// For tests: the Hub's removals of a move's neutral form stop after
    /// `entries` entries with an error, as one cut off by a stop of the
    /// Hub or by its own bound; `None` ends it.
    #[doc(hidden)]
    pub fn cut_hub_removals_after(&self, entries: Option<u64>) {
        lock(&self.lifetimes).cut_hub_removal = entries;
    }

    /// Removes the Hub's own tree `path` (a neutral form, or a partial
    /// one), opening its directories up first.
    async fn remove_hub(&self, path: PathBuf) -> Result<()> {
        let shown = path.display().to_string();
        let cut = lock(&self.lifetimes).cut_hub_removal;
        maint::blocking(move || match cut {
            Some(entries) => remove_some(&path, entries),
            None => transfer::remove_hub_tree(&path, MOVE_LIMITS),
        })
        .await
        .map_err(|e| self.maint_error("the neutral form", e))?
        .map_err(|e| io_error(&format!("cannot remove {shown}"), &e))
    }

    /// What holds the space's data now (C139(5), C134(1), C134(2)): a
    /// container of this Hub's that names the space is `busy` (a stop
    /// deletes it; until then it may still write); one of another
    /// installation, or of none, that names the space or runs as its id,
    /// is refused (never touched); a note of a run or a build of the space
    /// holds it, `busy`, a note that cannot be read counted as the
    /// space's and named.
    async fn nothing_holds(&self, live: &Live, space: SpaceId, uid: u32) -> Result<()> {
        let all =
            live.client.list_all().await.map_err(|e| {
                self.api_error("the runtime user's containers cannot be listed", &e)
            })?;
        let wanted = space.to_string();
        let (mut ours, mut others) = (Vec::new(), Vec::new());
        for c in &all {
            let of_hub = c.labels.get(HUB_LABEL) == Some(&live.hub_label);
            if c.labels.get(SPACE_LABEL) == Some(&wanted) {
                if of_hub {
                    ours.push(shown_name(c));
                } else {
                    others.push(shown_name(c));
                }
                continue;
            }
            if !of_hub {
                match live.client.inspect(&c.id).await {
                    Ok(found) if super::runs_as(&found, uid) => others.push(shown_name(c)),
                    Ok(_) | Err(crate::podman::api::ApiError::Status { code: 404, .. }) => {}
                    Err(e) => {
                        return Err(self.api_error("a container cannot be inspected", &e));
                    }
                }
            }
        }
        if !others.is_empty() {
            return Err(crate::error::refused(
                "the space's data",
                format!(
                    "containers that are not this Hub's name the space or run as its id ({}); \
                     they are never touched, and the space does not move while they are there. \
                     `openseat admin status` names them",
                    others.join(", ")
                ),
            ));
        }
        if !ours.is_empty() {
            return Err(crate::error::busy(
                "the space's data",
                format!(
                    "containers of the space are still there ({}); a stopped instance's \
                     container is deleted by its stop",
                    ours.join(", ")
                ),
            ));
        }
        let runs = self.runs_of_space(space).await?;
        if !runs.is_empty() {
            return Err(crate::error::busy(
                "the space's data",
                format!(
                    "{} of the space's runs are still noted on this backend ({}, under {}); a \
                     note that cannot be read counts as the space's, and `openseat-hub check` \
                     names it with what to do",
                    runs.len(),
                    runs.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    self.moves_data_dir().join(super::runs::RUNS_DIR).display()
                ),
            ));
        }
        let building = self.builds_of_space(space)?;
        if !building.is_empty() {
            return Err(crate::error::busy(
                "the space's data",
                format!(
                    "builds of the space's environments are still under way or being cleaned \
                     up ({})",
                    building.join(", ")
                ),
            ));
        }
        Ok(())
    }

    /// Whether `data/spaces/<space>` is there; another owner's is refused.
    async fn data_there(&self, live: &Live, space: SpaceId, uid: u32) -> Result<bool> {
        match trees::owned(
            &live.maint,
            &Tree::Category(Category::Spaces),
            &space.to_string(),
            uid,
            &[],
            trees::SHORT_LIMIT,
        )
        .await
        {
            Ok(there) => Ok(there),
            Err(MaintError::NotOwned { .. }) => Err(crate::error::refused(
                "the space's data",
                format!(
                    "{} is not a directory of the space's id {uid}: something else is there, \
                     which a move neither takes nor gives",
                    Tree::Space(space).path().display()
                ),
            )),
            Err(e) => Err(self.maint_error("the space's data directory", e)),
        }
    }

    /// Removes `data/spaces/<space>` and what it holds.
    async fn remove_data(&self, live: &Live, space: SpaceId) -> Result<()> {
        live.maint
            .run_ok(
                &MaintOp::Remove {
                    name: space.to_string(),
                },
                &Tree::Category(Category::Spaces),
                None,
                MOVE_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))
    }

    /// `space_data_empty` (C78): refused while a move of the space is not
    /// finished here (a note); `true` for a space this kind never gave an
    /// id, or whose data directory is not there, without maintenance;
    /// else maintenance looks.
    pub(super) async fn space_data_empty_kind(&self, space: SpaceId) -> Result<bool> {
        let live = self.live()?;
        let _hold = self.hold_move(space)?;
        if let Some(noted) = self
            .move_note_for_owner(space, "the look at the space's data")
            .await?
        {
            return Err(crate::error::refused(
                "the space's data",
                format!(
                    "a move of this space is not finished on this backend (its note says `{}`)",
                    noted.word()
                ),
            ));
        }
        // As the helper: while the neutral form exists, the data is not
        // simply here, so the frame never reads "the data never left"
        // from this answer (C145(1)).
        // The path is the Hub's, for its log; the owner, who reads this
        // as the deployment's failure, is told the space and the state
        // (C157(1)).
        let neutral = self.settings.layout.moving(space);
        if self.hub_has(neutral.clone()).await? {
            tracing::warn!(
                backend = %self.settings.name,
                space = %space,
                "the look at the space's data is refused: its neutral form {} is there",
                neutral.display()
            );
            return Err(crate::error::refused(
                "the space's data",
                format!(
                    "the data of space `{space}` is in the middle of a move: a move of this \
                     space is not finished on this backend"
                ),
            ));
        }
        let Some(uid) = self.known_uid(space).await? else {
            return Ok(true);
        };
        self.nothing_holds(&live, space, uid).await?;
        if !self.data_there(&live, space, uid).await? {
            return Ok(true);
        }
        self.data_empty(&live, space).await
    }

    /// Whether the space's data directory here, which is there, is empty.
    async fn data_empty(&self, live: &Live, space: SpaceId) -> Result<bool> {
        let ended = live
            .maint
            .run(
                &MaintOp::IsEmpty,
                &Tree::Space(space),
                None,
                trees::SHORT_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))?;
        match ended.status {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            status => Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the check that the space's data directory is empty ended with status {}{}",
                    status.unwrap_or(-1),
                    ended.said_of_memory()
                ),
            )),
        }
    }

    /// What is here of the space: its container-side id, and whether its
    /// data directory is there.
    async fn here(&self, live: &Live, space: SpaceId) -> Result<(Option<u32>, bool)> {
        let uid = self.known_uid(space).await?;
        let there = match uid {
            Some(uid) => self.data_there(live, space, uid).await?,
            None => false,
        };
        Ok((uid, there))
    }

    /// Removes what is left of the space's data here, which the note says
    /// is not the whole copy, once nothing holds it; errors of a refusal's
    /// kind are answered as not settled (C142(5)).
    async fn remove_left_data(&self, live: &Live, space: SpaceId, uid: Option<u32>) -> Result<()> {
        if let Some(uid) = uid {
            self.nothing_holds(live, space, uid)
                .await
                .map_err(not_settled)?;
        }
        self.remove_data(live, space).await
    }

    /// The error of a note that does not match what is there: nothing is
    /// decided, and an operator looks (C142(1)).
    /// The paths are the Hub's, for its log; the error, which can become
    /// the deployment's failure, names the space and the state (C157(1)).
    fn noted_but(&self, space: SpaceId, noted: Noted, what: &str) -> Error {
        tracing::warn!(
            backend = %self.settings.name,
            space = %space,
            "the note {} says `{}`, but {what}; look at the space's data directory and at {}",
            note_path(&self.moves_data_dir(), space).display(),
            noted.word(),
            self.settings.layout.moving(space).display()
        );
        Error::new(
            ErrorCode::BackendRuntimeRefused,
            format!(
                "the note of the move of space `{space}` says `{}`, but {what}; nothing is \
                 decided from it. The operator looks at the space's data directory and at \
                 its neutral form, which the Hub's log names; once the space's data is \
                 settled, the operator removes the note by hand",
                noted.word(),
            ),
        )
    }

    /// The error of a neutral form found beside data here with no note
    /// (C145(1)): which copy is the space's is not decided; both are kept
    /// and named, and the error is not one that says nothing changed, so
    /// the frame keeps the space held and asks again.
    /// The path is the Hub's, for its log (C157(1)).
    fn neutral_unexplained(&self, space: SpaceId, call: &str) -> Error {
        tracing::warn!(
            backend = %self.settings.name,
            space = %space,
            "{call}: the neutral form {} is there with no note of a move, beside data here",
            self.settings.layout.moving(space).display()
        );
        Error::new(
            ErrorCode::BackendRuntimeRefused,
            format!(
                "{call}: the neutral form of space `{space}` is there with no note of a move \
                 on this backend, and the space's data directory here holds data; which copy \
                 is the space's is not decided from it. The operator looks at both, which the \
                 Hub's log names; once the space's data is settled, the operator removes the \
                 other copy by hand"
            ),
        )
    }

    /// `hand_over_space` (C78, C142): the space's data becomes the neutral
    /// form `moving/<space>`, the Hub's user's. Repeatable, by the note
    /// (C142(1)):
    ///
    /// *   `hand-over` with the neutral form there (renamed into place only
    ///     once whole and synced): the note becomes `handed-over`, and what
    ///     is here goes; without it, the partial form goes and the
    ///     hand-over starts again from the data here, which is whole.
    /// *   `handed-over`: only the removal of what is here goes on.
    /// *   `take` (an undo of a take cut off): the neutral form is whole,
    ///     and what was unpacked here goes.
    /// *   `taken` (an undo of a take that finished): the data here is
    ///     whole; what is left of the neutral form goes, and the hand-over
    ///     is done from the data here.
    ///
    /// Without a note: data here with a neutral form is a state the note
    /// cannot explain (C145(1)), kept and named; nothing to hand over is
    /// `not_found`; a neutral form alone, or beside an empty directory,
    /// is the hand-over done.
    pub(super) async fn hand_over_space_kind(&self, space: SpaceId) -> Result<()> {
        let live = self.live()?;
        let _hold = self.hold_move(space)?;
        let layout = &self.settings.layout;
        let neutral = layout.moving(space);
        let partial = layout.moving_dir().join(format!(".{space}.partial"));
        let noted = self.move_note(space).await?;
        let (uid, there) = self.here(&live, space).await?;
        let has_neutral = self.hub_has(neutral.clone()).await?;
        match noted {
            Some(Noted::HandOver | Noted::HandedOver) if has_neutral => {
                if noted == Some(Noted::HandOver) {
                    self.set_move_note(space, Some(Noted::HandedOver)).await?;
                }
                if there {
                    self.remove_left_data(&live, space, uid).await?;
                }
                self.set_move_note(space, None).await
            }
            // The other side has taken the neutral form since: what is
            // left here goes.
            Some(Noted::HandedOver) => {
                if there {
                    self.remove_left_data(&live, space, uid).await?;
                }
                self.set_move_note(space, None).await
            }
            Some(Noted::HandOver) => {
                // A state the note cannot explain keeps its note and the
                // partial copy, for the operator (C144(4)).
                if !there {
                    return Err(self.noted_but(
                        space,
                        Noted::HandOver,
                        "neither the space's data directory nor its neutral form is there",
                    ));
                }
                self.remove_hub(partial.clone()).await?;
                self.set_move_note(space, None).await?;
                self.hand_over_fresh(&live, space, uid, &neutral, &partial)
                    .await
            }
            Some(Noted::Take) => {
                if !has_neutral {
                    return Err(self.noted_but(
                        space,
                        Noted::Take,
                        "the neutral form, which a take only reads, is not there",
                    ));
                }
                if there {
                    self.remove_left_data(&live, space, uid).await?;
                }
                self.set_move_note(space, None).await
            }
            Some(Noted::Taken) => {
                if !there {
                    return Err(self.noted_but(
                        space,
                        Noted::Taken,
                        "the space's data directory, which the take made whole, is not there",
                    ));
                }
                self.remove_hub(neutral.clone()).await?;
                self.set_move_note(space, None).await?;
                self.hand_over_fresh(&live, space, uid, &neutral, &partial)
                    .await
            }
            None => match (there, has_neutral) {
                // A state the note cannot explain (C145(1)): the data here
                // may be what a start wrote after the hand-over, or what a
                // removal that was not durable left.
                (true, true) if !self.data_empty(&live, space).await? => {
                    Err(self.neutral_unexplained(space, "`hand_over_space`"))
                }
                // An empty directory (a preparation after the hand-over)
                // beside the whole neutral form: the hand-over is done.
                (true, true) => Ok(()),
                (false, true) => Ok(()),
                (true, false) => {
                    self.hand_over_fresh(&live, space, uid, &neutral, &partial)
                        .await
                }
                (false, false) => Err(crate::error::not_found(
                    "`hand_over_space`",
                    "the space has no data directory here to hand over",
                )),
            },
        }
    }

    /// A hand-over from the data here, which is whole, with no note: what
    /// holds it and the room are looked at, the data counted, the note
    /// written, and the work done.
    async fn hand_over_fresh(
        &self,
        live: &Live,
        space: SpaceId,
        uid: Option<u32>,
        neutral: &Path,
        partial: &Path,
    ) -> Result<()> {
        let uid = uid.unwrap_or_default();
        self.nothing_holds(live, space, uid).await?;
        // The count by the rules of the archive: what does not cross is
        // refused, naming the entry, with nothing changed (C142(3)).
        let measured = match live
            .maint
            .measure(&Tree::Space(space), MOVE_LIMITS, MOVE_LIMIT)
            .await
        {
            Ok((bytes, entries)) => estimate(bytes, entries),
            Err(MaintError::Transfer(TransferError::Refused(r))) => {
                return Err(refusal_error("`hand_over_space`", &r));
            }
            Err(e) => return Err(self.maint_error("the count of the space's data", e)),
        };
        if let Err(why) = self.room_for(measured, true).await? {
            return Err(refusal_error(
                "`hand_over_space`",
                &Refusal {
                    entry: String::new(),
                    reason: why,
                    kind: RefusalKind::NoSpace,
                },
            ));
        }
        self.set_move_note(space, Some(Noted::HandOver)).await?;
        self.hand_over_now(live, space, neutral, partial, move_limit(measured))
            .await
    }

    /// The hand-over's work, noted `hand-over`: the neutral form made
    /// beside its place, synced, renamed into it; the note then says
    /// `handed-over`, and the data here is removed (C142(1), (2)). A
    /// failure of the crossing removes the partial form and the note and
    /// is a typed refusal (C142(5)): the data here is as it was.
    async fn hand_over_now(
        &self,
        live: &Live,
        space: SpaceId,
        neutral: &Path,
        partial: &Path,
        limit: Duration,
    ) -> Result<()> {
        let moving_dir = self.settings.layout.moving_dir();
        let made = partial.to_path_buf();
        maint::blocking(move || -> std::io::Result<()> {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(&moving_dir)?;
            transfer::remove_hub_tree(&made, MOVE_LIMITS)?;
            std::fs::DirBuilder::new().mode(0o700).create(&made)
        })
        .await
        .map_err(|e| self.maint_error("the neutral form", e))?
        .map_err(|e| io_error("cannot make the neutral form's directory", &e))?;
        let crossed = live
            .maint
            .cross_out_by(&Tree::Space(space), partial, MOVE_LIMITS, limit, true)
            .await;
        if let Err(e) = crossed {
            // What was made goes; the data here was only read.
            self.remove_hub(partial.to_path_buf()).await?;
            self.set_move_note(space, None).await?;
            return Err(cleaned_up("`hand_over_space`", &e));
        }
        let (from, to) = (partial.to_path_buf(), neutral.to_path_buf());
        maint::blocking(move || -> std::io::Result<()> {
            // Whole and on the disk before it takes its place (C142(2)).
            transfer::sync_hub_tree(&from)?;
            std::fs::rename(&from, &to)?;
            if let Some(dir) = to.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        })
        .await
        .map_err(|e| self.maint_error("the neutral form", e))?
        .map_err(|e| io_error("cannot put the neutral form in its place", &e))?;
        self.set_move_note(space, Some(Noted::HandedOver)).await?;
        self.remove_data(live, space).await?;
        self.set_move_note(space, None).await
    }

    /// `take_space` (C78, C142): the neutral form `moving/<space>` becomes
    /// the space's data directory here, owned by its container-side id,
    /// mode 0700; returns its path. The neutral form must be the Hub's
    /// user's (handed over), and the data directory here absent or empty.
    /// Repeatable, by the note (C142(1)):
    ///
    /// *   `take`: what was unpacked here goes, and the take starts again
    ///     from the neutral form, which is whole.
    /// *   `taken`: only the removal of what is left of the neutral form
    ///     goes on; the data here is whole.
    /// *   `handed-over`, or `hand-over` with the neutral form there (an
    ///     undo of a hand-over): the neutral form is whole; what is left
    ///     here goes, and the take is done from the neutral form.
    /// *   `hand-over` without the neutral form: nothing was handed over;
    ///     the partial form goes, and the data here, which is whole, is
    ///     confirmed.
    ///
    /// The count of the neutral form by the archive's rules, and the room
    /// for both directions (a give-back needs it too), come before the
    /// note: a refusal changes nothing (C142(3), (6)). A failure of the
    /// crossing removes what it made and the note and is a typed refusal
    /// (C142(5)): the neutral form is as it was.
    pub(super) async fn take_space_kind(&self, space: SpaceId) -> Result<PathBuf> {
        let live = self.live()?;
        let _hold = self.hold_move(space)?;
        let layout = &self.settings.layout;
        let neutral = layout.moving(space);
        let partial = layout.moving_dir().join(format!(".{space}.partial"));
        let noted = self.move_note(space).await?;
        let has_neutral = self.hub_has(neutral.clone()).await?;
        match noted {
            Some(Noted::Taken) => {
                let (_, there) = self.here(&live, space).await?;
                if !there {
                    return Err(self.noted_but(
                        space,
                        Noted::Taken,
                        "the space's data directory, which the take made whole, is not there",
                    ));
                }
                self.remove_hub(neutral).await?;
                self.set_move_note(space, None).await?;
                return Ok(Tree::Space(space).path());
            }
            // A hand-over that renamed its whole copy into place and had
            // not yet said so: both copies are whole, and the space's data
            // here was never touched (its removal begins only under
            // `handed-over`). The undo removes the neutral form and keeps
            // the data, as `taken` does on the other side (KF5).
            Some(Noted::HandOver) if has_neutral && self.here(&live, space).await?.1 => {
                self.remove_hub(neutral).await?;
                self.set_move_note(space, None).await?;
                return Ok(Tree::Space(space).path());
            }
            Some(Noted::HandOver | Noted::HandedOver | Noted::Take) if has_neutral => {
                let (uid, there) = self.here(&live, space).await?;
                if there {
                    self.remove_left_data(&live, space, uid).await?;
                }
                self.set_move_note(space, None).await?;
            }
            Some(Noted::HandOver) => {
                let (_, there) = self.here(&live, space).await?;
                // A state the note cannot explain keeps its note and the
                // partial copy, for the operator (C144(4)).
                if !there {
                    return Err(self.noted_but(
                        space,
                        Noted::HandOver,
                        "neither the space's data directory nor its neutral form is there",
                    ));
                }
                self.remove_hub(partial).await?;
                self.set_move_note(space, None).await?;
                return Ok(Tree::Space(space).path());
            }
            Some(Noted::HandedOver) => {
                // The other side took the neutral form since.
                let (uid, there) = self.here(&live, space).await?;
                if there {
                    self.remove_left_data(&live, space, uid).await?;
                }
                self.set_move_note(space, None).await?;
                return Err(crate::error::not_found(
                    "`take_space`",
                    "there is no neutral form of the space to take",
                ));
            }
            Some(Noted::Take) => {
                return Err(self.noted_but(
                    space,
                    Noted::Take,
                    "the neutral form, which a take only reads, is not there",
                ));
            }
            None => {}
        }
        if !has_neutral {
            let (_, there) = self.here(&live, space).await?;
            return if there {
                // Taken, and the neutral form removed: confirmed.
                Ok(Tree::Space(space).path())
            } else {
                Err(crate::error::not_found(
                    "`take_space`",
                    "there is no neutral form of the space to take",
                ))
            };
        }
        self.take_fresh(&live, space, &neutral).await
    }

    /// A take from the neutral form, which is whole, with no note.
    async fn take_fresh(&self, live: &Live, space: SpaceId, neutral: &Path) -> Result<PathBuf> {
        self.handed_over_to_hub(neutral).await?;
        let measured = {
            let path = neutral.to_path_buf();
            maint::blocking(move || transfer::measure_hub_tree(&path, MOVE_LIMITS))
                .await
                .map_err(|e| self.maint_error("the neutral form", e))?
        };
        let summary = match measured {
            Ok(summary) => summary,
            Err(TransferError::Refused(r)) => return Err(refusal_error("`take_space`", &r)),
            Err(TransferError::Io(e)) => {
                return Err(io_error("cannot read the neutral form", &e));
            }
        };
        let needed = estimate(summary.bytes, summary.entries);
        let (uid, _) = self.space_ids(live, space).await?;
        if self.data_there(live, space, uid).await? && !self.data_empty(live, space).await? {
            // Reached only with no note (the noted states remove what is
            // here first): a state the note cannot explain (C145(1)).
            return Err(self.neutral_unexplained(space, "`take_space`"));
        }
        self.nothing_holds(live, space, uid).await?;
        // Room for the take, and for a give-back from here (C142(6)).
        for out in [false, true] {
            if let Err(why) = self.room_for(needed, out).await? {
                return Err(refusal_error(
                    "`take_space`",
                    &Refusal {
                        entry: String::new(),
                        reason: why,
                        kind: RefusalKind::NoSpace,
                    },
                ));
            }
        }
        self.set_move_note(space, Some(Noted::Take)).await?;
        trees::prepare_space(&live.maint, space, uid)
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))?;
        let crossed = live
            .maint
            .cross_in_by(
                neutral,
                &Tree::Space(space),
                (uid, uid),
                MOVE_LIMITS,
                move_limit(needed),
                true,
            )
            .await;
        if let Err(e) = crossed {
            // What was unpacked goes; the neutral form was only read.
            self.remove_data(live, space).await?;
            self.set_move_note(space, None).await?;
            return Err(cleaned_up("`take_space`", &e));
        }
        // Maintenance synced the data here before it answered (C142(2)).
        self.set_move_note(space, Some(Noted::Taken)).await?;
        self.remove_hub(neutral.to_path_buf()).await?;
        self.set_move_note(space, None).await?;
        Ok(Tree::Space(space).path())
    }

    /// The neutral form must be a directory of the Hub's user's (not a
    /// link): one the other kind has not handed over is refused.
    async fn handed_over_to_hub(&self, neutral: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let path = neutral.to_path_buf();
        let found = maint::blocking(move || std::fs::symlink_metadata(&path))
            .await
            .map_err(|e| self.maint_error("the neutral form", e))?
            .map_err(|e| io_error("cannot look at the neutral form", &e))?;
        let me = rustix::process::geteuid().as_raw();
        if !found.file_type().is_dir() || found.uid() != me {
            return Err(crate::error::refused(
                "`take_space`",
                format!(
                    "the neutral form {} is not a directory of the Hub's user: it was not \
                     handed over",
                    neutral.display()
                ),
            ));
        }
        Ok(())
    }

    /// The room a move of `needed` bytes (an [`estimate`]) needs on this
    /// kind, in one direction (`out`: a hand-over, the archive in
    /// `transfer` and the copy in the Hub's data directory; else a take,
    /// the archive in `transfer` and the copy in `data`): `Ok(Err(why))`
    /// names the file system without room.
    async fn room_for(&self, needed: u64, out: bool) -> Result<std::result::Result<(), String>> {
        let transfer_dir = self.host.trees.transfer.clone();
        let copy = if out {
            self.settings.layout.data_dir().to_path_buf()
        } else {
            self.host.trees.data.clone()
        };
        maint::blocking(move || room_in(&[(&transfer_dir, needed), (&copy, needed)]))
            .await
            .map_err(|e| self.maint_error("the free space of a move", e))?
            .map_err(|e| io_error("cannot read the free space of a move", &e))
    }

    /// `space_data_size` (4.3-K, C142(3), (6)): counted by maintenance by
    /// every rule of the archive of a move, changing nothing, while the
    /// space may still run: the [`estimate`] of its bytes and entries. 0
    /// for a space with no id or no data directory here. A tree the rules
    /// refuse is refused before anything stops, naming the entry; refused
    /// too while a move of the space is not finished here.
    pub(super) async fn space_data_size_kind(&self, space: SpaceId) -> Result<Option<u64>> {
        let live = self.live()?;
        let _hold = self.hold_count(space)?;
        if let Some(noted) = self.move_note(space).await? {
            return Err(crate::error::refused(
                "the space's data",
                format!(
                    "a move of this space is not finished on this backend (its note says `{}`)",
                    noted.word()
                ),
            ));
        }
        let Some(uid) = self.known_uid(space).await? else {
            return Ok(Some(0));
        };
        if !self.data_there(&live, space, uid).await? {
            return Ok(Some(0));
        }
        match live
            .maint
            .measure(&Tree::Space(space), MOVE_LIMITS, MOVE_LIMIT)
            .await
        {
            Ok((bytes, entries)) => Ok(Some(estimate(bytes, entries))),
            Err(MaintError::Transfer(TransferError::Refused(r))) => {
                Err(refusal_error("the count of the space's data", &r))
            }
            Err(e) => Err(self.maint_error("the count of the space's data", e)),
        }
    }

    /// `room_for_move` (4.3-K, K-15): room for the copies of `needed`
    /// bytes (an [`estimate`]) in both directions, `storage.no_space`
    /// naming the file system when not.
    pub(super) async fn room_for_move_kind(&self, needed: u64) -> Result<()> {
        for out in [false, true] {
            if let Err(why) = self.room_for(needed, out).await? {
                return Err(Error::new(
                    ErrorCode::StorageNoSpace,
                    format!(
                        "the backend `{}` has no room for a move of {needed} bytes of data \
                         (with the archive's and the file system's room for each entry): \
                         {why}. Free space there, or move a smaller space",
                        self.settings.name
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// The hold of one operation of a move on a space, let go when dropped.
struct MoveHold<'a>(&'a PodmanBackend, SpaceId);

impl Drop for MoveHold<'_> {
    fn drop(&mut self) {
        lock(&self.0.lifetimes).moving.remove(&self.1);
    }
}

/// A run, a build or a preparation of a space under way, let go when
/// dropped.
pub(super) struct WorkHold<'a>(&'a PodmanBackend, SpaceId);

impl Drop for WorkHold<'_> {
    fn drop(&mut self) {
        let mut lifetimes = lock(&self.0.lifetimes);
        if let Some(n) = lifetimes.working.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                lifetimes.working.remove(&self.1);
            }
        }
    }
}

/// The hold of a count before a move, let go when dropped.
struct CountHold<'a>(&'a PodmanBackend, SpaceId);

impl Drop for CountHold<'_> {
    fn drop(&mut self) {
        lock(&self.0.lifetimes).counting.remove(&self.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_written_whole_read_back_and_an_odd_one_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let space = SpaceId::new();
        assert_eq!(read_note(dir.path(), space).unwrap(), None);
        write_note(dir.path(), space, Noted::HandOver).unwrap();
        assert_eq!(read_note(dir.path(), space).unwrap(), Some(Noted::HandOver));
        write_note(dir.path(), space, Noted::Take).unwrap();
        assert_eq!(read_note(dir.path(), space).unwrap(), Some(Noted::Take));
        std::fs::write(note_path(dir.path(), space), b"other").unwrap();
        let e = read_note(dir.path(), space).unwrap_err().to_string();
        assert!(
            e.contains(&note_path(dir.path(), space).display().to_string()),
            "{e}"
        );
        remove_note(dir.path(), space).unwrap();
        remove_note(dir.path(), space).unwrap();
        assert_eq!(read_note(dir.path(), space).unwrap(), None);
    }

    /// [C159(1)] The rule of the boundary: a path of the host is taken
    /// out of a text wherever it stands, and a text without one is left
    /// as it is.
    #[test]
    fn paths_of_the_host_are_taken_out_of_a_text_and_nothing_else_is() {
        let data = Path::new("/var/lib/open seat/data");
        let roots = [data];
        let clean = |text: &str| without_host_paths(text, &roots);
        for kept in [
            "the data of space `abc` is in the middle of a move",
            "The rules of a move are in docs/podman.md, \"Moving between the two kinds\"",
            "3 of the space's runs are still noted on this backend (a, b)",
            "read and/or written; 5 bytes/second; a / b",
            "see https://example.org/docs for more",
        ] {
            assert_eq!(clean(kept), None, "{kept}");
        }
        for (text, wanted) in [
            (
                "cannot look at /var/lib/open seat/data/moving/abc: Permission denied",
                format!("cannot look at {HOST_PATH}: Permission denied"),
            ),
            (
                "the neutral form /srv/hub/moving/abc is not a directory of the Hub's user",
                format!("the neutral form {HOST_PATH} is not a directory of the Hub's user"),
            ),
            (
                "noted (a, under /srv/hub/podman-runs); a note",
                format!("noted (a, under {HOST_PATH}); a note"),
            ),
            (
                "/a/b and `/c/d` and \"/e\" are there, as is /f.",
                format!(
                    "{HOST_PATH} and `{HOST_PATH}` and \"{HOST_PATH}\" are there, as is \
                     {HOST_PATH}."
                ),
            ),
            (
                "/var/lib/open seat/data has 5 bytes free",
                format!("{HOST_PATH} has 5 bytes free"),
            ),
        ] {
            assert_eq!(clean(text).as_deref(), Some(wanted.as_str()), "{text}");
        }
        // A relative data directory is a path with what follows it.
        let relative = [Path::new("hub data")];
        assert_eq!(
            without_host_paths("cannot remove hub data/moving/abc: busy", &relative),
            Some(format!("cannot remove {HOST_PATH}: busy"))
        );
        assert_eq!(without_host_paths("the hub data is here", &relative), None);
        // [C160(2)] A directory of the host is replaced only where a
        // path begins. A short one inside a relative name of the owner's
        // is part of that name.
        let short = [Path::new("/data"), Path::new("/run/user/1000")];
        let clean = |text: &str| without_host_paths(text, &short);
        for kept in [
            "the entry docs/data/x.csv is refused",
            "docs/data/x.csv",
            "see metadata/x and my/data",
            "the entry a/run/user/1000/b is a link",
            "see https://example.org/data/x for more",
            "the home of ~user is not read; a~/b stays",
            // [C161] An address that names a host stays, whatever its
            // scheme; a letter after a backslash is no line break.
            "see http+unix://host/data/x and git+ssh://example.org/run",
            r"the name a\b/data/x and on/data",
        ] {
            assert_eq!(clean(kept), None, "{kept}");
        }
        for (text, wanted) in [
            (
                "docs/data/x.csv is under /data/spaces/abc",
                format!("docs/data/x.csv is under {HOST_PATH}"),
            ),
            ("/data", HOST_PATH.to_owned()),
            (
                "/data: no space left; /database/x too",
                format!("{HOST_PATH}: no space left; {HOST_PATH} too"),
            ),
            (
                "lowerdir=/data/a:/b,upperdir=/run/user/1000/c",
                format!("lowerdir={HOST_PATH}:{HOST_PATH},upperdir={HOST_PATH}"),
            ),
            // [C161] An address of another scheme that names no host
            // holds an absolute path of this machine.
            (
                "dial http+unix:///run/user/1000/podman/podman.sock: connection refused",
                format!("dial http+unix:{HOST_PATH}: connection refused"),
            ),
            (
                "open sqlite:///data/hub.db and oci:///somewhere/else",
                format!("open sqlite:{HOST_PATH} and oci:{HOST_PATH}"),
            ),
            // [C161] A path after a line break, a tab or a carriage
            // return that a program wrote out in a quoted message.
            (
                r#"Error: "stat: no such file\n/data/spaces/abc""#,
                format!(r#"Error: "stat: no such file\n{HOST_PATH}""#),
            ),
            (
                r"a\t/run/user/1000/x b\r/somewhere/else c\n~/d",
                format!(r"a\t{HOST_PATH} b\r{HOST_PATH} c\n{HOST_PATH}"),
            ),
            // An address with a path of the host goes whole.
            (
                "dial unix:///run/user/1000/podman/podman.sock: connection refused",
                format!("dial {HOST_PATH}: connection refused"),
            ),
            (
                "cannot connect to unix:///somewhere/else.sock.",
                format!("cannot connect to {HOST_PATH}."),
            ),
            (
                "read file:///data/spaces/abc/x and file://data/x",
                format!("read {HOST_PATH} and file://data/x"),
            ),
            (
                "the socket \"unix:/run/user/1000/p.sock\" is closed",
                format!("the socket \"unix:{HOST_PATH}\" is closed"),
            ),
            // A path in a home directory, and one with more slashes.
            (
                "open ~/.local/share/containers/storage: permission denied",
                format!("open {HOST_PATH}: permission denied"),
            ),
            (
                "in //data/x and ///etc",
                format!("in {HOST_PATH} and {HOST_PATH}"),
            ),
        ] {
            assert_eq!(clean(text).as_deref(), Some(wanted.as_str()), "{text}");
        }
        let relative = [Path::new("data")];
        for kept in ["metadata/x and docs/data/x.csv", "the data is here"] {
            assert_eq!(without_host_paths(kept, &relative), None, "{kept}");
        }
        assert_eq!(
            without_host_paths("cannot remove data/moving/abc", &relative),
            Some(format!("cannot remove {HOST_PATH}"))
        );
        // No mark of a replacement is left: every character of what
        // comes out is one of the text or of the placeholder.
        for text in [
            "docs/data/x.csv",
            "unix:///data/podman.sock",
            "a/data/b /data /data/",
            "x//data//y",
            "file:///data",
            "~/data /data~ ~/",
        ] {
            let out = clean(text).unwrap_or_else(|| text.to_owned());
            let rest = out.replace(HOST_PATH, "");
            assert!(
                rest.chars().all(|c| !c.is_control() && text.contains(c)),
                "{text}: {out:?}"
            );
        }
        // [C160(3)] The Hub's log gets the detail as it was where a path
        // stood in it, and the message alone where none did.
        let mut error = Error::new(ErrorCode::BackendRuntimeRefused, "refused");
        error.detail = Some(serde_json::json!({"at": "/x/y"}));
        assert_eq!(
            original_for_log(&error, true),
            "refused; detail: {\"at\":\"/x/y\"}"
        );
        assert_eq!(original_for_log(&error, false), "refused");
        // The texts of a detail, at any depth.
        let detail = serde_json::json!({"a": ["/x/y", 1], "b": "plain"});
        assert_eq!(
            detail_without_host_paths(&detail, &roots),
            Some(serde_json::json!({"a": [HOST_PATH, 1], "b": "plain"}))
        );
        assert_eq!(
            detail_without_host_paths(&serde_json::json!({"b": "plain"}), &roots),
            None
        );
    }

    #[test]
    fn room_is_counted_per_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        assert_eq!(room_in(&[(&a, 1), (&b, 1)]).unwrap(), Ok(()));
        // Two parts that each fit, together on one file system, do not.
        // Each is three quarters of what is free, so that what other
        // tests write and remove meanwhile does not decide the answer.
        let (free, _) = free_on(&a).unwrap();
        let half = free / 4 * 3;
        assert!(room_in(&[(&a, half)]).unwrap().is_ok());
        let why = room_in(&[(&a, half), (&b, half)]).unwrap().unwrap_err();
        assert!(why.contains(&a.display().to_string()), "{why}");
        assert!(why.contains(&b.display().to_string()), "{why}");
    }
}
