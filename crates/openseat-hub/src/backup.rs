//! `openseat-hub backup <dir>`: a consistent copy of the database and a
//! copy of the keys. It works while the Hub runs.
//!
//! Bundles, outputs and environments are not included: bundles and
//! published outputs never change once written and are copied with
//! ordinary file tools, and environments are built again on demand. To restore: stop the Hub, put the database,
//! keys and bundles back, start the Hub.
//!
//! On PostgreSQL (stage 5, piece 5.1-D1; C32, C52) the database is the
//! server's to copy: `backup` writes the keys, the layout version and the
//! `[database]` table (`database.toml`, which holds no secret: the
//! password stays in the file it names), and prints the `pg_dump` command
//! that writes the database's copy beside them, without a password.
//! `docs/postgres.md` says how it is restored.

use crate::config;
use openseat_store::sqlite::SqliteStore;
use openseat_types::config::HubConfig;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const DATABASE_FILE: &str = "hub.db";
pub const KEYS_DIR: &str = "keys";
pub const LAYOUT_FILE: &str = "layout_version";
/// On PostgreSQL: the `[database]` table, without a secret (C52).
pub const DATABASE_TABLE_FILE: &str = "database.toml";
/// On PostgreSQL: the file the printed `pg_dump` command writes.
pub const DUMP_FILE: &str = "backup.dump";
/// Where the database's copy is made before it is moved into place.
const STAGING_DIR: &str = ".partial";

fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))
}

/// Writes a new file that only its owner can read, whatever the umask.
fn private_file(path: &Path, content: &[u8]) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    std::io::Write::write_all(&mut file, content)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Copies the database to `dest` with mode 0600, like the live one: it
/// holds everything the Hub knows. SQLite creates its copy readable by
/// others, so the copy is made in a directory nobody else can enter and
/// moved into place once its mode is right. The backup directory itself
/// may have existed before, with any mode.
async fn copy_database(from: &Path, dir: &Path, dest: &Path) -> Result<(), String> {
    let staging = dir.join(STAGING_DIR);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .map_err(|e| format!("cannot create {}: {e}", staging.display()))?;
    let staged = staging.join(DATABASE_FILE);
    let copied = async {
        SqliteStore::backup_file(from, &staged)
            .await
            .map_err(|e| format!("the database could not be copied: {e}"))?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| std::fs::rename(&staged, dest))
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))
    }
    .await;
    // Also after a failure: a half-written copy is not left behind.
    let _ = std::fs::remove_dir_all(&staging);
    copied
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
        private_file(&to.join(entry.file_name()), &bytes)?;
        copied += 1;
    }
    Ok(copied)
}

/// Writes the backup into `dir`, which must be empty or absent. Returns
/// what was written, for the operator.
pub async fn run(config: &HubConfig, dir: &Path) -> Result<String, String> {
    if config.database.kind == openseat_types::config::DatabaseKind::Postgres {
        return postgres(config, dir).await;
    }
    crate::database::refuse_moved(config::layout(config).data_dir())?;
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
    copy_database(&layout.database(), dir, &database).await?;
    let keys = copy_keys(&config.server.keys_dir, &dir.join(KEYS_DIR))?;
    if let Ok(version) = std::fs::read(layout.layout_version_file()) {
        private_file(&dir.join(LAYOUT_FILE), &version)?;
    }
    Ok(format!(
        "Backup written to {dir}:\n  {DATABASE_FILE}  a consistent copy of the database\n  \
         {KEYS_DIR}/  {keys} key file(s); keep them as secret as the originals\n\
         Not included: bundles ({bundles}; copy them with ordinary file tools, they never \
         change), the published outputs of scripts and documents ({outputs}; copy them the \
         same way, or run each space again after a restore), environments (built again \
         on demand) and the volumes of galaxies ({volumes}; copy what is in them with tools \
         that keep owners, groups and modes, as root, while no space writes, and a database \
         with its own tool).\n\
         To restore: stop the Hub, put {DATABASE_FILE} back as {db}, the keys back into \
         {keys_dir}, and the bundles and outputs back; start the Hub.\n",
        dir = dir.display(),
        bundles = layout.data_dir().join("bundles").display(),
        outputs = layout.data_dir().join("outputs").display(),
        volumes = config.volumes_dir().display(),
        db = layout.database().display(),
        keys_dir = config.server.keys_dir.display(),
    ))
}

