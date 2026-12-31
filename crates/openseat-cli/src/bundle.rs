//! The bundle: which files of a project directory go into it, and the
//! `tar.gz` archive itself. The same tree always gives the same bytes, so
//! that the server recognises a bundle it already has.

use crate::output::{Failure, Result};
use openseat_types::api::meta::Limits;
use openseat_types::error::{BundleRejection, Error, ErrorCode};
use openseat_types::plan::is_plain_relative;
use openseat_types::project::{self, ProjectFile};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

/// The name of the ignore file of a project, with the syntax of `.gitignore`.
pub const IGNORE_FILE: &str = ".openseatignore";

/// A file larger than this is left out, as stage 1 §14 says.
pub const MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Directories that are never part of a bundle, wherever they are.
const EXCLUDED_DIRS: &[&str] = &[".git", ".venv", "__pycache__", ".Rproj.user"];

/// Directories that are never part of a bundle, by their path from the root.
const EXCLUDED_PATHS: &[&str] = &["renv/library", "renv/staging"];

/// The manifest that makes a directory a Cargo project, its lockfile, and the
/// directory Cargo builds in.
const CARGO_MANIFEST: &str = "Cargo.toml";
const CARGO_LOCK: &str = "Cargo.lock";
const CARGO_TARGET: &str = "target";

/// The directories at the top of an Elixir project that are never sent: the
/// two that Mix fills, which the Hub makes itself and copies from no bundle
/// (elixir-apps §5), and what the editors' language server keeps.
const MIX_MADE: &[&str] = &["_build", "deps", ".elixir_ls"];

/// What Erlang leaves when it crashes, anywhere in an Elixir project. It
/// holds the memory of the program, secrets included, and is never sent.
const ERLANG_DUMP: &str = "erl_crash.dump";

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
    /// Files left out because they are larger than [`MAX_FILE_SIZE`]. The
    /// program the project names is never one.
    pub too_large: Vec<String>,
    /// Whether the project is a Rust project with a `Cargo.toml` and has a directory `target/` at the
    /// top, which is then left out, but for the program the project names.
    pub cargo_target: bool,
    /// What was left out because the space is an Elixir application, by its
    /// name: directories at the top with a `/`, and [`ERLANG_DUMP`].
    pub mix_made: Vec<String>,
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
/// files that are too large. This is for a project of any type, and for one
/// whose type is not known yet.
pub fn walk(root: &Path) -> Result<Tree> {
    walk_with(root, None)
}

/// Whether a space of this type is one of the Hub's own Rust types. Only for
/// these is `target/` left out, `[runtime] binary` a program and `Cargo.lock`
/// asked for: for any other type `binary` is a setting like another, and a
/// `Cargo.toml` says nothing about what the space needs.
pub fn is_rust_type(content_type: &str) -> bool {
    matches!(content_type, "rust" | "script-rust")
}

/// What the rules for a Rust project need to know of its file.
#[derive(Clone, Copy, Debug, Default)]
pub struct RustProject<'a> {
    /// The finished program it brings: `[runtime] binary`.
    pub binary: Option<&'a str>,
}

