//! The kind's trees (C89, C90, C94, C104, C106): the set-up's directories
//! checked, the category directories under `data` made, a space's trees
//! made and removed, a runtime directory emptied, and what a stopped Hub
//! left removed at the next start. Everything under `data` is made and
//! removed by maintenance ([`crate::podman::maint`]); the Hub only looks
//! at the set-up's directories ([`check`]) and removes its own operation
//! directories.
//!
//! | Tree | Made by | Owner, mode | Removed by |
//! | --- | --- | --- | --- |
//! | `data/spaces`, `bundles`, `envs`, `runs` | [`prepare_categories`] | the runtime user, 0700 | never |
//! | `data/spaces/<space>` | [`prepare_space`] | the space's id, 0700 | [`remove_space`] |
//! | `data/bundles/<space>` | [`prepare_bundles`] | the runtime user, 0700 | [`remove_space`] |
//! | `data/runs/<run>` | [`prepare_run`] | the runtime user, 0700 | [`remove_run`], [`remove_space`] |
//! | `data/runs/<run>/work`, `output` | [`prepare_run`] | the space's id, 0700 | [`remove_run`], [`remove_space`] |
//! | `transfer/op-…` | [`crate::podman::transfer::OpDir::make`] | the Hub's, 0770 | after its operation; [`start`], [`housekeeping`] (by maintenance when the Hub cannot) |
//! | `<RUN_ROOT>/i/<id>`'s entries | the shim and the workload | the space's id | the Hub; else [`empty_run_dir`], [`remove_space`] |

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use openseat_types::id::SpaceId;
use openseat_types::podman::{DATA_ROOT, Party, RUN_ROOT, SOCKET_DIR, TREE_MODES, Trees};
use rustix::fs::FileType;
use rustix::io::Errno;

use crate::podman::maint::{
    LeftOvers, Maint, MaintError, MaintOp, RUNTIME_ID, Tree, blocking, is_name, status,
};
use crate::podman::spec::Category;
use crate::podman::transfer::Cleaned;

/// The mode of a category directory and of a space's data directory.
pub const PRIVATE_MODE: u32 = 0o700;

/// The time limit of one maintenance container that makes, checks or
/// removes a directory. Removing a large tree can take longer; the caller
/// of [`remove_space`] gives its own.
pub const SHORT_LIMIT: Duration = Duration::from_secs(60);

/// The host ids the set-up's trees are checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ids {
    /// The Hub's user and group.
    pub hub: (u32, u32),
    /// The runtime user and its group.
    pub runtime: (u32, u32),
}

impl Ids {
    fn of(&self, party: Party) -> (u32, u32) {
        match party {
            Party::Root => (0, 0),
            Party::Hub => self.hub,
            Party::Runtime => self.runtime,
        }
    }
}

/// One way a path of the set-up's trees is not what the set-up makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRefusal {
    pub path: PathBuf,
    pub reason: String,
}

impl fmt::Display for TreeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.path.display(), self.reason)
    }
}

/// The path of an entry of `TREE_MODES` under the given roots.
fn moved(path: &str, trees: &Trees, socket_dir: &Path) -> PathBuf {
    let data_root = trees.data.parent().unwrap_or(Path::new(DATA_ROOT));
    let run_root = trees.run_i.parent().unwrap_or(Path::new(RUN_ROOT));
    if path == SOCKET_DIR {
        return socket_dir.to_path_buf();
    }
    for (root, now) in [(DATA_ROOT, data_root), (RUN_ROOT, run_root)] {
        if let Some(rest) = path.strip_prefix(root) {
            return now.join(rest.trim_start_matches('/'));
        }
    }
    PathBuf::from(path)
}

/// Whether the path carries a POSIX ACL, looked at without following a
/// link. A file system without extended attributes has none.
fn has_acl(path: &Path) -> Result<bool, String> {
    for name in ["system.posix_acl_access", "system.posix_acl_default"] {
        let mut buf = [0u8; 0];
        match rustix::fs::lgetxattr(path, name, &mut buf) {
            Ok(_) | Err(Errno::RANGE) => return Ok(true),
            Err(Errno::NODATA | Errno::OPNOTSUPP) => {}
            Err(e) => return Err(format!("cannot read its ACL: {e}")),
        }
    }
    Ok(false)
}