/// `text` as one word of a POSIX shell: as it is when it holds only
/// characters a shell takes as they are, in single quotes otherwise.
fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@,+".contains(c));
    if plain {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// The `pg_dump` command that writes the database's copy into `dir`:
/// the schema alone, in the custom format, with no owner and no rights,
/// so that it is restored into a schema the role owns. No password: the
/// tool asks for it, or reads the operator's own password file. It runs
/// under `umask 077`, so that the dump has mode 0600 whatever the shell's
/// mask, and leaves out the rows of `leases`: a restored Hub waits for no
/// holder that is gone (C59(6)).
pub fn pg_dump_command(database: &openseat_types::config::DatabaseConfig, dir: &Path) -> String {
    use openseat_types::config::DatabaseTls;
    let mut words = Vec::new();
    if database.tls != DatabaseTls::Disable {
        words.push(format!("PGSSLMODE={}", database.tls.as_str()));
        if let Some(ca) = &database.tls_ca_file {
            words.push(format!(
                "PGSSLROOTCERT={}",
                shell_word(&ca.display().to_string())
            ));
        }
        if let (Some(cert), Some(key)) = (&database.tls_client_cert, &database.tls_client_key) {
            words.push(format!(
                "PGSSLCERT={}",
                shell_word(&cert.display().to_string())
            ));
            words.push(format!(
                "PGSSLKEY={}",
                shell_word(&key.display().to_string())
            ));
        }
    }
    words.push("pg_dump".to_owned());
    words.push("--format=custom".to_owned());
    words.push("--no-owner".to_owned());
    words.push("--no-privileges".to_owned());
    words.push(format!("--schema={}", shell_word(&database.schema)));
    words.push(format!(
        "--exclude-table-data={}",
        shell_word(&format!("{}.leases", database.schema))
    ));
    words.push(format!(
        "--host={}",
        shell_word(database.host.as_deref().unwrap_or_default())
    ));
    words.push(format!("--port={}", database.port));
    words.push(format!("--username={}", shell_word(&database.user)));
    words.push(format!("--dbname={}", shell_word(&database.name)));
    words.push(format!(
        "--file={}",
        shell_word(&dir.join(DUMP_FILE).display().to_string())
    ));
    format!("(umask 077 && {})", words.join(" "))
}

/// What `backup` reads of the database before it writes anything.
#[cfg(feature = "postgres")]
async fn refuse_postgres(config: &HubConfig) -> Result<(), String> {
    use openseat_store::postgres::{Migrations, PgStore};
    let settings =
        crate::environment::pg_settings(&config.database, rustix::process::geteuid().as_raw())?;
    let store = PgStore::open_with(&settings, crate::state::now_ms(), Migrations::None)
        .await
        .map_err(|e| crate::database::store_refusal(&e))?;
    let refused = crate::database::refuse_postgres_database(
        &store,
        config::layout(config).data_dir(),
        &config::layout(config).database(),
        &config.database,
        false,
    )
    .await;
    store.close().await;
    refused.map(|_| ())
}

#[cfg(not(feature = "postgres"))]
async fn refuse_postgres(_config: &HubConfig) -> Result<(), String> {
    Err(format!(
        "database.kind is \"postgres\", and this build of the Hub was made without PostgreSQL \
         (the feature `postgres`) ({})",
        openseat_types::ErrorCode::StorageDatabaseUnsupported.as_str()
    ))
}

/// The backup on PostgreSQL: the keys, the layout version and the
/// `[database]` table, and the `pg_dump` command for the database.
async fn postgres(config: &HubConfig, dir: &Path) -> Result<String, String> {
    // Not a database its installation left, nor one the data directory
    // says is not the installation's, nor one with a pending marker
    // (C51, C61(2), C61(3), C61(8)): read on the database, which is not
    // written to.
    refuse_postgres(config).await?;
    let occupied = std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some());
    if occupied {
        return Err(format!(
            "{} is not empty; a backup goes into a directory of its own",
            dir.display()
        ));
    }
    private_dir(dir)?;
    let layout = config::layout(config);
    let keys = copy_keys(&config.server.keys_dir, &dir.join(KEYS_DIR))?;
    if let Ok(version) = std::fs::read(layout.layout_version_file()) {
        private_file(&dir.join(LAYOUT_FILE), &version)?;
    }
    let table = toml::to_string(&config.database)
        .map_err(|e| format!("the [database] table cannot be written: {e}"))?;
    private_file(
        &dir.join(DATABASE_TABLE_FILE),
        format!(
            "# The [database] table of the Hub this backup is of. The password is not here: it \
             stays in the file `password_file` names.\n[database]\n{table}"
        )
        .as_bytes(),
    )?;
    Ok(format!(
        "Backup written to {dir}:\n  {KEYS_DIR}/  {keys} key file(s); keep them as secret as the \
         originals\n  {DATABASE_TABLE_FILE}  the [database] table, without the password\n\
         The database itself is the server's to copy. Run, as the operator, with the role's \
         password at hand (pg_dump asks for it):\n\n    {dump}\n\n\
         Not included: bundles ({bundles}; copy them with ordinary file tools, they never \
         change), the published outputs of scripts and documents ({outputs}; copy them the \
         same way, or run each space again after a restore), environments (built again \
         on demand) and the volumes of galaxies ({volumes}; copy what is in them with tools \
         that keep owners, groups and modes, as root, while no space writes, and a database \
         with its own tool).\n\
         To restore: see \"Backup and restore\" in docs/postgres.md.\n",
        dir = dir.display(),
        dump = pg_dump_command(&config.database, dir),
        bundles = layout.data_dir().join("bundles").display(),
        outputs = layout.data_dir().join("outputs").display(),
        volumes = config.volumes_dir().display(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::startup::ensure_layout;
    use crate::state::now_ms;

    fn config(dir: &Path) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
            dir.display()
        ))
        .unwrap()
    }

    /// A data directory with a database and keys, as a Hub leaves them.
    async fn hub_files(config: &HubConfig) {
        let layout = config::layout(config);
        ensure_layout(&layout).unwrap();
        let store = SqliteStore::open(&layout.database(), now_ms())
            .await
            .unwrap();
        store.close().await;
        openseat_secrets::Keys::load_or_create(&config.server.keys_dir).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// Every file below `dir`, however deep.
    fn files_below(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files_below(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    #[tokio::test]
    async fn every_file_of_a_backup_is_readable_by_its_owner_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        hub_files(&config).await;

        // A directory the operator made beforehand, open to others: the
        // files in it must not rely on the directory to keep them secret.
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
        let absent = dir.path().join("made/by/the/backup");
        for target in [&existing, &absent] {
            run(&config, target).await.unwrap();
            let files = files_below(target);
            assert!(files.contains(&target.join(DATABASE_FILE)), "{files:?}");
            assert!(files.contains(&target.join(LAYOUT_FILE)), "{files:?}");
            assert!(files.len() >= 4, "the keys are copied too: {files:?}");
            for file in &files {
                assert_eq!(mode(file), 0o600, "{}", file.display());
            }
            assert_eq!(mode(&target.join(KEYS_DIR)), 0o700);
            // Nothing of the making is left.
            assert!(!target.join(STAGING_DIR).exists());
            // The copy is a database a store can open.
            let copy = SqliteStore::open(&target.join(DATABASE_FILE), now_ms())
                .await
                .expect("the backup opens");
            copy.close().await;
        }
        assert_eq!(mode(&absent), 0o700);
    }

    #[tokio::test]
    async fn a_backup_that_fails_leaves_no_half_made_database() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        // No Hub has run here: there is no database to copy.
        let target = dir.path().join("backup");
        let err = run(&config, &target).await.unwrap_err();
        assert!(err.contains("could not be copied"), "{err}");
        assert_eq!(files_below(&target), Vec::<PathBuf>::new());
        assert!(!target.join(STAGING_DIR).exists());
    }
}
