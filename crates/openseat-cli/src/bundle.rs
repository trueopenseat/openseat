//! The bundle: which files of a project directory go into it, and the
//! `tar.gz` archive itself. The same tree always gives the same bytes, so
//! that the server recognises a bundle it already has.

use crate::output::{Failure, Result};
use openseat_types::api::meta::Limits;
use openseat_types::error::{BundleRejection, Error, ErrorCode};
use openseat_types::project;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// The name of the ignore file of a project, with the syntax of `.gitignore`.
pub const IGNORE_FILE: &str = ".openseatignore";

/// A file larger than this is left out, as stage 1 §14 says.
pub const MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Directories that are never part of a bundle, wherever they are.
const EXCLUDED_DIRS: &[&str] = &[".git", ".venv", "__pycache__", ".Rproj.user"];

/// Directories that are never part of a bundle, by their path from the root.
const EXCLUDED_PATHS: &[&str] = &["renv/library", "renv/staging"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    File {
        size: u64,
    },
    /// A symbolic link and where it points, as written.
    Link {
        target: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the project directory, with `/` as separator.
    pub rel: String,
    pub path: PathBuf,
    pub kind: Kind,
    /// `0o755` for an executable file, otherwise `0o644`.
    pub mode: u32,
}

/// The files of a project directory that belong in its bundle.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    /// Sorted by path.
    pub entries: Vec<Entry>,
    /// Files left out because their name says they hold secrets.
    pub secrets: Vec<String>,
    /// Files left out because they are larger than [`MAX_FILE_SIZE`].
    pub too_large: Vec<String>,
}

impl Tree {
    pub fn has(&self, rel: &str) -> bool {
        self.entries.iter().any(|e| e.rel == rel)
    }
}

/// Whether a file name says the file holds secrets: environment files, and
/// the usual names of private keys and stored credentials. A template such
/// as `.env.example` is not one.
pub fn looks_secret(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == ".env" {
        return true;
    }
    if let Some(suffix) = lower.strip_prefix(".env.") {
        return !matches!(suffix, "example" | "sample" | "template" | "dist");
    }
    matches!(
        lower.as_str(),
        ".renviron" | ".netrc" | "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519"
    )
}

fn is_virtualenv(dir: &Path) -> bool {
    dir.join("pyvenv.cfg").is_file()
}

fn rel_text(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for part in rel.components() {
        match part {
            Component::Normal(name) => parts.push(name.to_str()?),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        0o755
    } else {
        0o644
    }
}

#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> u32 {
    0o644
}

