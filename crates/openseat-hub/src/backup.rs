//! `openseat-hub backup <dir>`: a consistent copy of the database and a
//! copy of the keys. It works while the Hub runs.
//!
//! Bundles and environments are not included: bundles never change once
//! unpacked and are copied with ordinary file tools, and environments are
//! built again on demand. To restore: stop the Hub, put the database,
//! keys and bundles back, start the Hub.

use crate::config;
use openseat_store::sqlite::SqliteStore;
use openseat_types::config::HubConfig;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const DATABASE_FILE: &str = "hub.db";
pub const KEYS_DIR: &str = "keys";
pub const LAYOUT_FILE: &str = "layout_version";

fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))
}

/// Copies the key files. They stay readable by their owner only.
fn copy_keys(from: &Path, to: &Path) -> Result<usize, String> {
    private_dir(to)?;
    let entries = std::fs::read_dir(from)
        .map_err(|e| format!("cannot read the keys directory {}: {e}", from.display()))?;
    let mut copied = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        // Only regular files: a link in the keys directory is not followed.
        let is_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        if !is_file {
            continue;
        }
        let bytes =
            std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let dest = to.join(entry.file_name());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        std::io::Write::write_all(&mut file, &bytes)
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        copied += 1;
    }
    Ok(copied)
}

/// Writes the backup into `dir`, which must be empty or absent. Returns
/// what was written, for the operator.
pub async fn run(config: &HubConfig, dir: &Path) -> Result<String, String> {
    let occupied = std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some());
    if occupied {
        return Err(format!(
            "{} is not empty; a backup goes into a directory of its own",
            dir.display()
        ));
    }
    private_dir(dir)?;
    let layout = config::layout(config);
    let database: PathBuf = dir.join(DATABASE_FILE);
    SqliteStore::backup_file(&layout.database(), &database)
        .await
        .map_err(|e| format!("the database could not be copied: {e}"))?;
    let keys = copy_keys(&config.server.keys_dir, &dir.join(KEYS_DIR))?;
    if let Ok(version) = std::fs::read(layout.layout_version_file()) {
        std::fs::write(dir.join(LAYOUT_FILE), version)
            .map_err(|e| format!("cannot write {}: {e}", dir.join(LAYOUT_FILE).display()))?;
    }
    Ok(format!(
        "Backup written to {dir}:\n  {DATABASE_FILE}  a consistent copy of the database\n  \
         {KEYS_DIR}/  {keys} key file(s); keep them as secret as the originals\n\
         Not included: bundles ({bundles}; copy them with ordinary file tools, they never \
         change) and environments (built again on demand).\n\
         To restore: stop the Hub, put {DATABASE_FILE} back as {db}, the keys back into \
         {keys_dir}, and the bundles back; start the Hub.\n",
        dir = dir.display(),
        bundles = layout.data_dir().join("bundles").display(),
        db = layout.database().display(),
        keys_dir = config.server.keys_dir.display(),
    ))
}
