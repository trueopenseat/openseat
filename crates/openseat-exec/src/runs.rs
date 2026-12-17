//! What the backends share for runs of jobs: the run's directories, the
//! copy of the bundle a run works in, and the check of an output tree for
//! backends that have no helper.
//!
//! A run's directory `<data>/runs/<run id>/` is made by the Hub's process
//! before the run starts. On the systemd backend the helper then gives
//! `work` and `output` to the space's user, and takes `output` back, as a
//! checked read-only tree, when the run is finished.

use openseat_types::id::RunId;
use openseat_types::paths::Layout;
use openseat_types::spec::{OutputTree, RunSpec};
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The deepest tree copied or accepted. The helper's limit is the same.
pub const MAX_DEPTH: usize = 128;

/// The log file of a run.
pub fn run_log(layout: &Layout, run: RunId) -> PathBuf {
    layout.run_logs().join(format!("{run}.log"))
}

/// Makes the run's directory, its copy of the bundle if the spec asks for
/// one, and its output directory if it has one. Fails if the directory
/// exists: a run is started once.
pub fn prepare_scratch(layout: &Layout, spec: &RunSpec) -> io::Result<()> {
    // The gate of `hub.lock` (C89): nothing is made while it is shut.
    openseat_types::shared::files::gate()?;
    let scratch = layout.run_scratch(spec.run_id);
    if let Some(parent) = scratch.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir_all(layout.run_logs())?;
    std::fs::DirBuilder::new().mode(0o700).create(&scratch)?;
    let made = (|| {
        if spec.work_path.is_some() {
            let work = layout.run_work(spec.run_id);
            copy_tree(&spec.bundle_path, &work, 0)?;
            if let Some(values) = &spec.params_file {
                write_params(&work, values)?;
            }
        } else if spec.params_file.is_some() {
            return Err(io::Error::other(
                "the run has values for a file of parameters but no working copy to put it in",
            ));
        }
        if spec.output_path.is_some() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(layout.run_output(spec.run_id))?;
        }
        Ok(())
    })();
    if made.is_err() {
        let _ = remove_scratch(layout, spec.run_id);
    }
    made
}

/// Writes the values of a run's parameters into its working copy, right
/// after the copy and before any backend starts the run or hands the copy
/// to the run's user. The file is new: an entry of that name, a link
/// included, is an error and is not followed.
fn write_params(work: &Path, values: &str) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Write;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let name = openseat_types::params::FILE_NAME;
    let fd = rustix::fs::open(work.join(name), flags, Mode::from_raw_mode(0o600)).map_err(|e| {
        if e == rustix::io::Errno::EXIST {
            io::Error::other(format!(
                "the bundle has an entry `{name}` at its top, where the Hub writes the values \
                 of the parameters; rename or remove it and deploy again"
            ))
        } else {
            io::Error::from(e)
        }
    })?;
    let mut file = std::fs::File::from(fd);
    file.write_all(values.as_bytes())?;
    file.sync_all()
}

/// [`prepare_scratch`] on a thread that may block: the copy of a large
/// bundle takes long, and nothing else of the Hub waits for it.
pub async fn prepare_scratch_blocking(layout: &Layout, spec: &RunSpec) -> io::Result<()> {
    let (layout, spec) = (layout.clone(), spec.clone());
    tokio::task::spawn_blocking(move || prepare_scratch(&layout, &spec))
        .await
        .map_err(io::Error::other)?
}