/// Checks every directory of [`TREE_MODES`] (C89, C106), under the roots
/// of `trees` and with the socket directory `socket_dir`: each is a
/// directory, not a link, with the owner, the group and the mode the
/// set-up gives it (special bits included), and without a POSIX ACL.
/// Every path is only looked at (`lstat`, `lgetxattr`), never opened, and
/// nothing is followed. Empty when all is as the set-up makes it.
pub fn check_paths(trees: &Trees, socket_dir: &Path, ids: &Ids) -> Vec<TreeRefusal> {
    let mut out = Vec::new();
    for (path, owner, group, mode) in TREE_MODES {
        let path = moved(path, trees, socket_dir);
        let mut refuse = |reason: String| {
            out.push(TreeRefusal {
                path: path.clone(),
                reason,
            })
        };
        let stat = match rustix::fs::lstat(&path) {
            Ok(stat) => stat,
            Err(e) => {
                refuse(format!(
                    "cannot be looked at ({e}); run the set-up (openseat-hub containers setup \
                     --print)"
                ));
                continue;
            }
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            refuse("is not a directory (a link is refused)".to_owned());
            continue;
        }
        let (uid, _) = ids.of(owner);
        let (_, gid) = ids.of(group);
        if stat.st_uid != uid || stat.st_gid != gid {
            refuse(format!(
                "belongs to {}:{}, not to {uid}:{gid} ({}:{})",
                stat.st_uid,
                stat.st_gid,
                owner.user("the runtime user"),
                group.group()
            ));
        }
        let found = stat.st_mode & 0o7777;
        if found != mode {
            refuse(format!("has mode {found:04o}, not {mode:04o}"));
        }
        match has_acl(&path) {
            Ok(false) => {}
            Ok(true) => refuse("carries a POSIX ACL, which the set-up never gives".to_owned()),
            Err(why) => refuse(why),
        }
    }
    out
}

/// Checks the parents of both roots of `trees` and of `socket_dir`, up to
/// `/`: each a directory, not a link, owned by root and not writable by
/// its group or others (C106). A parent that another user could change
/// would let that user replace the trees.
pub fn check_parents(trees: &Trees, socket_dir: &Path) -> Vec<TreeRefusal> {
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut out = Vec::new();
    let roots = [
        trees.data.parent().map(Path::to_path_buf),
        trees.run_i.parent().map(Path::to_path_buf),
        Some(socket_dir.to_path_buf()),
    ];
    for root in roots.into_iter().flatten() {
        for parent in root.ancestors().skip(1) {
            if seen.iter().any(|p| p == parent) {
                continue;
            }
            seen.push(parent.to_path_buf());
            let mut refuse = |reason: String| {
                out.push(TreeRefusal {
                    path: parent.to_path_buf(),
                    reason,
                })
            };
            match rustix::fs::lstat(parent) {
                Err(e) => refuse(format!("cannot be looked at: {e}")),
                Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::Directory => {
                    refuse("is not a directory (a link is refused)".to_owned())
                }
                Ok(stat) if stat.st_uid != 0 => {
                    refuse(format!("belongs to user {}, not to root", stat.st_uid))
                }
                Ok(stat) if stat.st_mode & 0o022 != 0 => refuse(format!(
                    "has mode {:04o}: its group or others may change it",
                    stat.st_mode & 0o7777
                )),
                Ok(_) => {}
            }
        }
    }
    out
}

/// [`check_paths`] and [`check_parents`]: what 4.3-F's `check` reports for
/// the trees (C106), each with its message. Empty when the set-up's trees
/// are as it makes them.
pub fn check(trees: &Trees, socket_dir: &Path, ids: &Ids) -> Vec<TreeRefusal> {
    let mut out = check_paths(trees, socket_dir, ids);
    out.extend(check_parents(trees, socket_dir));
    out
}

