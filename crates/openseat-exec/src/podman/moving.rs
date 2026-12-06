//! The three operations of a move on the `podman` kind (piece 4.3-K, C78):
//! a space's data crosses between the runtime's tree `data/spaces/<space>`,
//! owned by the space's container-side id, and the neutral form
//! `<data dir>/moving/<space>`, the Hub's user's, which the `systemd` kind
//! hands over and takes through its helper.
//!
//! *   **Hand-over**: maintenance packs `data/spaces/<space>` by the
//!     archive's rules ([`Maint::cross_out`]); the Hub unpacks it, as its
//!     own, into `moving/.<space>.partial`, checks it again, and renames it
//!     to `moving/<space>`; maintenance then removes the space's tree.
//! *   **Take**: the Hub archives `moving/<space>` by the same rules
//!     ([`Maint::cross_in`]); maintenance unpacks it into the space's new,
//!     empty tree, giving every entry to the space's container-side id; the
//!     Hub then removes `moving/<space>`.
//!
//! Each operation keeps a note of its own, `<data dir>/podman-moves/<space>`
//! (`hand-over` or `take`), written whole before its first change and
//! removed after its last: what it finds when it is asked again (after a
//! crash, a lost answer or an error) is then always read one way, and a
//! repeat finishes or confirms (C78, C119). Without a note, data here and a
//! neutral form together are refused, as the helper refuses them.
//!
//! The archive's rules (`openseat_shim::archive`) are the rules of the
//! crossing in both directions: permission bits are kept, set-id bits are
//! refused, the sticky bit is dropped; links are kept as links, their
//! targets untouched, at most 100 bytes; names at most 255 bytes; hard
//! links, pipes, sockets and devices are refused, naming the entry; owners
//! are not carried, every entry becomes the receiver's (the Hub's user, or
//! the space's container-side id); holes of sparse files are written out,
//! at most 64 MiB of them in all; file modification times are kept;
//! [`MOVE_LIMITS`] bound bytes, entries and depth. A refusal is the
//! archive's typed [`openseat_shim::Refusal`], never read from words.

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

/// What a moved space's data may hold: the limits of maintenance's
/// archives (`shim maint`'s default).
pub const MOVE_LIMITS: Limits = Limits {
    max_bytes: 64 * 1024 * 1024 * 1024,
    max_entries: 1_000_000,
    max_depth: 128,
};

/// The time limit of each maintenance container of a move: a pack, an
/// unpack or a measure of up to [`MOVE_LIMITS`].
pub const MOVE_LIMIT: Duration = Duration::from_secs(30 * 60);

/// What an operation of a move noted before its first change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Noted {
    HandOver,
    Take,
}

impl Noted {
    fn word(self) -> &'static str {
        match self {
            Noted::HandOver => "hand-over",
            Noted::Take => "take",
        }
    }
}

/// The path of a space's note of a move.
pub fn note_path(data_dir: &Path, space: SpaceId) -> PathBuf {
    data_dir.join(MOVES_DIR).join(space.to_string())
}

/// Reads a space's note of a move: `None` when there is none. A note that
/// cannot be read, or holds another word, is an error that names it
/// (C139(5)): nothing is decided from it.
pub fn read_note(data_dir: &Path, space: SpaceId) -> std::io::Result<Option<Noted>> {
    let path = note_path(data_dir, space);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(std::io::Error::new(
                e.kind(),
                format!("the note {} of a move cannot be read: {e}", path.display()),
            ));
        }
    };
    match text.get(..64).unwrap_or(&text).trim_ascii() {
        b"hand-over" => Ok(Some(Noted::HandOver)),
        b"take" => Ok(Some(Noted::Take)),
        _ => Err(std::io::Error::other(format!(
            "the note {} of a move holds neither `hand-over` nor `take`; nothing is decided \
             from it. Look at the file; once the space's move is settled, remove it by hand",
            path.display()
        ))),
    }
}

