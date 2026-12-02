//! The operator's directory of content types: reading its `*.star` files
//! and handing their text to the content-type engine, which itself reads
//! no files.
//!
//! A definition decides what command a space of its type runs. The
//! directory is therefore read only if nobody but root and the Hub's own
//! user can change what is in it: the directory, each directory above it
//! up to `/`, and each file must belong to root or to the Hub's user and
//! be writable by nobody else. A directory that others may write, such
//! as `/tmp`, cannot be on the way, and neither can a link.
//!
//! The Hub's user is trusted here beside root because a process of that
//! user can already do everything the Hub can: it reads the Hub's keys
//! and its database and speaks to the helper. Requiring root alone would
//! protect nothing more.
//!
//! The directory is opened once. Its entries and its files are read
//! through that one descriptor, so that what was examined is what is
//! read, also if the path is changed meanwhile.

use crate::eval_child::{Checker, NewFile};
use crate::state::App;
use openseat_content::{FileOutcome, FileResult, MAX_OPERATOR_DEFINITIONS, OperatorFile, Registry};
use openseat_store::model::SpaceKind;
use openseat_store::repo::SpaceRepo;
use openseat_types::api::content_types::{
    MAX_DEFINITION_BYTES, ReloadFile, ReloadOutcome, ReloadResponse,
};
use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;
use std::collections::BTreeMap;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

/// The ending of a definition's file name.
pub const SUFFIX: &str = ".star";

/// The longest file name of a definition.
const MAX_NAME: usize = 100;

/// The most entries of the directory that are looked at. A directory
/// with more is not read: it is not a directory of definitions.
const MAX_ENTRIES: usize = 2000;

/// Whether a file of `owner` with `mode` may hold a definition of a Hub
/// that runs as `hub`: it belongs to root or to the Hub's user, and only
/// its owner can write it.
fn trusted(owner: u32, mode: u32, hub: u32) -> Result<(), String> {
    if owner != 0 && owner != hub {
        return Err(format!(
            "it belongs to another user (uid {owner}), who can change it; make root its owner \
             with `chown root`"
        ));
    }
    if mode & 0o022 != 0 {
        return Err(
            "it can be written by other users of the host; run `chmod go-w` on it".to_owned(),
        );
    }
    Ok(())
}

/// Whether `name` can be the name of a definition's file: letters,
/// digits, `.`, `_` and `-`, starting with a letter or a digit.
pub fn plain_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Reads the file `name` of the open directory.
fn read_one(dir: &OwnedFd, name: &str, hub: u32) -> Result<String, String> {
    let cannot = |e: &dyn std::fmt::Display| format!("it cannot be read ({e})");
    // Not through a link, and without waiting for whoever would write to
    // a pipe of this name.
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(dir, name, flags, Mode::empty()) {
        Ok(file) => file,
        Err(Errno::LOOP | Errno::MLINK) => {
            return Err(
                "it is not a regular file; a link is not followed, so copy the file here"
                    .to_owned(),
            );
        }
        Err(e) => return Err(cannot(&e)),
    };
    let stat = rustix::fs::fstat(&file).map_err(|e| cannot(&e))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("it is not a regular file".to_owned());
    }
    trusted(stat.st_uid, stat.st_mode, hub)?;
    let too_large = || {
        format!(
            "it is larger than {} KiB, the most a definition may have",
            MAX_DEFINITION_BYTES / 1024
        )
    };
    if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > MAX_DEFINITION_BYTES as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    std::fs::File::from(file)
        .take(MAX_DEFINITION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| cannot(&e))?;
    if bytes.len() > MAX_DEFINITION_BYTES {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|_| "it is not UTF-8 text".to_owned())
}