/// Makes the directory `name` in the mounted `tree`, owned by the
/// container-side `uid` and `gid`, mode [`PRIVATE_MODE`], unless it is
/// there as asked: one maintenance container to look (read-only), and,
/// when it is not there as asked, a second to make it. The space owns what
/// is in its trees and may change a mode (C127(3)): a directory of that
/// owner and group with another mode is taken and given [`PRIVATE_MODE`]
/// again. Something else there (not a directory, a link, another owner or
/// group) is [`MaintError::NotOwned`] and is not taken (C120(6)).
async fn make_unless_there(
    maint: &Maint,
    tree: &Tree,
    name: &str,
    (uid, gid): (u32, u32),
) -> Result<(), MaintError> {
    let there = maint
        .run(
            &MaintOp::HasDir {
                name: name.to_owned(),
                uid,
                gid,
                mode: PRIVATE_MODE,
            },
            tree,
            None,
            SHORT_LIMIT,
        )
        .await?;
    match there.status {
        Some(status::AS_ASKED) => return Ok(()),
        Some(status::NOTHING | status::OTHER_MODE) => {}
        Some(status::SOMETHING_ELSE) => {
            return Err(MaintError::NotOwned {
                tree: tree.path().join(name),
                uid,
            });
        }
        status => {
            return Err(MaintError::Failed {
                op: "check-dir",
                tree: tree.path(),
                status: status.unwrap_or(-1),
            });
        }
    }
    let made = maint
        .run(
            &MaintOp::Mkdir {
                name: name.to_owned(),
                uid,
                gid,
                mode: PRIVATE_MODE,
            },
            tree,
            None,
            SHORT_LIMIT,
        )
        .await?;
    match made.status {
        Some(status::AS_ASKED) => Ok(()),
        // Made in between by something else.
        Some(status::SOMETHING_ELSE) => Err(MaintError::NotOwned {
            tree: tree.path().join(name),
            uid,
        }),
        status => Err(MaintError::Failed {
            op: "mkdir",
            tree: tree.path(),
            status: status.unwrap_or(-1),
        }),
    }
}

/// Makes `data/spaces`, `data/bundles`, `data/envs` and `data/runs`, each
/// the runtime user's, mode 0700, where they are not there: maintenance
/// with `data` mounted (C116(2)). At the Hub's start ([`start`]); the set-up
/// makes only `data`.
pub async fn prepare_categories(maint: &Maint) -> Result<(), MaintError> {
    let data = Tree::Category(Category::Data);
    for category in Category::UNDER_DATA {
        let name = category.name().unwrap_or_default();
        make_unless_there(maint, &data, name, (RUNTIME_ID, RUNTIME_ID)).await?;
    }
    maint.set_categories_ready();
    Ok(())
}

/// Makes the space's data directory `data/spaces/<space>`, owned by the
/// space's container-side id `uid` (its group the same), mode 0700 (§3
/// "File work", F8-1), unless it is there so. Maintenance with only the
/// category `data/spaces` mounted. Returns the directory's path, the same
/// in the space's containers. The caller holds the space.
pub async fn prepare_space(maint: &Maint, space: SpaceId, uid: u32) -> Result<PathBuf, MaintError> {
    if uid == RUNTIME_ID {
        return Err(MaintError::Plan(
            "a space never has the container-side id 0".to_owned(),
        ));
    }
    let tree = Tree::Category(Category::Spaces);
    make_unless_there(maint, &tree, &space.to_string(), (uid, uid)).await?;
    Ok(Tree::Space(space).path())
}

/// Makes `data/bundles/<space>`, the runtime user's, mode 0700, unless it
/// is there so: the directory every bundle of the space is unpacked under
/// (maintenance with only the category `data/bundles` mounted). It must be
/// the runtime user's, never the space's: the mount check reads paths as
/// text, and an entry the space could replace with a link would send a
/// later mount elsewhere (`spec`, "The mount check is lexical"). The
/// caller holds the space.
pub async fn prepare_bundles(maint: &Maint, space: SpaceId) -> Result<PathBuf, MaintError> {
    let tree = Tree::Category(Category::Bundles);
    make_unless_there(maint, &tree, &space.to_string(), (RUNTIME_ID, RUNTIME_ID)).await?;
    Ok(Tree::Bundles(space).path())
}

