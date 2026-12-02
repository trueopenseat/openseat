//! An instance's runtime directory, `/run/openseat/i/<id>/`: its metadata
//! file, its environment file and its socket.
//!
//! The directory and both files belong to the Hub's user. The environment
//! file holds the instance's secrets; the helper loads the unit's
//! environment from it, so that no secret is in a unit property, which any
//! local process could read. How the instance is given access to the
//! socket alone is part of the unresolved question on the unit template;
//! this code creates the directory for the Hub only.

use super::protocol::ENV_FILE_NAME;
use openseat_types::id::InstanceId;
use openseat_types::paths::Layout;
use openseat_types::spec::InstanceMetadata;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The name of the metadata file.
pub const META_FILE_NAME: &str = "meta.json";

/// The environment as the bytes of an environment file: `NAME=value`
/// entries, each ended by a NUL, so that a value may hold any other byte,
/// line breaks included.
pub fn encode_env(env: &BTreeMap<String, String>) -> io::Result<Vec<u8>> {
    let invalid = |what: String| io::Error::new(io::ErrorKind::InvalidInput, what);
    let mut out = Vec::new();
    for (name, value) in env {
        let name_ok = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !name_ok {
            return Err(invalid(format!(
                "`{}` is not a valid environment variable name",
                name.escape_debug()
            )));
        }
        if value.contains('\0') {
            return Err(invalid(format!("the value of `{name}` holds a NUL")));
        }
        out.extend_from_slice(name.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
        out.push(0);
    }
    Ok(out)
}

/// Reads what `encode_env` wrote.
pub fn decode_env(bytes: &[u8]) -> Option<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    for entry in bytes.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let text = std::str::from_utf8(entry).ok()?;
        let (name, value) = text.split_once('=')?;
        env.insert(name.to_owned(), value.to_owned());
    }
    (bytes.is_empty() || bytes.ends_with(&[0])).then_some(env)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // `create_new` refuses a link that someone put there first.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Creates the runtime directory of an instance with its metadata and
/// environment files. Fails if the directory exists: an id is used once.
pub fn create(
    layout: &Layout,
    metadata: &InstanceMetadata,
    env: &BTreeMap<String, String>,
) -> io::Result<PathBuf> {
    let dir = layout.instance_run_dir(&metadata.instance_id);
    let env_bytes = encode_env(env)?;
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let written = write_private(
        &dir.join(META_FILE_NAME),
        &serde_json::to_vec(metadata).map_err(io::Error::other)?,
    )
    .and_then(|()| write_private(&dir.join(ENV_FILE_NAME), &env_bytes));
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(dir)
}

/// Creates the runtime directory of a run with its environment file.
/// The helper adds the result directory, which is root's. Fails if the
/// directory exists: an id is used once.
pub fn create_for_run(
    layout: &Layout,
    instance: &InstanceId,
    env: &BTreeMap<String, String>,
) -> io::Result<PathBuf> {
    let dir = layout.run_run_dir(instance);
    let env_bytes = encode_env(env)?;
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    if let Err(e) = write_private(&dir.join(ENV_FILE_NAME), &env_bytes) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(dir)
}

/// The metadata of an instance, or `None` when it cannot be read or names
/// another instance.
pub fn read_metadata(layout: &Layout, instance: &InstanceId) -> Option<InstanceMetadata> {
    let path = layout.instance_run_dir(instance).join(META_FILE_NAME);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let metadata: InstanceMetadata = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    (metadata.instance_id == *instance).then_some(metadata)
}

/// Removes the runtime directory. Succeeds when there is none.
pub fn remove(layout: &Layout, instance: &InstanceId) -> io::Result<()> {
    match std::fs::remove_dir_all(layout.instance_run_dir(instance)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The instances that have a runtime directory.
pub fn list(layout: &Layout) -> io::Result<Vec<InstanceId>> {
    let root = layout
        .instance_run_dir(&InstanceId::new())
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut ids: Vec<InstanceId> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    ids.sort();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::test_spec;
    use std::os::unix::fs::PermissionsExt;

    fn layout(dir: &Path) -> Layout {
        Layout::new(dir.join("data"), dir.join("run"))
    }

    #[test]
    fn the_directory_holds_metadata_and_environment_readable_by_the_hub_only() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let mut spec = test_spec(vec![], BTreeMap::new());
        spec.env
            .insert("API_KEY".into(), "s3cret\nwith a line break".into());
        spec.env.insert("EMPTY".into(), String::new());
        let run_dir = create(&layout, &spec.metadata, &spec.env).unwrap();
        assert_eq!(run_dir, layout.instance_run_dir(&spec.instance_id));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&run_dir), 0o700);
        assert_eq!(mode(&run_dir.join(ENV_FILE_NAME)), 0o600);
        assert_eq!(mode(&run_dir.join(META_FILE_NAME)), 0o600);
        assert_eq!(
            read_metadata(&layout, &spec.instance_id),
            Some(spec.metadata.clone())
        );
        let env = decode_env(&std::fs::read(run_dir.join(ENV_FILE_NAME)).unwrap()).unwrap();
        assert_eq!(env, spec.env);
        assert_eq!(list(&layout).unwrap(), vec![spec.instance_id.clone()]);

        // An id is used once.
        assert!(create(&layout, &spec.metadata, &spec.env).is_err());
        remove(&layout, &spec.instance_id).unwrap();
        remove(&layout, &spec.instance_id).unwrap();
        assert!(list(&layout).unwrap().is_empty());
        assert_eq!(read_metadata(&layout, &spec.instance_id), None);
    }

    #[test]
    fn names_and_values_that_would_break_the_file_are_refused_and_nothing_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        for (name, value) in [
            ("A=B", "x"),
            ("", "x"),
            ("1A", "x"),
            ("A B", "x"),
            ("A\0", "x"),
            ("A", "x\0y"),
        ] {
            let mut spec = test_spec(vec![], BTreeMap::new());
            spec.env.insert(name.into(), value.into());
            assert!(
                create(&layout, &spec.metadata, &spec.env).is_err(),
                "{name:?}"
            );
            assert!(!layout.instance_run_dir(&spec.instance_id).exists());
        }
    }

    #[test]
    fn metadata_that_is_damaged_a_link_or_about_another_instance_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let spec = test_spec(vec![], BTreeMap::new());
        let run_dir = create(&layout, &spec.metadata, &spec.env).unwrap();
        let meta = run_dir.join(META_FILE_NAME);

        let other = test_spec(vec![], BTreeMap::new());
        std::fs::write(&meta, serde_json::to_vec(&other.metadata).unwrap()).unwrap();
        assert_eq!(read_metadata(&layout, &spec.instance_id), None);

        std::fs::write(&meta, b"{").unwrap();
        assert_eq!(read_metadata(&layout, &spec.instance_id), None);

        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::write(&elsewhere, serde_json::to_vec(&spec.metadata).unwrap()).unwrap();
        std::fs::remove_file(&meta).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &meta).unwrap();
        assert_eq!(read_metadata(&layout, &spec.instance_id), None);
    }

    #[test]
    fn a_cut_environment_file_is_not_read_as_a_shorter_one() {
        let mut env = BTreeMap::new();
        env.insert("A".to_owned(), "1".to_owned());
        env.insert("B".to_owned(), "2".to_owned());
        let bytes = encode_env(&env).unwrap();
        assert_eq!(decode_env(&bytes), Some(env));
        assert_eq!(decode_env(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode_env(b"no-equals\0"), None);
        assert_eq!(decode_env(b""), Some(BTreeMap::new()));
    }
}
