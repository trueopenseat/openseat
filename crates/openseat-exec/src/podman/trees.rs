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
    LeftOvers, Maint, MaintError, MaintOp, RUNTIME_ID, Tree, blocking, is_name,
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
/// when it is not there, a second to make it. A directory that is there
/// with another owner or mode is not taken as made (C120(6)): `mkdir` then
/// fails on it, and so does this.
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
    // 0 there as asked; 1 something else there, which `mkdir` refuses;
    // 3 nothing there.
    if there.status == Some(0) {
        return Ok(());
    }
    maint
        .run_ok(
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
        .await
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

/// Whether the directory `name` of `tree` is there with the owner and
/// mode given: `Some(true)` yes, `Some(false)` nothing there, and
/// [`MaintError::NotOwned`] when something else is there (C122(7)).
async fn owned(maint: &Maint, tree: &Tree, name: &str, uid: u32) -> Result<bool, MaintError> {
    let found = maint
        .run(
            &MaintOp::HasDir {
                name: name.to_owned(),
                uid,
                gid: uid,
                mode: PRIVATE_MODE,
            },
            tree,
            None,
            SHORT_LIMIT,
        )
        .await?;
    match found.status {
        Some(0) => Ok(true),
        Some(3) => Ok(false),
        Some(1) => Err(MaintError::NotOwned {
            tree: tree.path().join(name),
            uid,
        }),
        status => Err(MaintError::Failed {
            op: "check-dir",
            tree: tree.path(),
            status: status.unwrap_or(-1),
        }),
    }
}

/// Removes the run `run` of the space whose container-side id is `uid`
/// (C122(7)): only when its directory is the kind's (the runtime user's,
/// 0700) and its `work` or `output` is that id's; a run whose directory is
/// not there is covered; any other owner is [`MaintError::NotOwned`] and
/// nothing of it is removed.
async fn remove_spaces_run(
    maint: &Maint,
    run: &str,
    uid: u32,
    limit: Duration,
) -> Result<(), MaintError> {
    if !owned(maint, &Tree::Category(Category::Runs), run, RUNTIME_ID).await? {
        return Ok(());
    }
    // Each of the two that is there must be `uid`'s; neither there is an
    // empty run directory, no one's data.
    let tree = Tree::Run(run.to_owned());
    for name in ["work", "output"] {
        owned(maint, &tree, name, uid).await?;
    }
    remove_run(maint, run, limit).await
}

/// Removes everything of the space in the kind's trees, without following
/// a link (the shim's removal), each with one maintenance container that
/// mounts only the category or the directory, each waiting at most
/// `limit` (C104 as amended by C120(4) and C122(7)). `uid` is the space's
/// container-side id.
///
/// 1.  each of `runs`, the space's runs: `data/runs/<run>`, removed only
///     when its `work` and `output` are `uid`'s ([`remove_run`]);
/// 2.  each of `run_dirs`, the runtime directories `<RUN_ROOT>/i/<id>` of
///     the space's instances and runs that are still there: what a
///     workload left in them ([`empty_run_dir`]; the Hub removes each
///     directory itself afterwards). They are the Hub's own directories,
///     named by the Hub's records; only their names' form is checked;
/// 3.  `data/spaces/<space>` (removed only when it is `uid`'s) and
///     `data/bundles/<space>` (the runtime user's).
///
/// `runs` and `run_dirs` are the caller's statement of what belongs to the
/// space (its records). Each name's form is checked first: one that is not
/// a name refuses the whole before anything runs. A tree that is there but
/// another id's is [`MaintError::NotOwned`] and is not removed. Every step
/// is tried; the first failure is returned. A tree that is not there is
/// not an error.
///
/// Returns `Ok` only when all are gone, saying what it covered
/// ([`SpaceRemoved`]): a run the caller did not name is not in it. Only
/// then may the caller free the space's container-side id
/// (`spaces.container_uid`, C104): until then the id stays the space's,
/// the row kept as deleted, so that no later space gets that host id over
/// what is left. A run whose removal failed keeps the id. The caller holds
/// the space, and none of its containers runs.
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
    let mut covered = SpaceRemoved::default();
    let mut first: Option<MaintError> = None;
    let mut note = |done: Result<(), MaintError>| match done {
        Ok(()) => true,
        Err(e) => {
            first.get_or_insert(e);
            false
        }
    };
    for run in runs {
        if note(remove_spaces_run(maint, run, uid, limit).await) {
            covered.runs.push(run.clone());
        }
    }
    for id in run_dirs {
        if note(clear_run_dir(maint, id, limit).await) {
            covered.run_dirs.push(id.clone());
        }
    }
    let name = space.to_string();
    for (category, owner) in [(Category::Spaces, uid), (Category::Bundles, RUNTIME_ID)] {
        let tree = Tree::Category(category);
        let done = match owned(maint, &tree, &name, owner).await {
            Ok(false) => Ok(()),
            Ok(true) => {
                maint
                    .run_ok(&MaintOp::Remove { name: name.clone() }, &tree, None, limit)
                    .await
            }
            Err(e) => Err(e),
        };
        if note(done) {
            match category {
                Category::Spaces => covered.data = true,
                _ => covered.bundles = true,
            }
        }
    }
    match first {
        None => Ok(covered),
        Some(e) => Err(e),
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
/// listed in the answer, not an error.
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
    prepare_categories(maint).await?;
    let by_maintenance = hand_over(maint, &op_dirs).await;
    Ok(Started {
        containers,
        op_dirs: Some(op_dirs),
        by_maintenance,
        dropped: maint.transfer().take_dropped(),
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
/// operation directories a dropped operation kept.
pub async fn housekeeping(maint: &Maint) -> Result<Started, MaintError> {
    let containers = maint.remove_left_over().await?;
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
    })
}