/// Makes a run's directory `data/runs/<run>`, the runtime user's, mode
/// 0700, and in it `work` and `output`, the space's container-side id
/// `uid`'s, mode 0700, each unless it is there so (§3 "File work",
/// `start_run`): a run id given again for another space finds `work` of
/// another owner and fails. The run's directory is the runtime user's for
/// the same reason as [`prepare_bundles`]: only `work` and `output` are
/// the space's. Returns the run's directory. The caller holds the run.
pub async fn prepare_run(maint: &Maint, run: &str, uid: u32) -> Result<PathBuf, MaintError> {
    if !is_name(run) {
        return Err(MaintError::Plan(format!(
            "`{}` is not the id of a run",
            run.escape_debug()
        )));
    }
    if uid == RUNTIME_ID {
        return Err(MaintError::Plan(
            "a space never has the container-side id 0".to_owned(),
        ));
    }
    let category = Tree::Category(Category::Runs);
    make_unless_there(maint, &category, run, (RUNTIME_ID, RUNTIME_ID)).await?;
    let tree = Tree::Run(run.to_owned());
    for name in ["work", "output"] {
        make_unless_there(maint, &tree, name, (uid, uid)).await?;
    }
    Ok(tree.path())
}

/// Removes a run's directory `data/runs/<run>` with its two trees,
/// without following a link (maintenance with only the category
/// mounted). A run that has none is not an error. The caller holds the
/// run, which has ended.
pub async fn remove_run(maint: &Maint, run: &str, limit: Duration) -> Result<(), MaintError> {
    maint
        .run_ok(
            &MaintOp::Remove {
                name: run.to_owned(),
            },
            &Tree::Category(Category::Runs),
            None,
            limit,
        )
        .await
}

/// What [`remove_space`] covered: every tree it was given or found, each
/// removed or not there (C122(7)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpaceRemoved {
    /// The runs whose directory was removed or was not there.
    pub runs: Vec<String>,
    /// The runtime directories emptied.
    pub run_dirs: Vec<String>,
    /// `data/spaces/<space>` was removed or was not there.
    pub data: bool,
    /// `data/bundles/<space>` was removed or was not there.
    pub bundles: bool,
}

/// Whether the directory `name` of `tree` is there with the container-side
/// owner and group `owner`, whatever its mode, and each of `children` in
/// it (a name and its owner, the group the same) either not there or that
/// owner's directory (C127(3), C127(7)): one maintenance container for
/// all, read-only, waiting at most `limit`. `Ok(true)` yes, `Ok(false)`
/// nothing there, and [`MaintError::NotOwned`] when something else is
/// there.
pub(crate) async fn owned(
    maint: &Maint,
    tree: &Tree,
    name: &str,
    owner: u32,
    children: &[(&str, u32)],
    limit: Duration,
) -> Result<bool, MaintError> {
    let found = maint
        .run(
            &MaintOp::Owns {
                name: name.to_owned(),
                uid: owner,
                gid: owner,
                children: children
                    .iter()
                    .map(|&(child, uid)| (child.to_owned(), uid, uid))
                    .collect(),
            },
            tree,
            None,
            limit,
        )
        .await?;
    match found.status {
        Some(status::AS_ASKED) => Ok(true),
        Some(status::NOTHING) => Ok(false),
        Some(status::SOMETHING_ELSE) => Err(MaintError::NotOwned {
            tree: tree.path().join(name),
            uid: owner,
        }),
        status => Err(MaintError::Failed {
            op: "owns",
            tree: tree.path(),
            status: status.unwrap_or(-1),
        }),
    }
}

/// Whether anything is at the space's data directory `data/spaces/<S>`:
/// the second look of its removal (C137(3)). A directory of the space's
/// `uid`, or something else there, counts; only nothing there does not.
pub async fn space_dir_there(maint: &Maint, space: SpaceId, uid: u32) -> Result<bool, MaintError> {
    match owned(
        maint,
        &Tree::Category(Category::Spaces),
        &space.to_string(),
        uid,
        &[],
        SHORT_LIMIT,
    )
    .await
    {
        Ok(there) => Ok(there),
        Err(MaintError::NotOwned { .. }) => Ok(true),
        Err(e) => Err(e),
    }
}

/// The end of a call with a time limit for the whole (C127(7)).
struct Deadline {
    /// `None` when the limit reaches past what the clock can say: no end.
    end: Option<tokio::time::Instant>,
    limit: Duration,
}