/// Copies a bundle: directories and regular files, writable by their
/// owner. A bundle holds nothing else; a link or a special file in it is
/// an error, not something to copy.
fn copy_tree(from: &Path, to: &Path, depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(io::Error::other(format!(
            "the bundle is deeper than {MAX_DEPTH} directories"
        )));
    }
    std::fs::DirBuilder::new().mode(0o700).create(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        let target = to.join(entry.file_name());
        if meta.is_dir() {
            copy_tree(&entry.path(), &target, depth + 1)?;
        } else if meta.is_file() {
            std::fs::copy(entry.path(), &target)?;
            let mode = (meta.mode() & 0o777) | 0o600;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        } else {
            return Err(io::Error::other(format!(
                "`{}` in the bundle is neither a file nor a directory",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

/// The instance id a run's unit was started under, from the file the
/// helper leaves in the run's directory. `None` on a backend without a
/// helper, for a run that was never started, and for a file that is not
/// whole or names another run.
pub fn started_instance(layout: &Layout, run: RunId) -> Option<openseat_types::id::InstanceId> {
    use openseat_types::paths::{RUN_STARTED_FILE_NAME, RUN_STARTED_MAX_BYTES, parse_run_started};
    use std::io::Read;
    let path = layout.run_scratch(run).join(RUN_STARTED_FILE_NAME);
    let mut content = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(RUN_STARTED_MAX_BYTES)
        .read_to_end(&mut content)
        .ok()?;
    let (of_run, instance) = parse_run_started(&content)?;
    (of_run == run).then_some(instance)
}

/// Whether the helper was asked to start `run` under `instance`, from its
/// record of the start: `Some(false)` when there is no record at all,
/// `Some(true)` when the record names that instance id, `None` when a
/// record is there and says something else or cannot be read. The helper
/// writes the record before it starts the run's unit.
pub fn helper_was_asked_to_start(
    layout: &Layout,
    run: RunId,
    instance: &openseat_types::id::InstanceId,
) -> Option<bool> {
    use openseat_types::paths::RUN_STARTED_FILE_NAME;
    let path = layout.run_scratch(run).join(RUN_STARTED_FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
        Ok(_) => {}
    }
    (started_instance(layout, run).as_ref() == Some(instance)).then_some(true)
}

/// The ids of the runs that have a directory, in no order, and how many
/// entries of the runs directory are not named by a run's id.
pub fn scratch_directories(layout: &Layout) -> io::Result<(Vec<RunId>, usize)> {
    let top = layout.run_scratch(RunId::new());
    let Some(top) = top.parent() else {
        return Ok((Vec::new(), 0));
    };
    let entries = match std::fs::read_dir(top) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e),
    };
    let (mut runs, mut other) = (Vec::new(), 0);
    for entry in entries {
        match entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            Some(run) => runs.push(run),
            None => other += 1,
        }
    }
    Ok((runs, other))
}

/// Removes a run's directory. Succeeds when there is none. Read-only
/// directories in it, as an accepted output has them, are made writable
/// first.
pub fn remove_scratch(layout: &Layout, run: RunId) -> io::Result<()> {
    remove_tree(&layout.run_scratch(run))
}

/// Removes a tree the Hub's user owns, read-only directories included.
/// Succeeds when nothing is there. A file or a link at `path` is removed
/// as what it is.
///
/// Only the way to `path` is a path. Below it every step is made from an
/// open directory, without following links: a directory that is swapped
/// for a link while this runs is not entered, and no mode outside the
/// tree is changed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags};
    // The gate of `hub.lock` (C89): nothing is removed while it is shut.
    openseat_types::shared::files::gate()?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a tree to remove has a name and a directory it is in",
        ));
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let parent = match rustix::fs::open(parent, flags, Mode::empty()) {
        Ok(parent) => parent,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    remove_entry(parent.as_fd(), name, 0)
}