impl<'a> RustProject<'a> {
    /// `None` when the space's type is not one of [`is_rust_type`].
    pub fn of(file: &'a ProjectFile) -> Option<RustProject<'a>> {
        is_rust_type(&file.space.content_type).then(|| RustProject {
            binary: file.runtime.get("binary").map(String::as_str),
        })
    }
}

/// Whether a space of this type is an Elixir application. Only for these are
/// [`MIX_MADE`] and [`ERLANG_DUMP`] left out.
pub fn is_elixir_type(content_type: &str) -> bool {
    content_type == "elixir"
}

/// Lists the files for a deployment of the project `file` describes: as
/// [`walk`], with the rules of its type.
pub fn walk_project(root: &Path, file: &ProjectFile) -> Result<Tree> {
    if is_elixir_type(&file.space.content_type) {
        walk_leaving(root, None, MIX_MADE, Some(ERLANG_DUMP))
    } else {
        walk_with(root, RustProject::of(file))
    }
}

/// As [`walk`], with the rules for a Rust project when it is one: a top-level
/// `target/` beside a `Cargo.toml` is left out, and the one program the
/// project names is sent whatever its size and whatever an ignore rule says.
/// The server judges its size by `rust.binary_max_size`.
fn walk_with(root: &Path, rust: Option<RustProject<'_>>) -> Result<Tree> {
    walk_leaving(root, rust, &[], None)
}

/// As [`walk_with`], without the directories `made` at the top and without
/// files of the name `dump`.
fn walk_leaving(
    root: &Path,
    rust: Option<RustProject<'_>>,
    made: &'static [&'static str],
    dump: Option<&str>,
) -> Result<Tree> {
    let fail = |what: String| Failure::usage(format!("cannot read the project directory: {what}"));
    let root = root
        .canonicalize()
        .map_err(|e| fail(format!("{}: {e}", root.display())))?;
    let program = rust
        .and_then(|r| r.binary)
        .map(|rel| named_program(&root, rel))
        .transpose()?;
    let is_cargo = rust.is_some() && root.join(CARGO_MANIFEST).is_file();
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
            // Also when it is a link to a directory on another disk.
            let is_made = |name: &std::ffi::OsStr| {
                (is_cargo && name == CARGO_TARGET) || made.iter().any(|m| name == *m)
            };
            if entry.depth() == 1 && is_made(entry.file_name()) && entry.path().is_dir() {
                return false;
            }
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

    let mut tree = Tree {
        cargo_target: is_cargo && root.join(CARGO_TARGET).is_dir(),
        mix_made: made
            .iter()
            .filter(|name| root.join(name).is_dir())
            .map(|name| format!("{name}/"))
            .collect(),
        ..Tree::default()
    };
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
        if let Some(dump) = dump.filter(|dump| name == *dump) {
            if !tree.mix_made.iter().any(|made| made == dump) {
                tree.mix_made.push(dump.to_owned());
            }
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
    if let Some(program) = program {
        // The walk may have met it, and sent it or left it out.
        tree.too_large.retain(|rel| *rel != program.rel);
        let name = program.rel.rsplit('/').next().unwrap_or(&program.rel);
        if looks_secret(name) {
            if !tree.secrets.contains(&program.rel) {
                tree.secrets.push(program.rel);
            }
        } else if !tree.has(&program.rel) {
            tree.entries.push(program);
        }
    }
    tree.entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    tree.secrets.sort();
    tree.too_large.sort();
    Ok(tree)
}

/// The file `[runtime] binary` names: a regular file inside the project,
/// reached through no link, because the server follows none either.
fn named_program(root: &Path, rel: &str) -> Result<Entry> {
    let refused = |why: String| {
        Failure::usage(format!(
            "the program `{}`, which `[runtime] binary` of {} names, cannot be sent: {why}",
            rel.escape_debug(),
            project::FILE_NAME
        ))
    };
    // On Windows a part such as `D:` names a drive: joined to a directory, it
    // replaces it.
    let one_name = |part: &str| {
        let mut components = Path::new(part).components();
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
    };
    if !is_plain_relative(rel) || !rel.split('/').all(one_name) {
        return Err(refused(
            "it is not a plain path relative to the project directory, such as `dist/hello`".into(),
        ));
    }
    let mut path = root.to_owned();
    let mut meta = None;
    for part in rel.split('/') {
        path.push(part);
        let found = std::fs::symlink_metadata(&path).map_err(|e| match e.kind() {
            ErrorKind::NotFound => {
                refused("there is no such file; build it first, or correct the path".into())
            }
            // A part before the last is a file.
            ErrorKind::NotADirectory => refused("it is not a regular file".into()),
            _ => refused(e.to_string()),
        })?;
        if found.is_symlink() {
            let link = rel_text(root, &path).unwrap_or_default();
            // A `target/` on another disk is the usual case.
            let instead = if link == rel {
                "name the file itself"
            } else {
                "copy the program into the project, for example to `dist/`, and name the copy"
            };
            return Err(refused(format!(
                "`{link}` is a link, and links are not followed; {instead}"
            )));
        }
        let here = rel_text(root, &path).unwrap_or_default();
        // In any case: some file systems find `.git` as `.GIT` too.
        if EXCLUDED_DIRS.iter().any(|d| part.eq_ignore_ascii_case(d))
            || EXCLUDED_PATHS.iter().any(|p| here.eq_ignore_ascii_case(p))
            || is_virtualenv(&path)
        {
            return Err(refused(format!(
                "`{here}` is never sent; copy the program to another directory, such as `dist/`, and name the copy"
            )));
        }
        meta = Some(found);
    }
    match meta {
        Some(meta) if meta.is_file() => Ok(Entry {
            rel: rel.to_owned(),
            path,
            kind: Kind::File { size: meta.len() },
            mode: file_mode(&meta),
        }),
        _ => Err(refused("it is not a regular file".into())),
    }
}

/// What to tell the publisher of a Rust project before anything is sent: a
/// build needs `Cargo.lock` at the top of the bundle. A project that brings a
/// finished program is not built; the caller does not ask for one.
pub fn cargo_lock_warning(root: &Path, tree: &Tree) -> Option<String> {
    if !root.join(CARGO_MANIFEST).is_file() || tree.has(CARGO_LOCK) {
        return None;
    }
    Some(if root.join(CARGO_LOCK).is_file() {
        format!(
            "{CARGO_LOCK} is left out by an ignore rule, and a Rust project is not built without it; remove the rule from .gitignore or {IGNORE_FILE}"
        )
    } else {
        format!(
            "there is no {CARGO_LOCK} beside {CARGO_MANIFEST}, and a Rust project is not built without it; run `cargo generate-lockfile`"
        )
    })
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

    /// What the Hub advises when a Rust or an Elixir build meets a link.
    #[cfg(unix)]
    #[test]
    fn a_link_that_the_ignore_file_names_is_left_out() {
        let dir = project();
        let root = dir.path();
        std::os::unix::fs::symlink("app.py", root.join("alias.py")).unwrap();
        let has = |tree: &Tree| names(tree).contains(&"alias.py");
        assert!(has(&walk(root).unwrap()));
        fs::write(root.join(IGNORE_FILE), "alias.py\n").unwrap();
        assert!(!has(&walk(root).unwrap()));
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
            cargo_target: false,
            mix_made: Vec::new(),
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

    /// A sparse file of `len` bytes, which takes no space on the disk.
    #[cfg(unix)]
    fn sparse(path: &Path, len: u64) {
        fs::File::create(path).unwrap().set_len(len).unwrap();
    }

    const RUST: Option<RustProject<'_>> = Some(RustProject { binary: None });

    fn brings(binary: &str) -> Option<RustProject<'_>> {
        Some(RustProject {
            binary: Some(binary),
        })
    }

    fn usage(result: Result<Tree>) -> String {
        match result {
            Err(Failure::Usage(message)) => message,
            Err(_) => panic!("another failure"),
            Ok(tree) => panic!("accepted: {:?}", names(&tree)),
        }
    }

    #[test]
    fn a_top_level_target_is_left_out_of_a_cargo_project_only() {
        let dir = project();
        let root = dir.path();
        fs::create_dir_all(root.join("target/release")).unwrap();
        fs::create_dir_all(root.join("web/target")).unwrap();
        fs::write(root.join("target/release/hello"), "x").unwrap();
        fs::write(root.join("web/target/x"), "x").unwrap();

        let without = ["app.py", "openseat.toml", "target/release/hello"];
        let tree = walk_with(root, RUST).unwrap();
        assert_eq!(names(&tree), [&without[..], &["web/target/x"]].concat());
        assert!(!tree.cargo_target);

        // A manifest further down makes no Cargo project of the root, and
        // neither does a directory of that name.
        fs::write(root.join("web/Cargo.toml"), "").unwrap();
        fs::create_dir(root.join("Cargo.toml")).unwrap();
        let tree = walk_with(root, RUST).unwrap();
        assert!(tree.has("target/release/hello") && tree.has("web/target/x"));
        assert!(!tree.cargo_target);
        fs::remove_dir(root.join("Cargo.toml")).unwrap();
        fs::remove_file(root.join("web/Cargo.toml")).unwrap();

        fs::write(root.join("Cargo.toml"), "").unwrap();
        let tree = walk_with(root, RUST).unwrap();
        assert_eq!(
            names(&tree),
            ["Cargo.toml", "app.py", "openseat.toml", "web/target/x"]
        );
        assert!(tree.cargo_target);
        // For a project of another type the ordinary rules hold.
        let tree = walk(root).unwrap();
        assert!(tree.has("target/release/hello") && !tree.cargo_target);

        // A file called `target` is not Cargo's directory.
        fs::remove_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target"), "x").unwrap();
        let tree = walk_with(root, RUST).unwrap();
        assert!(tree.has("target") && !tree.cargo_target);
    }

    /// Some keep Cargo's directory on another disk, behind a link.
    #[cfg(unix)]
    #[test]
    fn a_target_that_is_a_link_to_a_directory_is_left_out_too() {
        let dir = project();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("target")).unwrap();
        assert!(walk_with(dir.path(), RUST).unwrap().has("target"));
        fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        let tree = walk_with(dir.path(), RUST).unwrap();
        assert!(!tree.has("target") && tree.cargo_target);
    }

    #[cfg(unix)]
    #[test]
    fn the_named_program_is_sent_and_the_rest_of_target_is_not() {
        use std::os::unix::fs::PermissionsExt;
        const MIB: u64 = 1024 * 1024;
        let dir = project();
        let root = dir.path();
        fs::create_dir_all(root.join("target/release/deps")).unwrap();
        fs::write(root.join("Cargo.toml"), "").unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::write(root.join("target/release/hello.d"), "x").unwrap();
        fs::write(root.join("target/release/deps/hello-1"), "x").unwrap();
        let program = root.join("target/release/hello");
        sparse(&program, 120 * MIB);
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        sparse(&root.join("data.bin"), 101 * MIB);

        let sent = [
            ".gitignore",
            "Cargo.toml",
            "app.py",
            "openseat.toml",
            "target/release/hello",
        ];
        let named = brings("target/release/hello");
        let tree = walk_with(root, named).unwrap();
        assert_eq!(names(&tree), sent);
        let entry = tree.entries.last().unwrap();
        assert_eq!(entry.kind, Kind::File { size: 120 * MIB });
        assert_eq!(entry.mode, 0o755);
        assert_eq!(tree.too_large, ["data.bin"]);
        assert!(tree.cargo_target);

        // Without a manifest and without a rule the walk meets the file
        // itself: it is sent once, and is not said to be left out.
        fs::remove_file(root.join("Cargo.toml")).unwrap();
        fs::remove_file(root.join(".gitignore")).unwrap();
        let tree = walk_with(root, named).unwrap();
        assert_eq!(names(&tree).iter().filter(|n| **n == sent[4]).count(), 1);
        assert_eq!(tree.too_large, ["data.bin"]);
        sparse(&program, 1);
        let tree = walk_with(root, named).unwrap();
        assert_eq!(names(&tree).iter().filter(|n| **n == sent[4]).count(), 1);
        assert!(tree.entries.is_sorted_by(|a, b| a.rel < b.rel));
        // Nothing names it: the rule for large files holds.
        sparse(&program, 120 * MIB);
        assert_eq!(
            walk(root).unwrap().too_large,
            ["data.bin", "target/release/hello"]
        );
    }

    #[test]
    fn a_named_program_whose_name_looks_secret_is_left_out_and_said_once() {
        let dir = project();
        fs::create_dir(dir.path().join("dist")).unwrap();
        fs::write(dir.path().join("dist/id_rsa"), "x").unwrap();
        for rule in ["", "dist/\n"] {
            fs::write(dir.path().join(".gitignore"), rule).unwrap();
            let tree = walk_with(dir.path(), brings("dist/id_rsa")).unwrap();
            assert!(!tree.has("dist/id_rsa"));
            assert_eq!(tree.secrets, ["dist/id_rsa"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_named_program_that_is_not_there_or_is_a_link_stops_the_deploy() {
        use std::os::unix::fs::symlink;
        let dir = project();
        let root = dir.path();
        fs::create_dir(root.join("dist")).unwrap();
        fs::write(root.join("dist/hello"), "x").unwrap();
        symlink("hello", root.join("dist/alias")).unwrap();
        symlink("dist", root.join("out")).unwrap();
        walk_with(root, brings("dist/hello")).unwrap();
        for (path, why) in [
            ("dist/other", "there is no such file"),
            ("other/hello", "there is no such file"),
            ("app.py/hello", "is not a regular file"),
            ("dist", "is not a regular file"),
            ("dist/alias", "name the file itself"),
            (
                "out/hello",
                "`out` is a link, and links are not followed; copy the program into the project",
            ),
            ("", "is not a plain path"),
            ("../dist/hello", "is not a plain path"),
            ("dist/../dist/hello", "is not a plain path"),
            ("./dist/hello", "is not a plain path"),
            ("dist/", "is not a plain path"),
            ("/bin/true", "is not a plain path"),
            ("dist/\u{1b}[31m", "is not a plain path"),
        ] {
            let message = usage(walk_with(root, brings(path)));
            assert!(message.contains(why), "{path}: {message}");
            let shown = path.escape_debug();
            assert!(message.contains(&format!("`{shown}`")), "{path}: {message}");
            assert!(message.contains("[runtime] binary"), "{path}: {message}");
            assert!(!message.contains('\u{1b}'), "{path}: {message}");
        }
    }

    /// `D:/x` replaces the project directory when it is joined to it. Only
    /// Windows reads it so: elsewhere `D:` is a directory like another.
    #[cfg(windows)]
    #[test]
    fn a_named_program_on_another_drive_is_refused() {
        let dir = project();
        for path in ["D:/x", "D:x", "dist/D:/x"] {
            let message = usage(walk_with(dir.path(), brings(path)));
            assert!(message.contains("is not a plain path"), "{message}");
        }
    }

    #[test]
    fn a_named_program_in_a_directory_that_is_never_sent_is_refused() {
        let dir = project();
        let root = dir.path();
        for path in [
            ".git/config",
            ".GIT/config",
            "sub/.git/config",
            ".venv/bin/hello",
            "renv/library/hello",
            "myenv/bin/hello",
        ] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "x").unwrap();
        }
        fs::write(root.join("myenv/pyvenv.cfg"), "home = /usr").unwrap();
        for (path, never) in [
            (".git/config", ".git"),
            (".GIT/config", ".GIT"),
            ("sub/.git/config", "sub/.git"),
            (".venv/bin/hello", ".venv"),
            ("renv/library/hello", "renv/library"),
            ("myenv/bin/hello", "myenv"),
        ] {
            let message = usage(walk_with(root, brings(path)));
            assert!(message.contains(&format!("`{path}`")), "{message}");
            assert!(message.contains("[runtime] binary"), "{message}");
            assert!(
                message.contains(&format!("`{never}` is never sent")),
                "{message}"
            );
        }
        // Names that only resemble them are sent.
        for path in ["my.git/hello", "x/renv/library/hello"] {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "x").unwrap();
            assert!(walk_with(root, brings(path)).unwrap().has(path));
        }
    }

    #[test]
    fn a_missing_or_ignored_cargo_lock_is_said() {
        let dir = project();
        let root = dir.path();
        let said = || cargo_lock_warning(root, &walk_with(root, RUST).unwrap());
        // Not a Cargo project.
        assert_eq!(said(), None);
        fs::write(root.join("Cargo.toml"), "").unwrap();
        let missing = said().unwrap();
        assert!(missing.contains("`cargo generate-lockfile`"), "{missing}");
        fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        assert_eq!(said(), None);
        for file in [".gitignore", IGNORE_FILE] {
            fs::write(root.join(file), "Cargo.lock\n").unwrap();
            let ignored = said().unwrap();
            assert!(ignored.contains("ignore rule"), "{ignored}");
            assert!(!ignored.contains("generate-lockfile"), "{ignored}");
            fs::remove_file(root.join(file)).unwrap();
        }
    }

    /// The server recognises a bundle by its content, so a change of the
    /// rules for Rust must not change what another project sends. The values
    /// are those from before these rules. They are the end of the gzip file,
    /// the CRC-32 and the length of the tar archive: the packed bytes also
    /// depend on which deflate library the build chose.
    #[cfg(unix)]
    #[test]
    fn the_bundle_of_a_python_project_has_the_same_bytes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = project();
        let root = dir.path();
        fs::create_dir_all(root.join("target/release")).unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("target/release/data"), "data\n").unwrap();
        fs::write(root.join("pkg/__init__.py"), "").unwrap();
        fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("app.py", root.join("alias.py")).unwrap();
        let bytes = build(&walk(root).unwrap()).unwrap();
        assert_eq!(bytes[..10], [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255]);
        let end = bytes[bytes.len() - 8..].iter().map(|b| format!("{b:02x}"));
        assert_eq!(end.collect::<String>(), "cf857a10001c0000");
    }
}