impl Deadline {
    /// Any duration is accepted (C130(1)): one too long for the clock
    /// (`Duration::MAX`) is no end at all, never an overflow.
    fn new(limit: Duration) -> Deadline {
        Deadline {
            end: tokio::time::Instant::now().checked_add(limit),
            limit,
        }
    }

    /// What is left of the whole, at most `most`; [`MaintError::OutOfTime`]
    /// when nothing is.
    fn left(&self, most: Duration) -> Result<Duration, MaintError> {
        let Some(end) = self.end else {
            return Ok(most);
        };
        let left = end.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            Err(MaintError::OutOfTime {
                what: "removing the space",
                limit: self.limit,
            })
        } else {
            Ok(left.min(most))
        }
    }
}

/// Removes the run `run` of the space whose container-side id is `uid`
/// (C122(7), C127(7)): only when its directory is the runtime user's and
/// each of its `work` and `output` that is there is `uid`'s, all checked
/// by one maintenance container; a run whose directory is not there is
/// covered; anything else is [`MaintError::NotOwned`] and nothing of it is
/// removed.
async fn remove_spaces_run(
    maint: &Maint,
    run: &str,
    uid: u32,
    deadline: &Deadline,
) -> Result<(), MaintError> {
    let runs = Tree::Category(Category::Runs);
    let children = [("work", uid), ("output", uid)];
    let limit = deadline.left(SHORT_LIMIT)?;
    if !owned(maint, &runs, run, RUNTIME_ID, &children, limit).await? {
        return Ok(());
    }
    remove_run(maint, run, deadline.left(Duration::MAX)?).await
}