/// Opens the directory `name` in `dir` for reading and makes it writable
/// for its owner. `None` when it is not a directory (any more).
fn open_to_empty(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<Option<OwnedFd>> {
    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;
    use std::os::fd::AsRawFd;
    let base = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let gone = |e: Errno| matches!(e, Errno::NOENT | Errno::NOTDIR | Errno::LOOP);
    let owner = Mode::from_bits_truncate(0o700);
    match rustix::fs::openat(dir, name, base | OFlags::RDONLY, Mode::empty()) {
        Ok(fd) => {
            // Without the write bit nothing in it can be removed. A
            // failure shows at the removal itself.
            let _ = rustix::fs::fchmod(&fd, owner);
            Ok(Some(fd))
        }
        Err(e) if gone(e) => Ok(None),
        Err(Errno::ACCESS) => {
            // A directory its owner cannot read. Its mode is changed
            // through the descriptor, not through its name.
            let held = match rustix::fs::openat(dir, name, base | OFlags::PATH, Mode::empty()) {
                Ok(held) => held,
                Err(e) if gone(e) => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            rustix::fs::chmod(format!("/proc/self/fd/{}", held.as_raw_fd()), owner)?;
            Ok(Some(rustix::fs::openat(
                &held,
                ".",
                base | OFlags::RDONLY,
                Mode::empty(),
            )?))
        }
        Err(e) => Err(e.into()),
    }
}

fn remove_entry(dir: BorrowedFd<'_>, name: &OsStr, depth: usize) -> io::Result<()> {
    use rustix::fs::AtFlags;
    use rustix::io::Errno;
    // Twice: what was a directory at the first look may be a file or a
    // link at the second.
    for _ in 0..2 {
        match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => return Ok(()),
            // A directory.
            Err(Errno::ISDIR | Errno::PERM) => {}
            Err(e) => return Err(e.into()),
        }
        if depth > MAX_DEPTH {
            return Err(io::Error::other(format!(
                "the tree is deeper than {MAX_DEPTH} directories"
            )));
        }
        let Some(opened) = open_to_empty(dir, name)? else {
            continue;
        };
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::read_from(&opened)? {
            let entry = entry?;
            let entry = entry.file_name().to_bytes();
            if entry != b"." && entry != b".." {
                names.push(OsStr::from_bytes(entry).to_owned());
            }
        }
        for entry in &names {
            remove_entry(opened.as_fd(), entry, depth + 1)?;
        }
        return match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(e.into()),
        };
    }
    Err(io::Error::other(
        "an entry changed between a directory and something else while it was removed",
    ))
}

/// The largest output a backend without a helper accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputLimits {
    pub size: u64,
    pub files: u64,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            size: 1024 * 1024 * 1024,
            files: 50_000,
        }
    }
}

enum Verdict {
    Refused(String),
    TooLarge(String),
    /// An error of the checker's own calls (reading a directory, looking
    /// at an entry): of the content where the content is the Hub's own
    /// user's, of the Hub where the tree is the Hub's copy (R4).
    Fault(std::io::Error, String),
}

struct Walk {
    limits: OutputLimits,
    files: u64,
    entries: u64,
    bytes: u64,
}

impl Walk {
    fn directory(&mut self, dir: &Path, top: &Path, depth: usize) -> Result<(), Verdict> {
        let shown = |path: &Path| {
            path.strip_prefix(top)
                .unwrap_or(path)
                .to_string_lossy()
                .escape_debug()
                .to_string()
        };
        if depth >= MAX_DEPTH {
            return Err(Verdict::Refused(format!(
                "the output is deeper than {MAX_DEPTH} directories"
            )));
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| Verdict::Fault(e, format!("cannot read `{}`", shown(dir))))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| Verdict::Fault(e, format!("cannot read `{}`", shown(dir))))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| Verdict::Fault(e, format!("cannot look at `{}`", shown(&path))))?;
            self.entries += 1;
            if self.entries > self.limits.files {
                return Err(Verdict::TooLarge(format!(
                    "the output holds more than {} files and directories \
                     (`limits.output_files`)",
                    self.limits.files
                )));
            }
            let kind = meta.file_type();
            if kind.is_dir() {
                self.directory(&path, top, depth + 1)?;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500));
            } else if kind.is_file() {
                if meta.mode() & 0o6000 != 0 {
                    return Err(Verdict::Refused(format!(
                        "`{}` has a set-user-id or set-group-id bit",
                        shown(&path)
                    )));
                }
                if meta.nlink() != 1 {
                    return Err(Verdict::Refused(format!(
                        "`{}` has more than one hard link",
                        shown(&path)
                    )));
                }
                self.files += 1;
                self.bytes = self.bytes.saturating_add(meta.len());
                if self.bytes > self.limits.size {
                    return Err(Verdict::TooLarge(format!(
                        "the output is larger than {} bytes (`limits.output_size`)",
                        self.limits.size
                    )));
                }
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400));
            } else {
                let what = if kind.is_symlink() {
                    "a symbolic link"
                } else {
                    "a socket, a pipe or a device"
                };
                return Err(Verdict::Refused(format!("`{}` is {what}", shown(&path))));
            }
        }
        Ok(())
    }
}