/// Writes a space's note of a move whole (a new file, synced, renamed
/// into place, its directory synced), making the directory, mode 0700.
pub fn write_note(data_dir: &Path, space: SpaceId, noted: Noted) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = data_dir.join(MOVES_DIR);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)?;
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

impl PodmanBackend {
    fn moves_data_dir(&self) -> PathBuf {
        self.settings.layout.data_dir().to_path_buf()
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
        if !lifetimes.moving.insert(space) {
            return Err(crate::error::busy(
                "space",
                "another operation of the space's move runs on this backend",
            ));
        }
        Ok(MoveHold(self, space))
    }

    async fn move_note(&self, space: SpaceId) -> Result<Option<Noted>> {
        let data = self.moves_data_dir();
        maint::blocking(move || read_note(&data, space))
            .await
            .map_err(|e| self.maint_error("the note of the space's move", e))?
            .map_err(|e| {
                crate::error::refused(
                    "the note of the space's move",
                    format!("{e}; the move waits until it can be read"),
                )
            })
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
        maint::blocking(move || match std::fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| self.maint_error("the neutral form", e))?
        .map_err(|e| io_error(&format!("cannot look at {shown}"), &e))
    }

    /// Removes the Hub's own tree `path` (a neutral form, or a partial
    /// one), opening its directories up first.
    async fn remove_hub(&self, path: PathBuf) -> Result<()> {
        let shown = path.display().to_string();
        maint::blocking(move || transfer::remove_hub_tree(&path, MOVE_LIMITS))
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
    /// finished here (a note, or a neutral form this kind made); `true`
    /// for a space this kind never gave an id, or whose data directory is
    /// not there, without maintenance; else maintenance looks.
    pub(super) async fn space_data_empty_kind(&self, space: SpaceId) -> Result<bool> {
        let live = self.live()?;
        let _hold = self.hold_move(space)?;
        if let Some(noted) = self.move_note(space).await? {
            return Err(crate::error::refused(
                "the space's data",
                format!(
                    "a move of this space is not finished on this backend (its {} is noted)",
                    noted.word()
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
                    "the check that the space's data directory is empty ended with status {}",
                    status.unwrap_or(-1)
                ),
            )),
        }
    }

    /// `hand_over_space` (C78): the space's data becomes the neutral form
    /// `moving/<space>`, the Hub's user's. Repeatable: a hand-over noted
    /// and cut off is finished; one done is confirmed. Data here with a
    /// neutral form and no note is refused, as is nothing to hand over
    /// (`not_found`). A take noted and cut off (its partial tree here, the
    /// neutral form whole) is given back: what it unpacked is removed.
    pub(super) async fn hand_over_space_kind(&self, space: SpaceId) -> Result<()> {
        let live = self.live()?;
        let _hold = self.hold_move(space)?;
        let layout = &self.settings.layout;
        let neutral = layout.moving(space);
        let partial = layout.moving_dir().join(format!(".{space}.partial"));
        let noted = self.move_note(space).await?;
        let uid = self.known_uid(space).await?;
        let there = match uid {
            Some(uid) => self.data_there(&live, space, uid).await?,
            None => false,
        };
        let has_neutral = self.hub_has(neutral.clone()).await?;
        match (noted, there, has_neutral) {
            // A hand-over renamed the neutral form into place and was cut
            // off before the data here was removed; or a take was cut off
            // with the neutral form whole: either way the neutral form is
            // the space's data, and what is here goes.
            (Some(_), true, true) => {
                if let Some(uid) = uid {
                    self.nothing_holds(&live, space, uid).await?;
                }
                self.remove_data(&live, space).await?;
                self.set_move_note(space, None).await
            }
            (Some(_), false, true) | (None, false, true) => self.set_move_note(space, None).await,
            (None, true, true) => Err(crate::error::refused(
                "`hand_over_space`",
                "the space has a data directory here and is handed over already",
            )),
            (_, true, false) => {
                let uid = uid.unwrap_or_default();
                self.nothing_holds(&live, space, uid).await?;
                self.set_move_note(space, Some(Noted::HandOver)).await?;
                self.hand_over_now(&live, space, &neutral, &partial).await
            }
            (noted, false, false) => {
                if noted.is_some() {
                    self.set_move_note(space, None).await?;
                }
                Err(crate::error::not_found(
                    "`hand_over_space`",
                    "the space has no data directory here to hand over",
                ))
            }
        }
    }

    /// The hand-over's work, noted: the neutral form made beside its
    /// place, renamed into it, and the data here removed. A refusal of
    /// the archive, or no room, removes the partial form and the note and
    /// is `refused`: the data here is as it was.
    async fn hand_over_now(
        &self,
        live: &Live,
        space: SpaceId,
        neutral: &Path,
        partial: &Path,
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
            .cross_out(&Tree::Space(space), partial, MOVE_LIMITS, MOVE_LIMIT)
            .await;
        if let Err(e) = crossed {
            let refusal = match &e {
                MaintError::Transfer(TransferError::Refused(r)) => Some(r.clone()),
                MaintError::Transfer(TransferError::Io(io))
                    if io.kind() == std::io::ErrorKind::StorageFull =>
                {
                    Some(Refusal {
                        entry: String::new(),
                        reason: io.to_string(),
                        kind: RefusalKind::NoSpace,
                    })
                }
                _ => None,
            };
            let error = match refusal {
                Some(r) => refusal_error("`hand_over_space`", &r),
                None => self.maint_error("the hand-over of the space's data", e),
            };
            // What was made goes; the data here was only read.
            self.remove_hub(partial.to_path_buf()).await?;
            self.set_move_note(space, None).await?;
            return Err(error);
        }
        let (from, to) = (partial.to_path_buf(), neutral.to_path_buf());
        maint::blocking(move || -> std::io::Result<()> {
            std::fs::rename(&from, &to)?;
            if let Some(dir) = to.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        })
        .await
        .map_err(|e| self.maint_error("the neutral form", e))?
        .map_err(|e| io_error("cannot put the neutral form in its place", &e))?;
        self.remove_data(live, space).await?;
        self.set_move_note(space, None).await
    }

    /// `take_space` (C78): the neutral form `moving/<space>` becomes the
    /// space's data directory here, owned by its container-side id, mode
    /// 0700; returns its path. The neutral form must be the Hub's user's
    /// (handed over), and the data directory here absent or empty.
    /// Repeatable: a take noted and cut off is done again from the
    /// neutral form; one done is confirmed. A refusal of the archive, or
    /// no room, removes what it made and is `refused`: the neutral form is
    /// as it was.
    pub(super) async fn take_space_kind(&self, space: SpaceId) -> Result<PathBuf> {
        let live = self.live()?;
        let _hold = self.hold_move(space)?;
        let neutral = self.settings.layout.moving(space);
        let noted = self.move_note(space).await?;
        let has_neutral = self.hub_has(neutral.clone()).await?;
        if !has_neutral {
            let uid = self.known_uid(space).await?;
            let there = match uid {
                Some(uid) => self.data_there(&live, space, uid).await?,
                None => false,
            };
            if noted.is_some() {
                self.set_move_note(space, None).await?;
            }
            return match (noted, there) {
                // Taken, and the neutral form removed: confirmed.
                (Some(Noted::Take), true) | (None, true) => Ok(Tree::Space(space).path()),
                _ => Err(crate::error::not_found(
                    "`take_space`",
                    "there is no neutral form of the space to take",
                )),
            };
        }
        self.handed_over_to_hub(&neutral).await?;
        // The neutral form's size, by the archive's rules, before anything
        // is made: what does not cross is refused with nothing changed.
        let measured = {
            let path = neutral.clone();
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
        let (uid, _) = self.space_ids(&live, space).await?;
        if noted.is_none() && self.data_there(&live, space, uid).await? {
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
            if ended.status != Some(0) {
                return Err(crate::error::refused(
                    "`take_space`",
                    "the space's data directory here is not empty",
                ));
            }
        }
        self.nothing_holds(&live, space, uid).await?;
        if let Err(why) = self.room_for(summary.bytes, false).await? {
            return Err(refusal_error(
                "`take_space`",
                &Refusal {
                    entry: String::new(),
                    reason: why,
                    kind: RefusalKind::NoSpace,
                },
            ));
        }
        self.set_move_note(space, Some(Noted::Take)).await?;
        // A take cut off left part of the tree: it goes, and the take
        // starts again from the neutral form.
        if noted.is_some() {
            self.remove_data(&live, space).await?;
        }
        trees::prepare_space(&live.maint, space, uid)
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))?;
        let crossed = live
            .maint
            .cross_in(
                &neutral,
                &Tree::Space(space),
                (uid, uid),
                MOVE_LIMITS,
                MOVE_LIMIT,
            )
            .await;
        if let Err(e) = crossed {
            let error = match &e {
                MaintError::Transfer(TransferError::Refused(r)) => refusal_error("`take_space`", r),
                _ => self.maint_error("the take of the space's data", e),
            };
            // What was unpacked goes; the neutral form was only read.
            self.remove_data(&live, space).await?;
            self.set_move_note(space, None).await?;
            return Err(error);
        }
        self.remove_hub(neutral).await?;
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

    /// The room a move of `bytes` needs on this kind, in one direction
    /// (`out`: a hand-over, the archive in `transfer` and the copy in the
    /// Hub's `moving`; else a take, the archive in `transfer` and the copy
    /// in `data`): `Ok(Err(why))` names the file system without room.
    async fn room_for(&self, bytes: u64, out: bool) -> Result<std::result::Result<(), String>> {
        let archive = transfer::archive_bound(Limits {
            max_bytes: bytes,
            max_entries: 0,
            max_depth: 0,
        });
        let transfer_dir = self.host.trees.transfer.clone();
        let copy = if out {
            self.settings.layout.data_dir().to_path_buf()
        } else {
            self.host.trees.data.clone()
        };
        maint::blocking(move || room_in(&[(&transfer_dir, archive), (&copy, bytes)]))
            .await
            .map_err(|e| self.maint_error("the free space of a move", e))?
            .map_err(|e| io_error("cannot read the free space of a move", &e))
    }

    /// `space_data_size` (4.3-K, K-15): measured by maintenance, by the
    /// archive's rules, changing nothing; 0 for a space with no id or no
    /// data directory here. A tree the rules refuse is refused before
    /// anything stops, naming the entry.
    pub(super) async fn space_data_size_kind(&self, space: SpaceId) -> Result<Option<u64>> {
        let live = self.live()?;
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
            Ok((bytes, _)) => Ok(Some(bytes)),
            Err(MaintError::Transfer(TransferError::Refused(r))) => {
                Err(refusal_error("the measure of the space's data", &r))
            }
            Err(e) => Err(self.maint_error("the measure of the space's data", e)),
        }
    }

    /// `room_for_move` (4.3-K, K-15): room for the copies of `bytes` in
    /// both directions, `storage.no_space` naming the file system when
    /// not.
    pub(super) async fn room_for_move_kind(&self, bytes: u64) -> Result<()> {
        for out in [false, true] {
            if let Err(why) = self.room_for(bytes, out).await? {
                return Err(Error::new(
                    ErrorCode::StorageNoSpace,
                    format!(
                        "the backend `{}` has no room for a move of {bytes} bytes of data: {why}. \
                         Free space there, or move a smaller space",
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

    #[test]
    fn room_is_counted_per_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        assert_eq!(room_in(&[(&a, 1), (&b, 1)]).unwrap(), Ok(()));
        // Two halves that each fit, together on one file system, do not.
        let (free, _) = free_on(&a).unwrap();
        let half = free / 2 + 1;
        assert!(room_in(&[(&a, half)]).unwrap().is_ok());
        let why = room_in(&[(&a, half), (&b, half)]).unwrap().unwrap_err();
        assert!(why.contains(&a.display().to_string()), "{why}");
        assert!(why.contains(&b.display().to_string()), "{why}");
    }
}