/// Removes everything of the space in the kind's trees, without following
/// a link (the shim's removal), each step with one maintenance container
/// that mounts only the category or the directory (C104 as amended by
/// C120(4), C122(7) and C127(2), C127(7)). `uid` is the space's
/// container-side id. `limit` bounds the whole call but one delete: each
/// container's calls get at most what is left of it, and once nothing is
/// left, what is not done stays and the call is [`MaintError::OutOfTime`];
/// the container under way when time runs out is then deleted within the
/// entry's `api_timeout` ([`Maint::run`], A1 of the review of 4.3-M). Any
/// duration is accepted; one longer than the clock can count is no limit.
///
/// 1.  `data/spaces/<space>` is checked first: when something else is
///     there (another id's directory, a link, not a directory), the call
///     ends with [`MaintError::NotOwned`] before anything is removed; when
///     the check fails, with that failure. Not there lets the call go on.
/// 2.  each of `runs`, the space's runs: `data/runs/<run>`, removed only
///     when it is the runtime user's and its `work` and `output` are
///     `uid`'s ([`remove_run`]);
/// 3.  each of `run_dirs`, the runtime directories `<RUN_ROOT>/i/<id>` of
///     the space's instances and runs that are still there: emptied only
///     when it is empty already or every entry in it is `uid`'s, else
///     [`MaintError::NotOwned`] and nothing of it is removed (the Hub
///     removes each directory itself afterwards). One that is gone
///     already is covered, with no container (C130(1));
/// 4.  `data/bundles/<space>` (the runtime user's);
/// 5.  `data/spaces/<space>`, last, and only when every earlier step of
///     this call succeeded (C130(1)): it is what ties the space to its
///     id, so after a failure it stays, and a repeat of the call finishes.
///     `SpaceRemoved::data` is then `false`.
///
/// The checks look at the owner, the group and the type, never the mode:
/// the space owns its trees and may change their modes, and maintenance
/// removes with its capabilities whatever the mode (C127(3)).
///
/// `runs` and `run_dirs` are the caller's statement of what belongs to the
/// space (its records). Each name's form is checked first: one that is not
/// a name refuses the whole before anything runs. After the first step,
/// every step is tried while time is left; the first failure is returned.
/// A tree that is not there is not an error.
///
/// Returns `Ok` only when all are gone, saying what it covered
/// ([`SpaceRemoved`]): a run the caller did not name is not in it. The
/// kind frees nothing itself: the Deployer releases the space's
/// container-side id (the store's `container_uids`, C104) once the kind's
/// `Backend::remove_space` answers `Ok`, so that answer must come only
/// when this call answered `Ok`; until then the id stays the space's, so
/// that no later space gets that host id over what is left. A run whose
/// removal failed keeps the id. The caller holds the space, and none of
/// its containers runs. [`remove_space_owned`] finds the runs by
/// ownership, for a space whose records are gone.
pub async fn remove_space(
    maint: &Maint,
    space: SpaceId,
    uid: u32,
    runs: &[String],
    run_dirs: &[String],
    limit: Duration,
) -> Result<SpaceRemoved, MaintError> {
    if uid == RUNTIME_ID {
        return Err(MaintError::Plan(
            "a space never has the container-side id 0".to_owned(),
        ));
    }
    for (what, name) in runs
        .iter()
        .map(|r| ("run", r))
        .chain(run_dirs.iter().map(|d| ("runtime directory", d)))
    {
        if !is_name(name) {
            return Err(MaintError::Plan(format!(
                "`{}` is not the id of a {what}; nothing of the space was removed",
                name.escape_debug()
            )));
        }
    }
    let deadline = Deadline::new(limit);
    let name = space.to_string();
    let spaces = Tree::Category(Category::Spaces);
    // The proof first: nothing is removed for a space whose data directory
    // is another id's (C127(2)).
    let data_there = owned(maint, &spaces, &name, uid, &[], deadline.left(SHORT_LIMIT)?).await?;
    let mut covered = SpaceRemoved::default();
    let mut first: Option<MaintError> = None;
    let note = |first: &mut Option<MaintError>, done: Result<(), MaintError>| match done {
        Ok(()) => true,
        Err(e) => {
            first.get_or_insert(e);
            false
        }
    };
    for run in runs {
        if note(
            &mut first,
            remove_spaces_run(maint, run, uid, &deadline).await,
        ) {
            covered.runs.push(run.clone());
        }
    }
    for id in run_dirs {
        let done = match deadline.left(Duration::MAX) {
            Ok(left) => clear_owned_run_dir(maint, id, uid, left).await,
            Err(e) => Err(e),
        };
        if note(&mut first, done) {
            covered.run_dirs.push(id.clone());
        }
    }
    let bundles = Tree::Category(Category::Bundles);
    let done = async {
        if owned(
            maint,
            &bundles,
            &name,
            RUNTIME_ID,
            &[],
            deadline.left(SHORT_LIMIT)?,
        )
        .await?
        {
            let limit = deadline.left(Duration::MAX)?;
            maint
                .run_ok(
                    &MaintOp::Remove { name: name.clone() },
                    &bundles,
                    None,
                    limit,
                )
                .await?;
        }
        Ok(())
    }
    .await;
    covered.bundles = note(&mut first, done);
    // The proof goes last, and only when everything else went (C130(1)):
    // after a failure it stays, and the call is repeated.
    let earlier_failed = first.is_some();
    let done = async {
        if data_there && !earlier_failed {
            let limit = deadline.left(Duration::MAX)?;
            maint
                .run_ok(
                    &MaintOp::Remove { name: name.clone() },
                    &spaces,
                    None,
                    limit,
                )
                .await?;
        }
        Ok(())
    }
    .await;
    covered.data = note(&mut first, done) && !earlier_failed;
    match first {
        None => Ok(covered),
        Some(e) => Err(e),
    }
}

/// [`remove_space`] for a space whose run records are gone with its row
/// (B2 of the review of 4.3-M and 4.3-D): first the proof that the
/// space's data directory, if there, is `uid`'s; then every run directory under
/// `data/runs` that holds a `work` or `output` of `uid` is removed, by one
/// maintenance container that mounts only the category
/// ([`MaintOp::RemoveOwned`]); then [`remove_space`] with the runtime
/// directories `run_dirs` the caller found by their entries for the
/// space's host id. `limit` bounds the whole as there.
pub async fn remove_space_owned(
    maint: &Maint,
    space: SpaceId,
    uid: u32,
    run_dirs: &[String],
    limit: Duration,
) -> Result<SpaceRemoved, MaintError> {
    if uid == RUNTIME_ID {
        return Err(MaintError::Plan(
            "a space never has the container-side id 0".to_owned(),
        ));
    }
    let deadline = Deadline::new(limit);
    // The proof first (C127(2), C130(1)): nothing of the space's runs is
    // removed while its data directory is another id's.
    owned(
        maint,
        &Tree::Category(Category::Spaces),
        &space.to_string(),
        uid,
        &[],
        deadline.left(SHORT_LIMIT)?,
    )
    .await?;
    maint
        .run_ok(
            &MaintOp::RemoveOwned { uid },
            &Tree::Category(Category::Runs),
            None,
            deadline.left(Duration::MAX)?,
        )
        .await?;
    remove_space(
        maint,
        space,
        uid,
        &[],
        run_dirs,
        deadline.left(Duration::MAX)?,
    )
    .await
}