/// Opens `dir` from `/`, one name at a time and through no link, and
/// examines each directory on the way. `None` for a path that does not
/// exist.
fn open_trusted(dir: &Path, hub: u32) -> Result<Option<OwnedFd>, String> {
    let shown = dir.display();
    let cannot = |e: &dyn std::fmt::Display| {
        format!("the directory of content types {shown} cannot be read ({e})")
    };
    let mut names = Vec::new();
    for component in dir.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => names.push(name),
            _ => {
                return Err(format!(
                    "`content_types.dir` is {shown}; it must be an absolute path without `.` \
                     or `..`"
                ));
            }
        }
    }
    if !dir.is_absolute() || names.is_empty() {
        return Err(format!(
            "`content_types.dir` is {shown}; it must be an absolute path of a directory below `/`"
        ));
    }
    let on_the_way = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut at = rustix::fs::open("/", on_the_way, Mode::empty()).map_err(|e| cannot(&e))?;
    let mut so_far = std::path::PathBuf::from("/");
    let last = names.len() - 1;
    for (n, name) in names.into_iter().enumerate() {
        let stat = rustix::fs::fstat(&at).map_err(|e| cannot(&e))?;
        trusted(stat.st_uid, stat.st_mode, hub).map_err(|why| {
            format!(
                "the directory of content types {shown} is not used, because of the directory \
                 {} above it: {why}. Whoever can write there can replace the definitions",
                so_far.display()
            )
        })?;
        so_far.push(name);
        let flags = if n == last {
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
        } else {
            on_the_way
        };
        at = match rustix::fs::openat(&at, name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                let what = if n == last {
                    format!("`content_types.dir` names {shown}, which")
                } else {
                    format!(
                        "{}, on the way to the directory of content types {shown},",
                        so_far.display()
                    )
                };
                return Err(format!(
                    "{what} is not a directory. A link is not followed: name the directory \
                     itself in `content_types.dir`"
                ));
            }
            Err(e) => return Err(cannot(&e)),
        };
    }
    let stat = rustix::fs::fstat(&at).map_err(|e| cannot(&e))?;
    trusted(stat.st_uid, stat.st_mode, hub)
        .map_err(|why| format!("the directory of content types {shown} is not used: {why}"))?;
    Ok(Some(at))
}

/// Reads the definitions of `dir`, by file name, for a Hub that runs as
/// the user of this process.
///
/// A directory that does not exist holds no definitions. An error is
/// about the directory as a whole; nothing of it is used then. What is
/// wrong with one file is reported with that file.
pub fn read(dir: &Path) -> Result<Vec<OperatorFile>, String> {
    read_as(dir, rustix::process::geteuid().as_raw())
}

/// `read` for a Hub that runs as the user `hub`.
pub fn read_as(dir: &Path, hub: u32) -> Result<Vec<OperatorFile>, String> {
    let shown = dir.display();
    let Some(opened) = open_trusted(dir, hub)? else {
        return Ok(Vec::new());
    };
    let cannot = |e: &dyn std::fmt::Display| {
        format!("the directory of content types {shown} cannot be read ({e})")
    };
    let entries = rustix::fs::Dir::read_from(&opened).map_err(|e| cannot(&e))?;
    // The names first, and nothing of the files yet.
    let mut names = Vec::new();
    for (n, entry) in entries.enumerate() {
        if n >= MAX_ENTRIES + 2 {
            return Err(format!(
                "the directory of content types {shown} holds more than {MAX_ENTRIES} entries; \
                 it must hold the definitions and little else"
            ));
        }
        let entry = entry.map_err(|e| cannot(&e))?;
        let Ok(name) = entry.file_name().to_str() else {
            // Not text: it cannot end in `.star` as a definition does.
            continue;
        };
        // Hidden files and other files are not definitions: an editor's
        // copies, a README.
        if name.starts_with('.') || !name.ends_with(SUFFIX) {
            continue;
        }
        names.push(name.to_owned());
    }
    names.sort();
    let mut files = Vec::new();
    for (n, name) in names.into_iter().enumerate() {
        if !plain_name(&name) {
            files.push(OperatorFile::unreadable(
                name.escape_default().to_string(),
                format!(
                    "its name must be made of letters, digits, `.`, `_` and `-`, start with a \
                     letter or a digit and have at most {MAX_NAME} characters"
                ),
            ));
            continue;
        }
        // Beyond the limit a file is reported and not read.
        if n >= MAX_OPERATOR_DEFINITIONS {
            files.push(OperatorFile::unreadable(
                name,
                format!(
                    "the directory holds more than {MAX_OPERATOR_DEFINITIONS} definitions; this \
                     one is beyond the limit"
                ),
            ));
            continue;
        }
        files.push(match read_one(&opened, &name, hub) {
            Ok(text) => OperatorFile::new(name, text),
            Err(why) => OperatorFile::unreadable(name, why),
        });
    }
    files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(files)
}