/// Lists the files of `root` that belong in a bundle: everything except what
/// `.gitignore` and `.openseatignore` name, version control data, virtual
/// environments, package libraries, caches, files that look like secrets and
/// files that are too large.
pub fn walk(root: &Path) -> Result<Tree> {
    let fail = |what: String| Failure::usage(format!("cannot read the project directory: {what}"));
    let root = root
        .canonicalize()
        .map_err(|e| fail(format!("{}: {e}", root.display())))?;
    let filter_root = root.clone();
    let walker = ignore::WalkBuilder::new(&root)
        // Hidden files are part of a project unless a rule says otherwise.
        .hidden(false)
        // Only rules inside the project count, so that the same project
        // gives the same bundle on every machine.
        .parents(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .git_ignore(true)
        .require_git(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        .follow_links(false)
        .filter_entry(move |entry| {
            let Some(kind) = entry.file_type() else {
                return true;
            };
            if !kind.is_dir() {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            if EXCLUDED_DIRS.contains(&name.as_ref()) || is_virtualenv(entry.path()) {
                return false;
            }
            rel_text(&filter_root, entry.path())
                .is_none_or(|rel| !EXCLUDED_PATHS.contains(&rel.as_str()))
        })
        .build();

    let mut tree = Tree::default();
    for entry in walker {
        let entry = entry.map_err(|e| fail(e.to_string()))?;
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let rel = rel_text(&root, path).ok_or_else(|| {
            fail(format!(
                "the name of {} is not valid UTF-8; rename it or list it in {IGNORE_FILE}",
                path.display()
            ))
        })?;
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| fail(format!("{}: {e}", path.display())))?;
        let name = entry.file_name().to_string_lossy();
        if meta.is_dir() {
            continue;
        }
        if looks_secret(&name) {
            tree.secrets.push(rel);
            continue;
        }
        if meta.is_symlink() {
            let target =
                std::fs::read_link(path).map_err(|e| fail(format!("{}: {e}", path.display())))?;
            tree.entries.push(Entry {
                rel,
                path: path.to_owned(),
                kind: Kind::Link { target },
                mode: 0o777,
            });
        } else if meta.is_file() {
            if meta.len() > MAX_FILE_SIZE {
                tree.too_large.push(rel);
                continue;
            }
            tree.entries.push(Entry {
                rel,
                path: path.to_owned(),
                kind: Kind::File { size: meta.len() },
                mode: file_mode(&meta),
            });
        }
        // Sockets, pipes and devices are not content; the server refuses
        // them, so they are left out.
    }
    tree.entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    tree.secrets.sort();
    tree.too_large.sort();
    Ok(tree)
}

/// Whether a link at `rel` that points to `target` stays inside the project.
/// The check is on the text of the paths: every directory of a bundle is a
/// real directory, because links are stored as links.
pub fn link_stays_inside(rel: &str, target: &Path) -> bool {
    let mut depth = rel.split('/').count() as i64 - 1;
    for part in target.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

/// Refuses a bundle the server would refuse, before it is uploaded. The
/// server checks again; this only saves the upload.
pub fn check_limits(tree: &Tree, archive_len: u64, limits: &Limits) -> Result<()> {
    if archive_len > limits.bundle_bytes {
        return Err(rejected(
            BundleRejection::TooLarge,
            format!(
                "the bundle is {} packed and the server accepts at most {}; leave files out with {IGNORE_FILE}, or ask the operator to raise limits.bundle_size",
                human_size(archive_len),
                human_size(limits.bundle_bytes)
            ),
        ));
    }
    let files = tree.entries.len() as u64;
    if files > limits.bundle_files {
        return Err(rejected(
            BundleRejection::TooManyFiles,
            format!(
                "the bundle has {files} files and the server accepts at most {}; leave files out with {IGNORE_FILE}, or ask the operator to raise limits.bundle_files",
                limits.bundle_files
            ),
        ));
    }
    Ok(())
}

fn rejected(reason: BundleRejection, message: String) -> Failure {
    Error::new(ErrorCode::DeployBundleRejected, message)
        .with_detail(reason)
        .into()
}

/// Writes the archive. Entries are in path order, with no owner, no time
/// and only two modes, so the bytes depend on the content alone.
pub fn build(tree: &Tree) -> Result<Vec<u8>> {
    if !tree.has(project::FILE_NAME) {
        return Err(Failure::usage(format!(
            "{} is left out by an ignore rule, and a bundle needs it at its root; remove the rule from .gitignore or {IGNORE_FILE}",
            project::FILE_NAME
        )));
    }
    let io = |e: std::io::Error| Failure::usage(format!("cannot write the bundle: {e}"));
    let gz = flate2::GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(Vec::new(), flate2::Compression::new(6));
    let mut tar = tar::Builder::new(gz);
    tar.mode(tar::HeaderMode::Deterministic);
    for entry in &tree.entries {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        match &entry.kind {
            Kind::File { .. } => {
                let bytes = std::fs::read(&entry.path).map_err(|e| {
                    Failure::usage(format!("cannot read {}: {e}", entry.path.display()))
                })?;
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(entry.mode);
                header.set_size(bytes.len() as u64);
                tar.append_data(&mut header, &entry.rel, &bytes[..])
                    .map_err(io)?;
            }
            Kind::Link { target } => {
                if !link_stays_inside(&entry.rel, target) {
                    return Err(rejected(
                        BundleRejection::OutsideLink,
                        format!(
                            "`{}` is a link to `{}`, outside the project. Replace it with a copy of the file, or list it in {IGNORE_FILE}.",
                            entry.rel,
                            target.display()
                        ),
                    ));
                }
                // A bundle is unpacked on Linux, whatever built it.
                let target = target
                    .to_str()
                    .map(|t| t.replace('\\', "/"))
                    .ok_or_else(|| {
                        Failure::usage(format!(
                            "the target of the link `{}` is not valid UTF-8",
                            entry.rel
                        ))
                    })?;
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                tar.append_link(&mut header, &entry.rel, target)
                    .map_err(io)?;
            }
        }
    }
    let mut gz = tar.into_inner().map_err(io)?;
    gz.flush().map_err(io)?;
    gz.finish().map_err(io)
}

/// A size for a person, in binary units with one decimal.
pub fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("openseat.toml"), "schema_version = 1\n").unwrap();
        fs::write(dir.path().join("app.py"), "print('hi')\n").unwrap();
        dir
    }

    fn names(tree: &Tree) -> Vec<&str> {
        tree.entries.iter().map(|e| e.rel.as_str()).collect()
    }

    #[test]
    fn names_of_secret_files_are_recognised_and_templates_are_not() {
        for name in [
            ".env",
            ".env.local",
            ".ENV.production",
            ".Renviron",
            ".netrc",
            "id_ed25519",
        ] {
            assert!(looks_secret(name), "{name}");
        }
        for name in [
            ".env.example",
            ".env.sample",
            "env.py",
            ".envrc.md",
            "id_rsa.pub",
            "app.env",
        ] {
            assert!(!looks_secret(name), "{name}");
        }
    }

    #[test]
    fn caches_environments_and_ignored_files_are_left_out() {
        let dir = project();
        let root = dir.path();
        for d in [
            ".git",
            ".venv/bin",
            "myenv",
            "renv/library/x",
            "pkg/__pycache__",
            "sub",
            "build",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join(".git/HEAD"), "ref").unwrap();
        fs::write(root.join(".venv/bin/python"), "x").unwrap();
        fs::write(root.join("myenv/pyvenv.cfg"), "home = /usr").unwrap();
        fs::write(root.join("myenv/lib.py"), "x").unwrap();
        fs::write(root.join("renv/library/x/DESCRIPTION"), "x").unwrap();
        fs::write(root.join("renv/activate.R"), "x").unwrap();
        fs::write(root.join("pkg/__pycache__/a.pyc"), "x").unwrap();
        fs::write(root.join("pkg/a.py"), "x").unwrap();
        fs::write(root.join("sub/.env"), "KEY=1").unwrap();
        fs::write(root.join(".env.example"), "KEY=").unwrap();
        fs::write(root.join("build/out.bin"), "x").unwrap();
        fs::write(root.join("notes.txt"), "x").unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::write(root.join(IGNORE_FILE), "notes.txt\n").unwrap();

        let tree = walk(root).unwrap();
        assert_eq!(
            names(&tree),
            [
                ".env.example",
                ".gitignore",
                ".openseatignore",
                "app.py",
                "openseat.toml",
                "pkg/a.py",
                "renv/activate.R",
            ]
        );
        assert_eq!(tree.secrets, ["sub/.env"]);
    }

    #[test]
    fn the_same_tree_gives_the_same_bytes_whatever_the_file_times() {
        let dir = project();
        let first = build(&walk(dir.path()).unwrap()).unwrap();
        // Rewriting a file changes its time and not its content.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.path().join("app.py"), "print('hi')\n").unwrap();
        let second = build(&walk(dir.path()).unwrap()).unwrap();
        assert_eq!(first, second);
        fs::write(dir.path().join("app.py"), "print('ho')\n").unwrap();
        assert_ne!(first, build(&walk(dir.path()).unwrap()).unwrap());
    }

    #[test]
    fn a_link_may_point_anywhere_inside_and_nowhere_outside() {
        assert!(link_stays_inside("a", Path::new("b")));
        assert!(link_stays_inside("d/a", Path::new("../b")));
        assert!(link_stays_inside("d/a", Path::new("./x/../../b")));
        assert!(!link_stays_inside("a", Path::new("../b")));
        assert!(!link_stays_inside("d/a", Path::new("../../b")));
        assert!(!link_stays_inside("d/a", Path::new("x/../../../b")));
        assert!(!link_stays_inside("a", Path::new("/etc/passwd")));
    }

    #[test]
    fn a_bundle_without_the_project_file_is_not_built() {
        let dir = project();
        fs::write(dir.path().join(IGNORE_FILE), "openseat.toml\n").unwrap();
        let Err(Failure::Usage(message)) = build(&walk(dir.path()).unwrap()) else {
            panic!("built without openseat.toml");
        };
        assert!(message.contains("ignore rule"), "{message}");
    }

    #[test]
    fn sizes_are_written_in_binary_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
    }
    #[test]
    fn a_bundle_over_the_server_s_limits_is_refused_before_it_is_sent() {
        let entry = |rel: &str| Entry {
            rel: rel.to_owned(),
            path: PathBuf::from(rel),
            kind: Kind::File { size: 1 },
            mode: 0o644,
        };
        let tree = Tree {
            entries: vec![entry("openseat.toml"), entry("main.py"), entry("uv.lock")],
            secrets: Vec::new(),
            too_large: Vec::new(),
        };
        let limits = Limits {
            bundle_bytes: 1000,
            bundle_files: 3,
        };
        check_limits(&tree, 1000, &limits).unwrap();
        let rejection = |failure: Failure| match failure {
            Failure::Api(body) => {
                assert_eq!(body.code, ErrorCode::DeployBundleRejected);
                (body.detail.clone().unwrap(), body.message.clone())
            }
            _ => panic!("not an API-shaped failure"),
        };
        let (detail, message) = rejection(check_limits(&tree, 1001, &limits).unwrap_err());
        assert_eq!(detail, "too_large");
        assert!(message.contains("limits.bundle_size"), "{message}");
        let fewer = Limits {
            bundle_files: 2,
            ..limits
        };
        let (detail, message) = rejection(check_limits(&tree, 10, &fewer).unwrap_err());
        assert_eq!(detail, "too_many_files");
        assert!(message.contains("3 files"), "{message}");
    }
}
