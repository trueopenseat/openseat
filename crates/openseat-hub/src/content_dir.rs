//! The operator's directory of content types: reading its `*.star` files
//! and handing their text to the content-type engine, which itself reads
//! no files.
//!
//! A definition decides what command a space of its type runs. The
//! directory is therefore read only if it, and each file in it, belongs to
//! root or to the Hub's own user and cannot be written by anyone else. A
//! link is not followed.

use crate::state::App;
use openseat_content::{FileOutcome, FileResult, OperatorFile};
use openseat_store::model::SpaceKind;
use openseat_store::repo::SpaceRepo;
use openseat_types::api::content_types::{
    MAX_DEFINITION_BYTES, ReloadFile, ReloadOutcome, ReloadResponse,
};
use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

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
fn plain_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn read_one(path: &Path, hub: u32) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("it cannot be read ({e})"))?;
    if !meta.file_type().is_file() {
        return Err(
            "it is not a regular file; a link is not followed, so copy the file here".to_owned(),
        );
    }
    trusted(meta.uid(), meta.mode(), hub)?;
    let too_large = || {
        format!(
            "it is larger than {} KiB, the most a definition may have",
            MAX_DEFINITION_BYTES / 1024
        )
    };
    if meta.len() > MAX_DEFINITION_BYTES as u64 {
        return Err(too_large());
    }
    // Not through a link, should the file have been replaced since it
    // was looked at.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)
        .map_err(|e| format!("it cannot be read ({e})"))?;
    let opened = file
        .metadata()
        .map_err(|e| format!("it cannot be read ({e})"))?;
    if !opened.is_file() {
        return Err("it is not a regular file".to_owned());
    }
    trusted(opened.uid(), opened.mode(), hub)?;
    let mut bytes = Vec::new();
    file.take(MAX_DEFINITION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("it cannot be read ({e})"))?;
    if bytes.len() > MAX_DEFINITION_BYTES {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|_| "it is not UTF-8 text".to_owned())
}

/// Reads the definitions of `dir`, by file name.
///
/// A directory that does not exist holds no definitions. An error is
/// about the directory as a whole; nothing of it is used then. What is
/// wrong with one file is reported with that file.
pub fn read(dir: &Path) -> Result<Vec<OperatorFile>, String> {
    read_as(dir, rustix::process::geteuid().as_raw())
}

fn read_as(dir: &Path, hub: u32) -> Result<Vec<OperatorFile>, String> {
    let shown = dir.display();
    let meta = match std::fs::metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "the directory of content types {shown} cannot be read ({e})"
            ));
        }
    };
    if !meta.is_dir() {
        return Err(format!(
            "`content_types.dir` names {shown}, which is not a directory"
        ));
    }
    trusted(meta.uid(), meta.mode(), hub)
        .map_err(|why| format!("the directory of content types {shown} is not used: {why}"))?;
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("the directory of content types {shown} cannot be read ({e})"))?;
    let mut files = Vec::new();
    for (n, entry) in entries.enumerate() {
        if n >= MAX_ENTRIES {
            return Err(format!(
                "the directory of content types {shown} holds more than {MAX_ENTRIES} entries; \
                 it must hold the definitions and little else"
            ));
        }
        let entry = entry
            .map_err(|e| format!("the directory of content types {shown} cannot be read ({e})"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            // Not text: it cannot end in `.star` as a definition does.
            continue;
        };
        // Hidden files and other files are not definitions: an editor's
        // copies, a README.
        if name.starts_with('.') || !name.ends_with(SUFFIX) {
            continue;
        }
        if !plain_name(name) {
            files.push(OperatorFile::unreadable(
                name.escape_default().to_string(),
                format!(
                    "its name must be made of letters, digits, `.`, `_` and `-`, start with a \
                     letter or a digit and have at most {MAX_NAME} characters"
                ),
            ));
            continue;
        }
        files.push(match read_one(&entry.path(), hub) {
            Ok(text) => OperatorFile::new(name, text),
            Err(why) => OperatorFile::unreadable(name, why),
        });
    }
    files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(files)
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
    let kinds = space_kinds(app).await?;
    let dir = app.config.content_types.dir.clone();
    let registry = std::sync::Arc::clone(&app.registry);
    // Files are read and definitions evaluated off the request threads:
    // an evaluation may take its whole time limit.
    let results = tokio::task::spawn_blocking(move || {
        let files = read(&dir)?;
        Ok::<_, String>(registry.replace(&files, &kinds))
    })
    .await
    .map_err(|e| format!("loading the content types failed: {e}"))??;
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

    fn dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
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
            assert!(read_one(&dir.path().join("a.star"), me() + 1).is_err());
        }
        assert!(read_one(&dir.path().join("a.star"), me()).is_ok());
    }

    #[test]
    fn a_link_is_not_followed() {
        let dir = dir();
        let outside = tempfile::tempdir().unwrap();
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
