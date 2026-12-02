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
use std::io;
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
    let scratch = layout.run_scratch(spec.run_id);
    if let Some(parent) = scratch.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir_all(layout.run_logs())?;
    std::fs::DirBuilder::new().mode(0o700).create(&scratch)?;
    let made = (|| {
        if spec.work_path.is_some() {
            copy_tree(&spec.bundle_path, &layout.run_work(spec.run_id), 0)?;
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

/// Removes a run's directory. Succeeds when there is none. Read-only
/// directories in it, as an accepted output has them, are made writable
/// first.
pub fn remove_scratch(layout: &Layout, run: RunId) -> io::Result<()> {
    remove_tree(&layout.run_scratch(run))
}

/// Removes a tree the Hub's user owns, read-only directories included.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    fn unlock(path: &Path, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if !meta.is_dir() {
            return;
        }
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                unlock(&entry.path(), depth + 1);
            }
        }
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            unlock(path, 0);
            match std::fs::remove_dir_all(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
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
            .map_err(|e| Verdict::Refused(format!("cannot read `{}`: {e}", shown(dir))))?;
        for entry in entries {
            let entry = entry
                .map_err(|e| Verdict::Refused(format!("cannot read `{}`: {e}", shown(dir))))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| Verdict::Refused(format!("cannot look at `{}`: {e}", shown(&path))))?;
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
        Err(e) => Err(Verdict::Refused(format!(
            "the output directory cannot be read: {e}"
        ))),
    };
    match top.and_then(|()| walk.directory(path, path, 0)) {
        Ok(()) => {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            OutputTree::Accepted {
                path: path.to_path_buf(),
                size: walk.bytes,
                files: walk.files,
            }
        }
        Err(verdict) => {
            let _ = remove_tree(path);
            match verdict {
                Verdict::Refused(reason) => OutputTree::Refused { reason },
                Verdict::TooLarge(reason) => OutputTree::TooLarge { reason },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
