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
//! | `data/runs/<run>` | [`prepare_run`] | the runtime user, 0700 | [`remove_run`] |
//! | `data/runs/<run>/work`, `output` | [`prepare_run`] | the space's id, 0700 | [`remove_run`] |
//! | `transfer/op-…` | [`crate::podman::transfer::OpDir::make`] | the Hub's, 0770 | after its operation; [`start`] |
//! | `<RUN_ROOT>/i/<id>`'s entries | the shim and the workload | the space's id | the Hub; else [`empty_run_dir`] |

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use openseat_types::id::SpaceId;
use openseat_types::podman::{DATA_ROOT, Party, RUN_ROOT, SOCKET_DIR, TREE_MODES, Trees};
use rustix::fs::FileType;
use rustix::io::Errno;

use crate::podman::maint::{LeftOvers, Maint, MaintError, MaintOp, RUNTIME_ID, Tree, is_name};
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

/// Makes the directory `name` in the mounted `tree` unless it is there:
/// one maintenance container when it is made, a second to tell an entry
/// that is there from a failure.
async fn make_unless_there(
    maint: &Maint,
    tree: &Tree,
    name: &str,
    (uid, gid): (u32, u32),
) -> Result<(), MaintError> {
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
    if made.status == Some(0) {
        return Ok(());
    }
    // Failed: already there (which `mkdir` refuses), or something else.
    let there = maint
        .run(
            &MaintOp::Exists {
                name: name.to_owned(),
            },
            tree,
            None,
            SHORT_LIMIT,
        )
        .await?;
    match there.status {
        Some(0 | 1) => Ok(()),
        _ => Err(MaintError::Failed {
            op: "mkdir",
            tree: tree.path(),
            status: made.status.unwrap_or(-1),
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
    Ok(())
}

/// Makes the space's data directory `data/spaces/<space>`, owned by the
/// space's container-side id `uid` (its group the same), mode 0700 (§3
/// "File work", F8-1), unless it is there. Maintenance with only the
/// category `data/spaces` mounted. Returns the directory's path, the same
/// in the space's containers.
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
/// is there: the directory every bundle of the space is unpacked under
/// (maintenance with only the category `data/bundles` mounted). It must be
/// the runtime user's, never the space's: the mount check reads paths as
/// text, and an entry the space could replace with a link would send a
/// later mount elsewhere (`spec`, "The mount check is lexical").
pub async fn prepare_bundles(maint: &Maint, space: SpaceId) -> Result<PathBuf, MaintError> {
    let tree = Tree::Category(Category::Bundles);
    make_unless_there(maint, &tree, &space.to_string(), (RUNTIME_ID, RUNTIME_ID)).await?;
    Ok(Tree::Bundles(space).path())
}

/// Makes a run's directory `data/runs/<run>`, the runtime user's, mode
/// 0700, and in it `work` and `output`, the space's container-side id
/// `uid`'s, mode 0700, each unless it is there (§3 "File work",
/// `start_run`). The run's directory is the runtime user's for the same
/// reason as [`prepare_bundles`]: only `work` and `output` are the
/// space's. Returns the run's directory.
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
/// mounted). A run that has none is not an error.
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

/// Removes the space's trees, `data/spaces/<space>` and
/// `data/bundles/<space>`, without following a link (the shim's removal):
/// one maintenance container for each, with only the category mounted.
/// Each waits at most `limit`. A tree that is not there is not an error.
///
/// Returns `Ok` only when both are gone. Only then may the caller free
/// the space's container-side id (`spaces.container_uid`, C104): until
/// then the id stays the space's, the row kept as deleted, so that no
/// later space gets that host id over what is left.
pub async fn remove_space(
    maint: &Maint,
    space: SpaceId,
    limit: Duration,
) -> Result<(), MaintError> {
    let name = space.to_string();
    for category in [Category::Spaces, Category::Bundles] {
        maint
            .run_ok(
                &MaintOp::Remove { name: name.clone() },
                &Tree::Category(category),
                None,
                limit,
            )
            .await?;
    }
    Ok(())
}

/// Empties the runtime directory `<RUN_ROOT>/i/<id>` that the Hub could
/// not remove itself (an entry the workload made and closed to the Hub,
/// C94): maintenance with only that directory mounted removes every entry,
/// following no link, and leaves the directory, which the Hub then removes
/// (at most once per housekeeping: the caller counts). The instance or run
/// must have ended: no other container may have the directory mounted.
pub async fn empty_run_dir(maint: &Maint, id: &str) -> Result<(), MaintError> {
    if !is_name(id) {
        return Err(MaintError::Plan(format!(
            "`{}` is not the id of a runtime directory",
            id.escape_debug()
        )));
    }
    maint
        .run_ok(
            &MaintOp::Clear,
            &Tree::RunDir(id.to_owned()),
            None,
            SHORT_LIMIT,
        )
        .await
}

/// What [`start`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Started {
    /// Maintenance containers a stopped Hub left, removed or not.
    pub containers: LeftOvers,
    /// Operation directories a stopped Hub left, removed or not.
    pub op_dirs: Cleaned,
}

/// At the Hub's start, before any other maintenance or crossing: removes
/// the maintenance containers and the operation directories a stopped Hub
/// left (C116(3): they count against the entry's cap), then makes the
/// category directories that are not there. What could not be removed is
/// listed in the answer, not an error; a failure to list or to make is.
pub async fn start(maint: &Maint) -> Result<Started, MaintError> {
    let containers = maint.remove_left_over().await?;
    let op_dirs = maint
        .transfer()
        .clean()
        .map_err(|e| MaintError::Transfer(e.into()))?;
    prepare_categories(maint).await?;
    Ok(Started {
        containers,
        op_dirs,
    })
}