/// The check of an output tree for the backends that have no helper: the
/// rules are the helper's, the care is not. The helper opens every entry
/// without following a link and checks the open file; this walk looks at
/// names. It is good enough where the run was the Hub's own user anyway
/// (the `process` backend), and for nothing else. A tree that is refused
/// is removed.
pub fn check_output(path: &Path, limits: OutputLimits) -> OutputTree {
    match check_tree(path, limits) {
        Ok(tree) => tree,
        Err((e, what)) => {
            let _ = remove_tree(path);
            OutputTree::Refused {
                reason: format!("{what}: {e}"),
            }
        }
    }
}

/// The check of the Hub's own copy of an output (the `podman` kind's): the
/// same rules, but an error of reading the tree is the Hub's fault, not the
/// content's (R4). It is answered as `Err`, and the tree is left as it is;
/// only a refusal or a limit removes it.
pub fn check_hub_copy(path: &Path, limits: OutputLimits) -> std::io::Result<OutputTree> {
    check_tree(path, limits)
        .map_err(|(e, what)| std::io::Error::new(e.kind(), format!("{what}: {e}")))
}

fn check_tree(
    path: &Path,
    limits: OutputLimits,
) -> std::result::Result<OutputTree, (std::io::Error, String)> {
    let mut walk = Walk {
        limits,
        files: 0,
        entries: 0,
        bytes: 0,
    };
    let top = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(Verdict::Refused(
            "the output directory is not a directory".to_owned(),
        )),
        Err(e) => Err(Verdict::Fault(
            e,
            "the output directory cannot be read".to_owned(),
        )),
    };
    match top.and_then(|()| walk.directory(path, path, 0)) {
        Ok(()) => {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            Ok(OutputTree::Accepted {
                path: path.to_path_buf(),
                size: walk.bytes,
                files: walk.files,
            })
        }
        Err(Verdict::Fault(e, what)) => Err((e, what)),
        Err(verdict) => {
            let _ = remove_tree(path);
            Ok(match verdict {
                Verdict::Refused(reason) => OutputTree::Refused { reason },
                Verdict::TooLarge(reason) => OutputTree::TooLarge { reason },
                Verdict::Fault(..) => unreachable!("answered above"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instance_id_of_a_run_is_read_from_a_record_that_is_whole_and_names_the_run() {
        use openseat_types::id::InstanceId;
        use openseat_types::paths::{RUN_STARTED_FILE_NAME, run_started_text};
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let (run, other, instance) = (RunId::new(), RunId::new(), InstanceId::new());
        assert_eq!(started_instance(&layout, run), None);
        let record = layout.run_scratch(run).join(RUN_STARTED_FILE_NAME);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, run_started_text(run, &instance)).unwrap();
        assert_eq!(started_instance(&layout, run), Some(instance.clone()));
        // Empty, of the form that held the instance id alone, or the
        // record of another run: no instance id of this run.
        for says_nothing in [
            String::new(),
            instance.to_string(),
            run_started_text(other, &instance),
        ] {
            std::fs::write(&record, &says_nothing).unwrap();
            assert_eq!(started_instance(&layout, run), None, "{says_nothing:?}");
        }
    }

    /// The helper's record of a start tells a run it was asked to start
    /// from one it never was; a record that says something else tells
    /// nothing.
    #[test]
    fn whether_the_helper_was_asked_to_start_a_run_is_read_from_its_record() {
        use openseat_types::id::InstanceId;
        use openseat_types::paths::{RUN_STARTED_FILE_NAME, run_started_text};
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let (run, instance, other) = (RunId::new(), InstanceId::new(), InstanceId::new());
        assert_eq!(
            helper_was_asked_to_start(&layout, run, &instance),
            Some(false)
        );
        let record = layout.run_scratch(run).join(RUN_STARTED_FILE_NAME);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        assert_eq!(
            helper_was_asked_to_start(&layout, run, &instance),
            Some(false)
        );
        std::fs::write(&record, run_started_text(run, &instance)).unwrap();
        assert_eq!(
            helper_was_asked_to_start(&layout, run, &instance),
            Some(true)
        );
        assert_eq!(helper_was_asked_to_start(&layout, run, &other), None);
        std::fs::write(&record, "").unwrap();
        assert_eq!(helper_was_asked_to_start(&layout, run, &instance), None);
    }

    #[test]
    fn a_directory_in_the_way_of_the_values_is_named_and_not_entered() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join(openseat_types::params::FILE_NAME)).unwrap();
        let error = write_params(&work, "{}").unwrap_err().to_string();
        assert!(
            error.contains("rename or remove it") && error.contains(".openseat-params.json"),
            "{error}"
        );
        // A fresh copy takes the file.
        let fresh = dir.path().join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        write_params(&fresh, "{}\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(fresh.join(openseat_types::params::FILE_NAME)).unwrap(),
            "{}\n"
        );
    }

    /// A tree outside the one that is removed: a read-only directory
    /// with a read-only directory and a file in it.
    fn victim(at: &Path) -> PathBuf {
        let victim = at.join("victim");
        std::fs::create_dir_all(victim.join("keep")).unwrap();
        std::fs::write(victim.join("keep/file"), "kept").unwrap();
        for dir in [victim.join("keep"), victim.clone()] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        }
        victim
    }

    fn assert_untouched(victim: &Path) {
        for dir in [victim.to_path_buf(), victim.join("keep")] {
            assert_eq!(
                std::fs::symlink_metadata(&dir).unwrap().mode() & 0o7777,
                0o500,
                "{dir:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(victim.join("keep/file")).unwrap(),
            "kept"
        );
        // So that the temporary directory can go.
        for dir in [victim.to_path_buf(), victim.join("keep")] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn removing_a_tree_removes_links_and_does_not_follow_them() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = victim(tmp.path());
        let top = tmp.path().join("out");
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        std::fs::write(top.join("a/b/f"), "x").unwrap();
        std::os::unix::fs::symlink(&victim, top.join("a/b/link")).unwrap();
        std::os::unix::fs::symlink(victim.join("keep/file"), top.join("a/file")).unwrap();
        std::os::unix::fs::symlink("nowhere", top.join("dangling")).unwrap();
        // Directories nobody can read, enter or write.
        std::fs::create_dir_all(top.join("closed/inner")).unwrap();
        for dir in ["closed/inner", "closed", "a/b", "a"] {
            std::fs::set_permissions(top.join(dir), std::fs::Permissions::from_mode(0o000))
                .unwrap();
        }
        remove_tree(&top).unwrap();
        assert!(!top.exists());
        // A link at the top is removed as a link; nothing is not an error.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        remove_tree(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        remove_tree(&link).unwrap();
        remove_tree(&tmp.path().join("no/such/tree")).unwrap();
        assert_untouched(&victim);
    }

    #[test]
    fn a_directory_swapped_for_a_link_while_its_tree_is_removed_leads_nowhere() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let victim = victim(tmp.path());
        let top = tmp.path().join("out");
        let aside = tmp.path().join("aside");
        let stop = Arc::new(AtomicBool::new(false));
        // Another process of the same user: `sub` is a directory at one
        // moment and a link to the victim at the next.
        let swapper = {
            let (stop, top, aside, victim) =
                (stop.clone(), top.clone(), aside.clone(), victim.clone());
            std::thread::spawn(move || {
                let mut swaps = 0_u32;
                while !stop.load(Ordering::Relaxed) {
                    let sub = top.join("sub");
                    if std::fs::rename(&sub, &aside).is_ok() {
                        let _ = std::os::unix::fs::symlink(&victim, &sub);
                        swaps += 1;
                        std::thread::yield_now();
                        let _ = std::fs::remove_file(&sub);
                        let _ = std::fs::rename(&aside, &sub);
                    }
                }
                swaps
            })
        };
        for _ in 0..400 {
            let deep = top.join("sub/deep");
            if std::fs::create_dir_all(&deep).is_ok() {
                let _ = std::fs::write(deep.join("f"), "x");
                let _ = std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o500));
                let _ = std::fs::set_permissions(
                    top.join("sub"),
                    std::fs::Permissions::from_mode(0o500),
                );
            }
            // It may fail when the tree changes under it. It may not
            // reach the victim.
            let _ = remove_tree(&top);
        }
        stop.store(true, Ordering::Relaxed);
        let swaps = swapper.join().unwrap();
        assert!(swaps > 0, "the directory was never swapped");
        assert_untouched(&victim);
        let _ = remove_tree(&aside);
        let _ = remove_tree(&top);
    }

    #[test]
    fn the_file_of_parameters_is_made_new_and_never_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        write_params(&work, "{\"a\":1}\n").unwrap();
        let file = work.join(openseat_types::params::FILE_NAME);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":1}\n");
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        // Made once: a second write, or an entry the bundle brought, is an
        // error.
        assert!(write_params(&work, "{}").is_err());
        let other = tmp.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, "kept").unwrap();
        std::os::unix::fs::symlink(&victim, other.join(openseat_types::params::FILE_NAME)).unwrap();
        assert!(write_params(&other, "{}").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
    }

    #[test]
    fn a_tree_is_removed_even_when_its_directories_are_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("out");
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        std::fs::write(top.join("a/b/f"), "x").unwrap();
        assert!(matches!(
            check_output(&top, OutputLimits::default()),
            OutputTree::Accepted {
                files: 1,
                size: 1,
                ..
            }
        ));
        assert_eq!(
            std::fs::metadata(top.join("a")).unwrap().mode() & 0o777,
            0o500
        );
        remove_tree(&top).unwrap();
        assert!(!top.exists());
        remove_tree(&top).unwrap();
    }

    /// [R4] An error of reading the Hub's own copy is the Hub's fault: it
    /// is answered as an error and the tree is kept, never refused.
    /// Mutation caught: a read error mapped to `Refused`.
    #[test]
    fn a_fault_of_reading_the_hubs_copy_is_no_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("out");
        std::fs::create_dir_all(top.join("sub")).unwrap();
        std::fs::write(top.join("sub/f"), "x").unwrap();
        std::fs::set_permissions(top.join("sub"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(top.join("sub")).is_ok() {
            // Root reads it anyway: nothing to try here.
            std::fs::set_permissions(top.join("sub"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            return;
        }
        let e = check_hub_copy(&top, OutputLimits::default()).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert!(e.to_string().contains("cannot read `sub`"), "{e}");
        assert!(top.join("sub").exists(), "the tree is kept");
        // Gone altogether: the same.
        std::fs::set_permissions(top.join("sub"), std::fs::Permissions::from_mode(0o700)).unwrap();
        remove_tree(&top).unwrap();
        assert!(check_hub_copy(&top, OutputLimits::default()).is_err());
        // The process kind's check, of a tree its content made, refuses.
        std::fs::create_dir_all(top.join("sub")).unwrap();
        std::fs::set_permissions(top.join("sub"), std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(
            check_output(&top, OutputLimits::default()),
            OutputTree::Refused { .. }
        ));
    }

    #[test]
    fn the_local_check_has_the_helpers_rules() {
        let limits = OutputLimits { size: 10, files: 3 };
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let top = tmp.path().join(name);
            std::fs::create_dir(&top).unwrap();
            std::fs::write(top.join("index.html"), "hi").unwrap();
            top
        };
        let top = make("link");
        std::os::unix::fs::symlink("/etc/passwd", top.join("p")).unwrap();
        assert!(
            matches!(check_output(&top, limits), OutputTree::Refused { reason } if reason.contains("symbolic link"))
        );
        assert!(!top.exists());
        let top = make("hard");
        std::fs::hard_link(top.join("index.html"), top.join("again")).unwrap();
        assert!(
            matches!(check_output(&top, limits), OutputTree::Refused { reason } if reason.contains("hard link"))
        );
        let top = make("suid");
        std::fs::set_permissions(
            top.join("index.html"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        assert!(matches!(
            check_output(&top, limits),
            OutputTree::Refused { .. }
        ));
        let top = make("big");
        std::fs::write(top.join("data"), "0123456789").unwrap();
        assert!(
            matches!(check_output(&top, limits), OutputTree::TooLarge { reason } if reason.contains("output_size"))
        );
        let top = make("many");
        for n in 0..3 {
            std::fs::write(top.join(n.to_string()), "").unwrap();
        }
        assert!(
            matches!(check_output(&top, limits), OutputTree::TooLarge { reason } if reason.contains("output_files"))
        );
        assert!(matches!(
            check_output(&tmp.path().join("absent"), limits),
            OutputTree::Refused { .. }
        ));
    }
}