/// Empties the runtime directory `<RUN_ROOT>/i/<id>` of a space being
/// removed only when every entry in it is the container-side `uid`'s (or
/// it is empty): else [`MaintError::NotOwned`], and nothing is removed
/// (C127(2)).
async fn clear_owned_run_dir(
    maint: &Maint,
    id: &str,
    uid: u32,
    limit: Duration,
) -> Result<(), MaintError> {
    // One that is gone already (the Hub removed it after an earlier call)
    // is covered, and no container is made for it: its mount would be
    // refused (C130(1)).
    if !maint.run_dir_there(id).await? {
        return Ok(());
    }
    let tree = Tree::RunDir(id.to_owned());
    let ended = maint
        .run(&MaintOp::ClearOwned { uid }, &tree, None, limit)
        .await?;
    match ended.status {
        Some(status::AS_ASKED) => Ok(()),
        Some(status::SOMETHING_ELSE) => Err(MaintError::NotOwned {
            tree: tree.path(),
            uid,
        }),
        status => Err(MaintError::Failed {
            op: "clear",
            tree: tree.path(),
            status: status.unwrap_or(-1),
        }),
    }
}

/// Empties the runtime directory `<RUN_ROOT>/i/<id>` that the Hub could
/// not remove itself (an entry the workload made and closed to the Hub,
/// C94): maintenance with only that directory mounted removes every entry,
/// following no link, and leaves the directory, which the Hub then removes
/// (at most once per housekeeping: the caller counts). The instance or run
/// must have ended: no other container may have the directory mounted; the
/// caller holds it.
pub async fn empty_run_dir(maint: &Maint, id: &str) -> Result<(), MaintError> {
    clear_run_dir(maint, id, SHORT_LIMIT).await
}

async fn clear_run_dir(maint: &Maint, id: &str, limit: Duration) -> Result<(), MaintError> {
    if !is_name(id) {
        return Err(MaintError::Plan(format!(
            "`{}` is not the id of a runtime directory",
            id.escape_debug()
        )));
    }
    maint
        .run_ok(&MaintOp::Clear, &Tree::RunDir(id.to_owned()), None, limit)
        .await
}

/// What [`start`] and [`housekeeping`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Started {
    /// Maintenance containers left, removed or not.
    pub containers: LeftOvers,
    /// Operation directories left, removed or not by the Hub; `None` when
    /// there was nothing to clean ([`housekeeping`] with none kept).
    pub op_dirs: Option<Cleaned>,
    /// Operation directories the Hub could not empty, handed to a
    /// maintenance container (C122(6)): each name, with why when it is
    /// still kept.
    pub by_maintenance: Vec<(String, Option<String>)>,
    /// Operation directories kept when an operation's future was dropped
    /// since the last report (C122(5)), by name.
    pub dropped: Vec<String>,
    /// Why the category directories are not made yet: at [`start`], a
    /// maintenance container left by a stopped Hub that may still run
    /// keeps `data` busy ([`MaintError::Busy`], C127(5)). Housekeeping then
    /// tries again until they are made, and says here why it could not.
    /// `None` once they are made or found, and when this pass did not try.
    /// Until they are made, the space operations fail on their own.
    pub categories: Option<String>,
}

/// Cleans `transfer` on a thread for blocking work.
async fn clean(maint: &Maint) -> Result<Cleaned, MaintError> {
    let transfer = maint
        .transfer()
        .try_clone()
        .map_err(|e| MaintError::Transfer(e.into()))?;
    blocking(move || transfer.clean())
        .await?
        .map_err(|e| MaintError::Transfer(e.into()))
}