/// Tries the texts that are new to `registry` in another process, all
/// in one unless that one ends without a result, and hands on only the texts that loaded there. A text that did not is
/// handed on as a file with the reason, which the registry then skips,
/// keeping the definition it had from that file.
///
/// The Hub's own process must not be the first to evaluate a text: one
/// expression can use up the stack or the memory of the process that
/// evaluates it.
pub async fn vet(
    checker: &Checker,
    registry: &Registry,
    files: Vec<OperatorFile>,
) -> Vec<OperatorFile> {
    // The texts that are new, with their places in `files`.
    let mut places = Vec::new();
    let mut new = Vec::new();
    for (place, file) in files.iter().enumerate() {
        if let Ok(text) = &file.text
            && !registry.is_loaded(&file.file_name, text)
        {
            places.push(place);
            new.push(NewFile {
                file_name: file.file_name.clone(),
                source: text.clone(),
            });
        }
    }
    let answers = checker.vet_many(&new, registry.limits()).await;
    let mut vetted: Vec<Option<OperatorFile>> = files.into_iter().map(Some).collect();
    for (place, answer) in places.into_iter().zip(answers) {
        if let Err((why, line)) = answer
            && let Some(file) = vetted[place].take()
        {
            vetted[place] = Some(OperatorFile::refused(file.file_name, why, line));
        }
    }
    vetted.into_iter().flatten().collect()
}

/// One file's result as the API gives it.
pub fn file_out(result: FileResult) -> ReloadFile {
    ReloadFile {
        file: result.file_name,
        result: match result.outcome {
            FileOutcome::Loaded => ReloadOutcome::Loaded,
            FileOutcome::Unchanged => ReloadOutcome::Unchanged,
            FileOutcome::Skipped => ReloadOutcome::Skipped,
            FileOutcome::Removed => ReloadOutcome::Removed,
        },
        error: result.error,
        line: result.line,
        content_type: result.content_type,
        notices: result
            .unstable
            .into_iter()
            .map(|part| {
                format!(
                    "uses `{part}`, an unstable part of the content-type interface that may \
                     change in a later release"
                )
            })
            .collect(),
    }
}

/// The kind the spaces of each content type have: a type's kind cannot
/// change while spaces use it.
pub async fn space_kinds(app: &App) -> Result<BTreeMap<String, String>, String> {
    let spaces = app
        .store
        .list_spaces()
        .await
        .map_err(|e| format!("the spaces cannot be read from the database: {e}"))?;
    Ok(spaces
        .into_iter()
        .map(|space| {
            let kind = match space.kind {
                SpaceKind::Job => "job",
                SpaceKind::Service => "service",
            };
            (space.content_type, kind.to_owned())
        })
        .collect())
}