/// At the Hub's start, before any other maintenance or crossing: removes
/// the maintenance containers and the operation directories a stopped Hub
/// left (C116(3): they count against the entry's cap), then makes the
/// category directories that are not there. What could not be removed is
/// listed in the answer, not an error, and so is a category directory
/// that a left-over container that may still run keeps busy
/// ([`Started::categories`]; housekeeping makes it later).
///
/// An error makes the kind's entry unavailable with its reason (C120(3)),
/// and never stops the Hub or another entry: the runtime cannot be listed
/// (`Api`), the transfer directory cannot be read or cleaned within its
/// time (`Transfer`), or a category cannot be made. Every step is bounded
/// in time: the calls by the client's limits, the clean by
/// [`crate::podman::transfer::CLEAN_TIME`], each container by
/// [`SHORT_LIMIT`].
pub async fn start(maint: &Maint) -> Result<Started, MaintError> {
    let containers = maint.remove_left_over().await?;
    let op_dirs = clean(maint).await?;
    let categories = if maint.categories_ready() {
        None
    } else {
        match prepare_categories(maint).await {
            Ok(()) => None,
            Err(e) if e.is_busy() => {
                maint.set_categories_owed();
                Some(e.to_string())
            }
            Err(e) => return Err(e),
        }
    };
    let by_maintenance = hand_over(maint, &op_dirs).await;
    Ok(Started {
        containers,
        op_dirs: Some(op_dirs),
        by_maintenance,
        dropped: maint.transfer().take_dropped(),
        categories,
    })
}

/// The operation directories `cleaned` kept, each handed to a maintenance
/// container that empties it (C122(6)): opened to the runtime's group, a
/// `clear` with only that directory mounted, bounded by [`SHORT_LIMIT`]
/// like every operation, then removed by the Hub. What still cannot be
/// removed stays counted for the next housekeeping. At most
/// [`crate::podman::transfer::KEPT_NAMES`] at a time.
async fn hand_over(maint: &Maint, cleaned: &Cleaned) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for (name, _) in &cleaned.kept_names {
        let done = async {
            let transfer = maint
                .transfer()
                .try_clone()
                .map_err(|e| MaintError::Transfer(e.into()))?;
            let opened = name.clone();
            blocking(move || transfer.open_for_maintenance(&opened))
                .await?
                .map_err(|e| MaintError::Transfer(e.into()))?;
            maint
                .run_ok(
                    &MaintOp::Clear,
                    &Tree::OpDir(name.clone()),
                    None,
                    SHORT_LIMIT,
                )
                .await?;
            let transfer = maint
                .transfer()
                .try_clone()
                .map_err(|e| MaintError::Transfer(e.into()))?;
            let removed = name.clone();
            blocking(move || transfer.remove_kept(&removed))
                .await?
                .map_err(|e| MaintError::Transfer(e.into()))
        }
        .await;
        out.push((name.clone(), done.err().map(|e| e.to_string())));
    }
    out
}

/// In the kind's housekeeping (4.3-F, C120(2), C120(3), C122(5), C122(6)):
/// removes the maintenance containers left by label, which ends a
/// [`MaintError::Busy`] (what it cannot remove stays counted and, when it
/// may run, keeps its trees busy); when
/// [`crate::podman::transfer::Transfer::kept`] counts operation
/// directories this Hub could not remove, cleans `transfer` again and
/// hands what the Hub still cannot empty to maintenance; and reports the
/// operation directories a dropped operation kept; and makes the category
/// directories when [`start`] could not (C127(5)).
pub async fn housekeeping(maint: &Maint) -> Result<Started, MaintError> {
    let containers = maint.remove_left_over().await?;
    // What the start could not make; a failure is said, and tried again.
    let categories = if maint.categories_owed() {
        prepare_categories(maint).await.err().map(|e| e.to_string())
    } else {
        None
    };
    let op_dirs = if maint.transfer().kept() > 0 {
        Some(clean(maint).await?)
    } else {
        None
    };
    let by_maintenance = match &op_dirs {
        Some(cleaned) => hand_over(maint, cleaned).await,
        None => Vec::new(),
    };
    Ok(Started {
        containers,
        op_dirs,
        by_maintenance,
        dropped: maint.transfer().take_dropped(),
        categories,
    })
}