/// Reads the directory and replaces the operator's definitions with what
/// it holds. Used at start and for a reload.
///
/// On an error about the directory as a whole, the definitions in use
/// stay as they are.
pub async fn load(app: &App) -> Result<ReloadResponse, String> {
    // One at a time, from reading the directory to installing the set:
    // of two reloads the later one must not install what the earlier
    // one read.
    let _one_at_a_time = app.checker.loading().lock().await;
    let dir = app.config.content_types.dir.clone();
    let files = tokio::task::spawn_blocking(move || read(&dir))
        .await
        .map_err(|e| format!("reading the content types failed: {e}"))??;
    let files = vet(&app.checker, &app.registry, files).await;
    // The kinds of the spaces as they are now, after the files were read.
    // A space made from here on is held to its kind when it is planned.
    let kinds = space_kinds(app).await?;
    let registry = std::sync::Arc::clone(&app.registry);
    // Definitions are evaluated off the request threads: an evaluation
    // may take its whole time limit.
    let results = tokio::task::spawn_blocking(move || registry.replace(&files, &kinds))
        .await
        .map_err(|e| format!("loading the content types failed: {e}"))?;
    for result in &results {
        match (&result.outcome, &result.error) {
            (FileOutcome::Skipped, Some(error)) => tracing::warn!(
                file = %result.file_name,
                line = result.line,
                kept = result.content_type.as_deref().unwrap_or(""),
                "the content type definition `{}` is skipped: {error}",
                result.file_name
            ),
            (FileOutcome::Loaded, _) => {
                tracing::info!(
                    file = %result.file_name,
                    "content type `{}` loaded from `{}`",
                    result.content_type.as_deref().unwrap_or(""),
                    result.file_name
                );
                for part in &result.unstable {
                    tracing::warn!(
                        file = %result.file_name,
                        "the content type definition `{}` uses `{part}`, an unstable part of \
                         the content-type interface that may change in a later release",
                        result.file_name
                    );
                }
            }
            (FileOutcome::Removed, _) => tracing::warn!(
                file = %result.file_name,
                "the content type `{}` is gone: its definition `{}` was removed. Spaces of the \
                 type keep running and cannot be deployed again until it is back",
                result.content_type.as_deref().unwrap_or(""),
                result.file_name
            ),
            _ => {}
        }
    }
    Ok(ReloadResponse {
        items: results.into_iter().map(file_out).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const VALID: &str = "content_type()\n";

    /// A directory this test's user is trusted for: beside the test
    /// program, where no directory on the way is open to others as
    /// `/tmp` is.
    fn dir() -> tempfile::TempDir {
        let beside = std::env::current_exe().unwrap();
        let dir = tempfile::Builder::new()
            .prefix("types")
            .tempdir_in(beside.parent().unwrap())
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    fn write(dir: &Path, name: &str, text: &[u8], mode: u32) {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    #[test]
    fn a_directory_that_does_not_exist_holds_no_definitions() {
        let dir = dir();
        assert_eq!(read(&dir.path().join("absent")).unwrap(), []);
    }

    #[test]
    fn only_star_files_are_read_and_they_come_sorted_by_name() {
        let dir = dir();
        write(dir.path(), "b.star", b"b", 0o644);
        write(dir.path(), "a.star", b"a", 0o600);
        write(dir.path(), "README.md", b"notes", 0o644);
        write(dir.path(), ".hidden.star", b"swap", 0o644);
        write(dir.path(), "flask.star.bak", b"old", 0o644);
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let files = read(dir.path()).unwrap();
        assert_eq!(
            files,
            [
                OperatorFile::new("a.star", "a"),
                OperatorFile::new("b.star", "b")
            ]
        );
    }

    #[test]
    fn a_file_that_others_can_write_is_not_read() {
        let dir = dir();
        for (name, mode) in [("group.star", 0o664), ("world.star", 0o646)] {
            write(dir.path(), name, VALID.as_bytes(), mode);
        }
        write(dir.path(), "fine.star", VALID.as_bytes(), 0o644);
        let files = read(dir.path()).unwrap();
        assert_eq!(files.len(), 3);
        for file in &files {
            match file.file_name.as_str() {
                "fine.star" => assert_eq!(file.text.as_deref(), Ok(VALID)),
                _ => {
                    let why = file.text.as_ref().unwrap_err();
                    assert!(why.contains("chmod go-w"), "{why}");
                }
            }
        }
    }

    #[test]
    fn a_directory_that_others_can_write_is_not_used_at_all() {
        let dir = dir();
        write(dir.path(), "fine.star", VALID.as_bytes(), 0o644);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let why = read(dir.path()).unwrap_err();
        assert!(why.contains("is not used"), "{why}");
        assert!(why.contains("chmod go-w"), "{why}");
    }

    #[test]
    fn a_file_or_a_directory_of_another_user_is_not_trusted() {
        // Root and the Hub's own user may hold definitions; nobody else.
        assert!(trusted(0, 0o644, 998).is_ok());
        assert!(trusted(998, 0o600, 998).is_ok());
        assert!(trusted(0, 0o755, 0).is_ok());
        let why = trusted(1000, 0o644, 998).unwrap_err();
        assert!(why.contains("uid 1000"), "{why}");
        assert!(trusted(998, 0o644, 0).is_err());
        assert!(trusted(0, 0o664, 998).is_err());
        assert!(trusted(0, 0o646, 998).is_err());
        // The files here are this user's: read as another Hub user, none
        // is trusted, and the directory is refused first.
        let dir = dir();
        write(dir.path(), "a.star", VALID.as_bytes(), 0o644);
        if me() != 0 {
            assert!(read_as(dir.path(), me() + 1).is_err());
        }
        assert!(read(dir.path()).unwrap()[0].text.is_ok());
    }

    #[test]
    fn a_directory_above_that_others_can_write_makes_the_directory_unused() {
        for mode in [0o777, 0o1777, 0o775] {
            let outer = dir();
            let types = outer.path().join("types");
            std::fs::create_dir(&types).unwrap();
            std::fs::set_permissions(&types, std::fs::Permissions::from_mode(0o755)).unwrap();
            write(&types, "a.star", VALID.as_bytes(), 0o644);
            assert_eq!(read(&types).unwrap().len(), 1);
            // Whoever can write the directory above can put another
            // directory in the place of this one.
            std::fs::set_permissions(outer.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            let why = read(&types).unwrap_err();
            assert!(why.contains("above it"), "{why}");
            assert!(why.contains(&outer.path().display().to_string()), "{why}");
            // And so for a directory that is not there yet.
            assert!(read(&outer.path().join("later")).is_err());
        }
        // The system's temporary directory is such a directory.
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let why = read(tmp.path()).unwrap_err();
        assert!(why.contains("the directory /tmp above it"), "{why}");
    }

    #[test]
    fn a_link_on_the_way_to_the_directory_or_in_its_place_is_not_followed() {
        let outer = dir();
        let real = outer.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(real.join("types")).unwrap();
        std::fs::set_permissions(real.join("types"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        write(&real.join("types"), "a.star", VALID.as_bytes(), 0o644);
        assert_eq!(read(&real.join("types")).unwrap().len(), 1);
        std::os::unix::fs::symlink(&real, outer.path().join("link")).unwrap();
        let why = read(&outer.path().join("link/types")).unwrap_err();
        assert!(why.contains("A link is not followed"), "{why}");
        std::os::unix::fs::symlink(real.join("types"), outer.path().join("types")).unwrap();
        let why = read(&outer.path().join("types")).unwrap_err();
        assert!(why.contains("A link is not followed"), "{why}");
        // A path that goes up is not taken either.
        assert!(read(&real.join("types/../types")).is_err());
    }

    #[test]
    fn files_beyond_the_limit_are_reported_and_not_read_and_a_pipe_does_not_hold_the_hub() {
        let dir = dir();
        for n in 0..MAX_OPERATOR_DEFINITIONS + 3 {
            // The last ones by name are not text; were they read, they
            // would be reported for that.
            let text: &[u8] = if n >= MAX_OPERATOR_DEFINITIONS {
                &[0xff, 0xfe]
            } else {
                VALID.as_bytes()
            };
            write(dir.path(), &format!("t{n:04}.star"), text, 0o644);
        }
        let files = read(dir.path()).unwrap();
        assert_eq!(files.len(), MAX_OPERATOR_DEFINITIONS + 3);
        assert!(
            files[..MAX_OPERATOR_DEFINITIONS]
                .iter()
                .all(|f| f.text.is_ok())
        );
        for file in &files[MAX_OPERATOR_DEFINITIONS..] {
            let why = file.text.as_ref().unwrap_err();
            assert!(why.contains("beyond the limit"), "{why}");
        }

        // A pipe with the name of a definition: opening it must not wait
        // for a writer.
        let dir = self::dir();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.path().join("pipe.star"),
            FileType::Fifo,
            Mode::from_raw_mode(0o644),
            0,
        )
        .unwrap();
        let files = read(dir.path()).unwrap();
        let why = files[0].text.as_ref().unwrap_err();
        assert!(why.contains("not a regular file"), "{why}");
    }

    #[test]
    fn a_link_is_not_followed() {
        let dir = dir();
        let outside = self::dir();
        write(outside.path(), "real.star", VALID.as_bytes(), 0o644);
        std::os::unix::fs::symlink(outside.path().join("real.star"), dir.path().join("l.star"))
            .unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("p.star")).unwrap();
        let files = read(dir.path()).unwrap();
        assert_eq!(files.len(), 2);
        for file in files {
            let why = file.text.unwrap_err();
            assert!(why.contains("not a regular file"), "{why}");
        }
    }

    #[test]
    fn a_file_that_is_too_large_or_not_text_or_badly_named_is_reported() {
        let dir = dir();
        write(
            dir.path(),
            "big.star",
            &vec![b'#'; MAX_DEFINITION_BYTES + 1],
            0o644,
        );
        write(
            dir.path(),
            "edge.star",
            &vec![b'#'; MAX_DEFINITION_BYTES],
            0o644,
        );
        write(dir.path(), "binary.star", &[0xff, 0xfe, 0x00], 0o644);
        write(dir.path(), "my type.star", VALID.as_bytes(), 0o644);
        write(dir.path(), "-dash.star", VALID.as_bytes(), 0o644);
        let files = read(dir.path()).unwrap();
        let why = |name: &str| {
            files
                .iter()
                .find(|f| f.file_name == name)
                .unwrap_or_else(|| panic!("{name} is not reported: {files:?}"))
                .text
                .clone()
        };
        assert!(why("big.star").unwrap_err().contains("larger than"));
        assert!(why("edge.star").is_ok());
        assert!(why("binary.star").unwrap_err().contains("UTF-8"));
        assert!(why("my type.star").unwrap_err().contains("its name"));
        assert!(why("-dash.star").unwrap_err().contains("its name"));
    }

    #[test]
    fn a_path_that_is_a_file_is_an_error_of_the_directory() {
        let dir = dir();
        write(dir.path(), "types", b"", 0o644);
        let why = read(&dir.path().join("types")).unwrap_err();
        assert!(why.contains("not a directory"), "{why}");
    }

    #[test]
    fn a_result_becomes_the_answer_s_entry_with_a_notice_per_unstable_part() {
        let out = file_out(FileResult {
            file_name: "nb.star".into(),
            outcome: FileOutcome::Loaded,
            error: None,
            line: None,
            content_type: Some("nb".into()),
            unstable: vec!["run(loopback = ...)".into()],
        });
        assert_eq!(out.result, ReloadOutcome::Loaded);
        assert_eq!(out.notices.len(), 1);
        assert!(out.notices[0].contains("run(loopback = ...)"));
        assert!(out.notices[0].contains("unstable"));
    }
}
