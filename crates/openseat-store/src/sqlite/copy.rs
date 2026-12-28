//! The SQLite side of a copy between databases (stage 5, pieces 5.1-D1
//! and 5.1-D2): a database read for a copy, which nothing writes
//! meanwhile; or, for the copy back (C51), a new database made beside its
//! place and put there only once it is whole.
//!
//! [`SqliteStore::export`] takes the lock that a Hub holds on the file, so
//! that no Hub opens it during the copy, and opens it read-only: immutable
//! when it has no write-ahead log, as `check` does, so that the copy
//! leaves no file beside it. The main file and the write-ahead log are
//! hashed when it is opened, and again by [`SqliteExport::finish`]: they
//! must not have changed.
//!
//! [`SqliteStore::lock_target`] takes the same lock for a copy back. The new
//! database is made at `<path>.copying` by this release's migrations,
//! filled in one transaction and committed there, with a rollback journal
//! so that the committed file is whole by itself; [`SqliteTarget::publish`]
//! then renames it to `path`, which must not exist.

use super::{SqliteStore, lock_for_this_process, map_error, migrate, options_for_check};
use crate::copy::{
    ColumnKind, CopyError, Digest, Digester, FORMER_USERS_COPIED, Row, Source, TableSpec, Target,
    Value, differences, flag_refusal, refusal,
};
use crate::ident;
use crate::model::{InstallationPeek, Millis};
use crate::repo::StoreError;
use futures_util::TryStreamExt;
use sha2::{Digest as _, Sha256};
use sqlx::Connection as _;
use sqlx::Row as _;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePoolOptions, SqliteRow,
    SqliteSynchronous,
};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// The SHA-256 of the database's main file and of its write-ahead log,
/// `None` for a file that is not there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHashes {
    pub main: Option<[u8; 32]>,
    pub wal: Option<[u8; 32]>,
}

fn hash_file(path: &Path) -> Result<Option<[u8; 32]>, CopyError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(CopyError::Store(StoreError::Unavailable(format!(
                "{} cannot be read: {e}",
                path.display()
            ))));
        }
    };
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buffer).map_err(|e| {
            CopyError::Store(StoreError::Unavailable(format!(
                "{} cannot be read: {e}",
                path.display()
            )))
        })?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(Some(hash.finalize().into()))
}

/// Hashes the database at `path` and its write-ahead log.
pub fn file_hashes(path: &Path) -> Result<FileHashes, CopyError> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Ok(FileHashes {
        main: hash_file(path)?,
        wal: hash_file(&PathBuf::from(wal))?,
    })
}

/// The lock a Hub takes on the database at `path`, for a copy:
/// [`CopyError::InUse`] while a Hub has it.
fn lock_for_copy(path: &Path) -> Result<File, CopyError> {
    lock_for_this_process(path).map_err(|e| match e {
        StoreError::Unavailable(why) if why.contains("another process") => {
            CopyError::InUse(format!(
                "a Hub has the database {} open: stop it, then copy",
                path.display()
            ))
        }
        other => CopyError::Store(other),
    })
}

/// A SQLite database open for a copy: locked against a Hub, read-only,
/// its tables and columns those of [`crate::copy::TABLES`].
pub struct SqliteExport {
    path: PathBuf,
    /// The lock a Hub takes, held until [`SqliteExport::finish`].
    lock: Option<File>,
    /// One connection, in one read transaction from the open on.
    conn: SqliteConnection,
    before: FileHashes,
    schema_version: i64,
    installation_id: String,
}

const BEGIN: &str = "BEGIN";
const ROLLBACK: &str = "ROLLBACK";
const SCHEMA_VERSION: &str = "SELECT COALESCE(MAX(number), 0) FROM schema_migrations";
const INSTALLATION_ID: &str = "SELECT id FROM installation";

impl SqliteStore {
    /// Opens the database at `path` for a copy. [`CopyError::InUse`] while
    /// a Hub has it open; [`CopyError::Refused`] for a database whose
    /// tables and columns are not those the copy knows.
    pub async fn export(path: &Path) -> Result<SqliteExport, CopyError> {
        if !path.is_file() {
            return Err(CopyError::Refused(format!(
                "there is no SQLite database at {}",
                path.display()
            )));
        }
        let lock = lock_for_copy(path)?;
        let before = file_hashes(path)?;
        let options = options_for_check(path).map_err(CopyError::Refused)?;
        // The catalogue first, through a pool of its own.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .map_err(map_error)?;
        let described = super::schema::describe(&pool).await;
        super::close_pool(&pool).await;
        let found = differences(&described?);
        if !found.is_empty() {
            return Err(CopyError::Refused(format!(
                "the SQLite database's tables are not those this release copies: {}",
                found.join("; ")
            )));
        }
        let mut conn = SqliteConnection::connect_with(&options)
            .await
            .map_err(map_error)?;
        let opened = async {
            sqlx::query(BEGIN).execute(&mut conn).await?;
            let schema_version: i64 = sqlx::query_scalar(SCHEMA_VERSION)
                .fetch_one(&mut conn)
                .await?;
            let installation_id: String = sqlx::query_scalar(INSTALLATION_ID)
                .fetch_one(&mut conn)
                .await?;
            Ok::<_, sqlx::Error>((schema_version, installation_id))
        }
        .await;
        let (schema_version, installation_id) = match opened {
            Ok(read) => read,
            Err(e) => {
                let _ = conn.close().await;
                return Err(CopyError::Store(map_error(e)));
            }
        };
        Ok(SqliteExport {
            path: path.to_owned(),
            lock: Some(lock),
            conn,
            before,
            schema_version,
            installation_id,
        })
    }
}

impl SqliteExport {
    /// The number of the newest migration the database has.
    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// The installation's id the database holds.
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    /// The hashes of the files when the database was opened.
    pub fn hashes_before(&self) -> &FileHashes {
        &self.before
    }

    /// Hashes the files again, while the lock is still held: whether they
    /// are as they were when the database was opened. The copy asks this
    /// before it commits, and gives the lock up only once its marker is
    /// final (C59(1)).
    pub fn unchanged(&self) -> Result<bool, CopyError> {
        Ok(file_hashes(&self.path)? == self.before)
    }

    /// Closes the database, hashes its files again and gives the lock up.
    /// Whether the files are as they were when it was opened.
    pub async fn finish(mut self) -> Result<bool, CopyError> {
        let _ = sqlx::query(ROLLBACK).execute(&mut self.conn).await;
        let _ = self.conn.close().await;
        let after = file_hashes(&self.path);
        if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
        }
        Ok(after? == self.before)
    }

    /// Reads `table` in the order of its key and hands each row to `each`.
    async fn each_row(
        &mut self,
        table: &'static TableSpec,
        mut each: impl FnMut(Row) -> Result<(), CopyError>,
    ) -> Result<u64, CopyError> {
        let select = ident::select_ordered(table.name, &table.column_names(), table.key)
            .ok_or_else(|| unquotable(table))?;
        let mut rows = ident::sqlite(&select).fetch(&mut self.conn);
        let mut count = 0;
        while let Some(row) = rows.try_next().await.map_err(map_error)? {
            each(read_row(table, &row)?)?;
            count += 1;
        }
        Ok(count)
    }
}

fn unquotable(table: &TableSpec) -> CopyError {
    CopyError::Refused(format!(
        "table `{}`: a name of the list cannot be quoted",
        table.name
    ))
}

/// One row by the names of `table`'s columns, refused if the target cannot
/// store a value of it.
fn read_row(table: &'static TableSpec, row: &SqliteRow) -> Result<Row, CopyError> {
    let values = read_values(table, row)?;
    if let Some(why) = refusal(table, &values) {
        return Err(CopyError::Refused(why));
    }
    Ok(values)
}

/// One row by the names of `table`'s columns; a flag that is neither 0
/// nor 1 is refused.
fn read_values(table: &'static TableSpec, row: &SqliteRow) -> Result<Row, CopyError> {
    let mut values = Vec::with_capacity(table.columns.len());
    let mut bad_flag = None;
    for column in table.columns {
        let name = column.name;
        let value = match column.kind {
            ColumnKind::Integer => opt(row.try_get::<Option<i64>, _>(name), Value::Integer),
            ColumnKind::Flag => match row.try_get::<Option<i64>, _>(name) {
                Ok(None) => Ok(Value::Null),
                Ok(Some(0)) => Ok(Value::Flag(false)),
                Ok(Some(1)) => Ok(Value::Flag(true)),
                Ok(Some(other)) => {
                    bad_flag.get_or_insert((name, other));
                    Ok(Value::Integer(other))
                }
                Err(e) => Err(e),
            },
            ColumnKind::Real => opt(row.try_get::<Option<f64>, _>(name), Value::Real),
            ColumnKind::Text => opt(row.try_get::<Option<String>, _>(name), Value::Text),
            ColumnKind::Bytes => opt(row.try_get::<Option<Vec<u8>>, _>(name), Value::Bytes),
        };
        values.push(value.map_err(|e| unreadable(table, name, &e))?);
    }
    if let Some((name, value)) = bad_flag {
        return Err(CopyError::Refused(flag_refusal(
            table, name, &values, value,
        )));
    }
    Ok(values)
}

fn opt<T>(
    read: Result<Option<T>, sqlx::Error>,
    wrap: fn(T) -> Value,
) -> Result<Value, sqlx::Error> {
    read.map(|value| value.map_or(Value::Null, wrap))
}

/// A value that cannot be read as its column's kind: text that is not
/// UTF-8, or a value of another type. The row is not named: its key may be
/// what cannot be read.
fn unreadable(table: &TableSpec, column: &str, e: &sqlx::Error) -> CopyError {
    let why = match e {
        sqlx::Error::ColumnDecode { .. } => {
            "is not of the column's kind (a text that is not UTF-8?)"
        }
        _ => "cannot be read",
    };
    CopyError::Refused(format!(
        "the source cannot be copied: table `{}`, column `{column}`: a value {why}",
        table.name
    ))
}

impl Source for SqliteExport {
    async fn export(
        &mut self,
        table: &'static TableSpec,
        to: mpsc::Sender<Row>,
    ) -> Result<u64, CopyError> {
        let select = ident::select_ordered(table.name, &table.column_names(), table.key)
            .ok_or_else(|| unquotable(table))?;
        let mut rows = ident::sqlite(&select).fetch(&mut self.conn);
        let mut count = 0;
        while let Some(row) = rows.try_next().await.map_err(map_error)? {
            let row = read_row(table, &row)?;
            if to.send(row).await.is_err() {
                return Err(CopyError::Store(StoreError::Unavailable(
                    "the target stopped taking rows".to_owned(),
                )));
            }
            count += 1;
        }
        Ok(count)
    }

    async fn digest(&mut self, table: &'static TableSpec) -> Result<Digest, CopyError> {
        let mut digester = Digester::new();
        self.each_row(table, |row| {
            digester.add(&row);
            Ok(())
        })
        .await?;
        Ok(digester.finish())
    }
}

/// The side files of a SQLite database at `path`: a database put where
/// one of them is left would be read with it.
const SIDE_FILES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// `path` with `suffix` added to its name.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_if_there(path: &Path) -> Result<(), CopyError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CopyError::Store(StoreError::Unavailable(format!(
            "{} cannot be removed: {e}",
            path.display()
        )))),
    }
}

fn sync_dir(path: &Path) {
    if let Some(dir) = path.parent()
        && let Ok(dir) = File::open(dir)
    {
        let _ = dir.sync_all();
    }
}

/// Where a copy back makes the database before it is put in place.
const BUILDING: &str = ".copying";

fn unavailable(what: &Path, e: impl std::fmt::Display) -> CopyError {
    CopyError::Store(StoreError::Unavailable(format!("{}: {e}", what.display())))
}

/// Makes `path` empty, mode 0600, owned by the owner of its directory
/// (C61(5)). Refused when it cannot be given to that owner: the command
/// runs as root, or as the owner.
fn make_private_file(path: &Path) -> Result<(), CopyError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| unavailable(path, e))?;
    if let Err(e) = super::give_to_directory_owner(&file, path) {
        drop(file);
        let _ = std::fs::remove_file(path);
        let dir = path.parent().unwrap_or(Path::new("."));
        let owner = std::fs::metadata(dir).map(|meta| meta.uid().to_string());
        return Err(CopyError::Refused(format!(
            "the new database must belong to the owner of {} (user id {}), as the Hub's own \
             files do, and cannot be given to it ({e}). Run the copy back as that user, or as \
             root",
            dir.display(),
            owner.unwrap_or_else(|_| "unknown".to_owned())
        )));
    }
    Ok(())
}

/// Why a file was not renamed into a free place.
#[derive(Debug)]
enum NotRenamed {
    /// Something is at the place. Nothing changed.
    Exists,
    /// The file system makes no rename that replaces nothing, and the hard
    /// link in its stead could not be made, for the reason
    /// [`NoLink`] (C63(4), C64(3)). Nothing changed.
    NoSafeRename(NoLink, std::io::Error),
    /// The file is at the place by a hard link, and its earlier name could
    /// not be removed: the place and that name are one file (C63(4)).
    OldNameLeft,
    /// Another failure. Nothing changed.
    Failed(std::io::Error),
}

/// Why a hard link was not made, as far as the system's error tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoLink {
    /// The file system makes no hard links.
    Unsupported,
    /// `EPERM`: the file system makes none, or the host refuses this link
    /// to this user (a file of another owner under
    /// `fs.protected_hardlinks`, an immutable or append-only file). The
    /// error does not tell which (C64(3)).
    NotPermitted,
}

/// Whether a hard link failed for a reason that another try does not
/// change: then there is no way here to put a file at a place only when
/// the place is free.
fn no_link(e: &std::io::Error) -> Option<NoLink> {
    use rustix::io::Errno;
    match e.raw_os_error().map(Errno::from_raw_os_error) {
        Some(Errno::OPNOTSUPP | Errno::NOSYS) => Some(NoLink::Unsupported),
        Some(Errno::PERM) => Some(NoLink::NotPermitted),
        _ => None,
    }
}

/// Renames `from` to `to` only when nothing is at `to`. On a file system
/// without such a rename: a hard link, which fails the same way, then the
/// old name removed.
fn rename_no_replace(from: &Path, to: &Path) -> Result<(), NotRenamed> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(NotRenamed::Exists),
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => link_then_unlink(from, to),
        Err(e) => Err(NotRenamed::Failed(e.into())),
    }
}

/// The rename of [`rename_no_replace`] by a hard link.
fn link_then_unlink(from: &Path, to: &Path) -> Result<(), NotRenamed> {
    match std::fs::hard_link(from, to) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(NotRenamed::Exists),
        Err(e) => {
            return Err(match no_link(&e) {
                Some(why) => NotRenamed::NoSafeRename(why, e),
                None => NotRenamed::Failed(e),
            });
        }
    }
    std::fs::remove_file(from).map_err(|_| NotRenamed::OldNameLeft)
}

/// What [`CopyError::NoSafeRename`] says for a link not made: the
/// system's error, and what it can mean.
fn no_safe_rename(why: NoLink, e: &std::io::Error, from: &Path, to: &Path) -> CopyError {
    let cause = match why {
        NoLink::Unsupported => "the file system makes no hard links either".to_owned(),
        NoLink::NotPermitted => format!(
            "either the file system makes no hard links, or the host does not let this user \
             link {} (a file of another owner, or one marked immutable)",
            from.display()
        ),
    };
    CopyError::NoSafeRename(format!(
        "the file system makes no rename that replaces nothing, and the hard link in its stead \
         was not made ({e}): {cause}. So {} cannot be put at {} without the risk of replacing a \
         file there; it stays where it is",
        from.display(),
        to.display()
    ))
}

/// The SHA-256 of a whole file, in hex: what names the database a copy
/// back made, in its pending marker (C61(8)).
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// What is beside the place of a copy back's database, for settling it
/// (C62(2)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beside {
    /// The copy's file was there, and is now in place.
    Placed,
    /// No file is there.
    Missing,
    /// A file that is not the copy's is there; it is left as it is.
    Other,
}

/// What was beside the place of a copy back's database when its copy's
/// file was to be removed from there (C64(4)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leftover {
    /// Nothing was there.
    None,
    /// The copy's file was there, and is removed.
    Removed,
    /// Something that is not the copy's file is there; it is left.
    OtherKept,
}

/// A side file beside the place of a copy back's database that could not
/// be removed, and why (C67(1)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideFileLeft {
    pub path: PathBuf,
    pub why: String,
}

/// The text of a store's error without the words that say it is one: the
/// caller's sentence says what could not be done.
fn store_text(e: StoreError) -> String {
    match e {
        StoreError::Unavailable(why) => why,
        other => other.to_string(),
    }
}

/// The place of a new SQLite database that a copy back fills (stage 5,
/// piece 5.1-D2; C51), held by the lock a Hub takes on it, so that no Hub
/// opens it until the copy is over.
pub struct SqliteTarget {
    path: PathBuf,
    lock: Option<File>,
    /// For a test: the place behaves as one on a file system without a
    /// safe rename.
    #[cfg(any(test, feature = "testing"))]
    no_safe_rename: bool,
}

impl SqliteStore {
    /// Takes the lock a Hub takes on the database at `path`, for a copy
    /// back into a new database there. [`CopyError::InUse`] while a Hub
    /// has it open. The file need not exist.
    pub fn lock_target(path: &Path) -> Result<SqliteTarget, CopyError> {
        Ok(SqliteTarget {
            path: path.to_owned(),
            lock: Some(lock_for_copy(path)?),
            #[cfg(any(test, feature = "testing"))]
            no_safe_rename: false,
        })
    }
}

impl SqliteTarget {
    /// Where the database goes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The files in the new database's way: the database itself and its
    /// side files. A copy back makes a new file only.
    pub fn in_the_way(&self) -> Vec<PathBuf> {
        std::iter::once(self.path.clone())
            .chain(SIDE_FILES.iter().map(|suffix| beside(&self.path, suffix)))
            .filter(|file| std::fs::symlink_metadata(file).is_ok())
            .collect()
    }

    /// What the database at the path says of its installation, read only:
    /// for settling an earlier copy (C59(1)).
    pub async fn peek(&self) -> Result<InstallationPeek, CopyError> {
        Ok(SqliteStore::peek_installation(&self.path).await?)
    }

    /// Makes the new database at `<path>.copying` by this release's
    /// migrations, removing what an earlier copy left there, and begins
    /// the one transaction that fills it. The rows its migrations made
    /// (the counters at their first value and a new installation id) are
    /// removed: the source's replace them.
    pub async fn begin_import(&self, now: Millis) -> Result<SqliteImport, CopyError> {
        let building = beside(&self.path, BUILDING);
        remove_if_there(&building)?;
        for suffix in SIDE_FILES {
            remove_if_there(&beside(&building, suffix))?;
        }
        // Made here, private and the data directory owner's, before SQLite
        // opens it: SQLite would make it with the mask and the user of
        // whoever runs the command, and gives its side files the mode of
        // the database (C61(5)).
        make_private_file(&building)?;
        let options = SqliteConnectOptions::new()
            .filename(&building)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Delete)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let mut import = SqliteImport {
            building,
            conn: None,
            committed: false,
        };
        let made = async {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options.clone())
                .await
                .map_err(map_error)?;
            let migrated = migrate(&pool, now, None).await;
            let described = match migrated {
                Ok(()) => super::schema::describe(&pool).await,
                Err(e) => Err(e),
            };
            super::close_pool(&pool).await;
            let found = differences(&described?);
            if !found.is_empty() {
                return Err(CopyError::Refused(format!(
                    "the SQLite database this release makes has other tables than those it \
                     copies: {}",
                    found.join("; ")
                )));
            }
            let mut conn = SqliteConnection::connect_with(&options)
                .await
                .map_err(map_error)?;
            let begun = async {
                for statement in [
                    BEGIN_IMPORT,
                    DEFER_REFERENCES,
                    CLEAR_EXTERNAL_IDS,
                    CLEAR_USER_NUMBERS,
                    CLEAR_INSTALLATION,
                    CLEAR_ROLES,
                    CLEAR_ACCESS_REVISION,
                ] {
                    sqlx::query(statement).execute(&mut conn).await?;
                }
                Ok::<_, sqlx::Error>(())
            }
            .await;
            if let Err(e) = begun {
                let _ = conn.close().await;
                return Err(CopyError::Store(map_error(e)));
            }
            Ok(conn)
        }
        .await;
        match made {
            Ok(conn) => {
                import.conn = Some(conn);
                Ok(import)
            }
            Err(e) => {
                import.abandon().await;
                Err(e)
            }
        }
    }

    /// Puts a committed import in place: renamed to the path, which must
    /// still be free, and the directory synced. Until this, no database is
    /// at the path; after it, the whole one is. A committed file that
    /// cannot be put in place stays beside the path (C62(1)): the copy
    /// back has marked its source by then, and settling finishes the
    /// rename from it ([`SqliteTarget::put_in_place_from_beside`]).
    pub async fn publish(&self, import: SqliteImport) -> Result<(), CopyError> {
        if !import.committed {
            import.abandon().await;
            return Err(CopyError::Refused(
                "the copy was not committed, and is not put in place".to_owned(),
            ));
        }
        self.rename_into_place(&import.building)
    }

    /// The file a copy back makes beside the path, before it is put in
    /// place.
    pub fn beside(&self) -> PathBuf {
        beside(&self.path, BUILDING)
    }

    /// Settles a copy back that marked its source and stopped before its
    /// rename (C62(2)): the file beside the path is put in place when its
    /// SHA-256 is `sha256`, the one the copy's marker names.
    pub fn put_in_place_from_beside(&self, sha256: &str) -> Result<Beside, CopyError> {
        let building = self.beside();
        match std::fs::symlink_metadata(&building) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Beside::Missing),
            Err(e) => return Err(unavailable(&building, e)),
            Ok(meta) if !meta.file_type().is_file() => return Ok(Beside::Other),
            Ok(_) => {}
        }
        // A file with a hot journal beside it was not committed.
        let journal = SIDE_FILES
            .iter()
            .any(|suffix| std::fs::symlink_metadata(beside(&building, suffix)).is_ok());
        let sha = file_sha256(&building).map_err(|e| unavailable(&building, e))?;
        if journal || sha != sha256 {
            return Ok(Beside::Other);
        }
        self.rename_into_place(&building)?;
        Ok(Beside::Placed)
    }

    /// For a test: from now on the place behaves as one on a file system
    /// that makes neither a rename that replaces nothing nor a hard link
    /// (C63(4)).
    #[cfg(any(test, feature = "testing"))]
    pub fn without_safe_rename(&mut self) {
        self.no_safe_rename = true;
    }

    /// Removes the file beside the path when it is the copy's: a plain
    /// file whose SHA-256 is `sha256`, the one the copy's marker names
    /// (C64(4)). That is the file of a copy that did not commit, or the
    /// second name of the database in place that a rename by a hard link
    /// left (C63(4)). Any other file there is looked at and left, with its
    /// side files. Side files there without a database are removed too
    /// (C65(3)).
    pub fn remove_copy_beside(&self, sha256: &str) -> Result<Leftover, CopyError> {
        let (left, sides) = self.remove_copy_beside_leaving(sha256)?;
        match sides.into_iter().next() {
            Some(side) => Err(CopyError::Store(StoreError::Unavailable(side.why))),
            None => Ok(left),
        }
    }

    /// As [`SqliteTarget::remove_copy_beside`], for a copy that did
    /// commit (C67(1)): a side file that cannot be removed is no error. It
    /// is left and returned, for the caller to name. A side file is not a
    /// name of the database in place; the copy's file itself still is, and
    /// an error for it stays one.
    pub fn remove_copy_beside_leaving(
        &self,
        sha256: &str,
    ) -> Result<(Leftover, Vec<SideFileLeft>), CopyError> {
        let building = self.beside();
        let sides = || {
            SIDE_FILES
                .iter()
                .filter_map(|suffix| {
                    let path = beside(&building, suffix);
                    match remove_if_there(&path) {
                        Ok(()) => None,
                        Err(CopyError::Store(e)) => Some(SideFileLeft {
                            path,
                            why: store_text(e),
                        }),
                        Err(e) => Some(SideFileLeft {
                            path,
                            why: e.to_string(),
                        }),
                    }
                })
                .collect::<Vec<_>>()
        };
        match std::fs::symlink_metadata(&building) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Side files without their database are no one's but an
                // earlier copy's (C65(3)).
                return Ok((Leftover::None, sides()));
            }
            Err(e) => return Err(unavailable(&building, e)),
            Ok(meta) if !meta.file_type().is_file() => {
                return Ok((Leftover::OtherKept, Vec::new()));
            }
            Ok(_) => {}
        }
        let sha = file_sha256(&building).map_err(|e| unavailable(&building, e))?;
        if sha != sha256 {
            return Ok((Leftover::OtherKept, Vec::new()));
        }
        remove_if_there(&building)?;
        let sides = sides();
        sync_dir(&building);
        Ok((Leftover::Removed, sides))
    }

    /// Renames the committed file `from` to the path, which must still be
    /// free; `from` stays where it is when it cannot.
    fn rename_into_place(&self, from: &Path) -> Result<(), CopyError> {
        let appeared = |what: &Path| {
            CopyError::Refused(format!(
                "{} appeared while the copy ran; nothing was put in place",
                what.display()
            ))
        };
        let in_the_way = self.in_the_way();
        if !in_the_way.is_empty() {
            return Err(appeared(&in_the_way[0]));
        }
        // A rename that fails when a file is at the path, not a look
        // followed by a rename (C61(7)).
        #[cfg(any(test, feature = "testing"))]
        let renamed = if self.no_safe_rename {
            Err(NotRenamed::NoSafeRename(
                NoLink::Unsupported,
                std::io::Error::other("a test asked for it"),
            ))
        } else {
            rename_no_replace(from, &self.path)
        };
        #[cfg(not(any(test, feature = "testing")))]
        let renamed = rename_no_replace(from, &self.path);
        match renamed {
            Ok(()) => {}
            Err(NotRenamed::Exists) => return Err(appeared(&self.path)),
            Err(NotRenamed::NoSafeRename(why, e)) => {
                return Err(no_safe_rename(why, &e, from, &self.path));
            }
            // In place, by a hard link. Its other name is the caller's to
            // remove, with [`SqliteTarget::remove_copy_beside`], which
            // says so when it cannot (C64(5)).
            Err(NotRenamed::OldNameLeft) => {}
            Err(NotRenamed::Failed(e)) => {
                return Err(CopyError::Store(StoreError::Unavailable(format!(
                    "the copy could not be put in place at {}: {e}",
                    self.path.display()
                ))));
            }
        }
        sync_dir(&self.path);
        Ok(())
    }

    /// Gives the lock up.
    pub fn release(self) {
        drop(self);
    }
}

/// The lock is given up when the target is dropped, not only when its
/// file is closed (C65(4)): a lock of this kind lasts as long as any copy
/// of the open file, and a child process made meanwhile holds one until
/// it runs its program.
impl Drop for SqliteTarget {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
        }
    }
}

const BEGIN_IMPORT: &str = "BEGIN IMMEDIATE";
/// References are checked at the commit, so that tables are written in
/// any order.
const DEFER_REFERENCES: &str = "PRAGMA defer_foreign_keys = ON";
const CLEAR_EXTERNAL_IDS: &str = "DELETE FROM external_ids";
const CLEAR_USER_NUMBERS: &str = "DELETE FROM user_numbers";
const CLEAR_INSTALLATION: &str = "DELETE FROM installation";
const CLEAR_ROLES: &str = "DELETE FROM roles";
const CLEAR_ACCESS_REVISION: &str = "DELETE FROM access_revision";
const BROKEN_REFERENCES: &str = "PRAGMA foreign_key_check";
const COMMIT_IMPORT: &str = "COMMIT";
const ROLLBACK_IMPORT: &str = "ROLLBACK";

/// A new SQLite database being filled by a copy back, in one transaction
/// that [`SqliteImport::commit`] ends, at a name of its own beside the
/// database's place ([`SqliteTarget::publish`] puts it there).
pub struct SqliteImport {
    building: PathBuf,
    conn: Option<SqliteConnection>,
    committed: bool,
}

impl SqliteImport {
    fn conn(&mut self) -> &mut SqliteConnection {
        self.conn
            .as_mut()
            .expect("the connection lives until the import is committed")
    }

    /// Checks every reference and commits; the file is then synced and
    /// whole by itself (a rollback journal, removed by the commit). Not in
    /// place yet: [`SqliteTarget::publish`] does that.
    pub async fn commit(&mut self) -> Result<(), CopyError> {
        let conn = self.conn();
        let broken = sqlx::query(BROKEN_REFERENCES)
            .fetch_all(&mut *conn)
            .await
            .map_err(map_error)?;
        if let Some(row) = broken.first() {
            let table: String = row.try_get(0).map_err(map_error)?;
            return Err(CopyError::Refused(format!(
                "the source has {} rows that refer to a row it does not have, the first in \
                 `{table}`; nothing was committed",
                broken.len()
            )));
        }
        sqlx::query(COMMIT_IMPORT)
            .execute(&mut *conn)
            .await
            .map_err(map_error)?;
        if let Some(conn) = self.conn.take() {
            let _ = conn.close().await;
        }
        File::open(&self.building)
            .and_then(|file| file.sync_all())
            .map_err(|e| {
                CopyError::Store(StoreError::Unavailable(format!(
                    "{} cannot be synced: {e}",
                    self.building.display()
                )))
            })?;
        self.committed = true;
        Ok(())
    }

    /// The SHA-256 of the committed file, which the pending marker names.
    pub fn sha256(&self) -> Result<String, CopyError> {
        file_sha256(&self.building).map_err(|e| unavailable(&self.building, e))
    }

    /// Rolls back, closes, and removes the file being made.
    pub async fn abandon(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = sqlx::query(ROLLBACK_IMPORT).execute(&mut conn).await;
            let _ = conn.close().await;
        }
        let _ = remove_if_there(&self.building);
        for suffix in SIDE_FILES {
            let _ = remove_if_there(&beside(&self.building, suffix));
        }
        sync_dir(&self.building);
    }
}

impl Target for SqliteImport {
    async fn restart_former_users(&mut self, now: Millis) -> Result<(), CopyError> {
        sqlx::query(FORMER_USERS_COPIED)
            .bind(now)
            .execute(&mut *self.conn())
            .await
            .map_err(map_error)?;
        Ok(())
    }

    async fn import(
        &mut self,
        table: &'static TableSpec,
        mut from: mpsc::Receiver<Row>,
    ) -> Result<u64, CopyError> {
        let insert = ident::insert_values(table.name, &table.column_names())
            .ok_or_else(|| unquotable(table))?;
        let mut written = 0;
        while let Some(row) = from.recv().await {
            let mut query = ident::sqlite(&insert);
            for value in &row {
                query = match value {
                    Value::Null => query.bind(None::<i64>),
                    Value::Integer(n) => query.bind(*n),
                    Value::Flag(b) => query.bind(i64::from(*b)),
                    Value::Real(x) => query.bind(*x),
                    Value::Text(t) => query.bind(t.clone()),
                    Value::Bytes(b) => query.bind(b.clone()),
                };
            }
            written += query
                .execute(&mut *self.conn())
                .await
                .map_err(|e| match &e {
                    sqlx::Error::Database(db) if db.is_unique_violation() => {
                        CopyError::Refused(format!(
                            "table `{}`: two rows of the source have one key; nothing was \
                             committed",
                            table.name
                        ))
                    }
                    _ => CopyError::Store(map_error(e)),
                })?
                .rows_affected();
        }
        Ok(written)
    }

    async fn digest(&mut self, table: &'static TableSpec) -> Result<Digest, CopyError> {
        let select = ident::select_ordered(table.name, &table.column_names(), table.key)
            .ok_or_else(|| unquotable(table))?;
        let mut digester = Digester::new();
        let mut rows = ident::sqlite(&select).fetch(self.conn());
        while let Some(row) = rows.try_next().await.map_err(map_error)? {
            digester.add(&read_values(table, &row)?);
        }
        Ok(digester.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// C61(7): the rename puts the file in place only where nothing is;
    /// what is there stays as it was, and so does the file to move.
    #[test]
    fn the_rename_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("hub.db.copying");
        let to = dir.path().join("hub.db");
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"there before").unwrap();
        let e = rename_no_replace(&from, &to).unwrap_err();
        assert!(matches!(e, NotRenamed::Exists), "{e:?}");
        assert_eq!(std::fs::read(&to).unwrap(), b"there before");
        assert_eq!(std::fs::read(&from).unwrap(), b"new");
        std::fs::remove_file(&to).unwrap();
        rename_no_replace(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
    }

    /// C61(7), C63(4): the rename by a hard link, for a file system
    /// without a rename that replaces nothing, replaces nothing either,
    /// and leaves no second name of the file it put in place.
    #[test]
    fn the_rename_by_a_hard_link_replaces_nothing_and_removes_the_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("hub.db.copying");
        let to = dir.path().join("hub.db");
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"there before").unwrap();
        let e = link_then_unlink(&from, &to).unwrap_err();
        assert!(matches!(e, NotRenamed::Exists), "{e:?}");
        assert_eq!(std::fs::read(&to).unwrap(), b"there before");
        assert_eq!(std::fs::read(&from).unwrap(), b"new");
        std::fs::remove_file(&to).unwrap();
        link_then_unlink(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
        assert_eq!(std::fs::metadata(&to).unwrap().nlink(), 1);
    }

    /// C63(4), C64(3): a link the file system does not make is told from
    /// one that is not permitted, and both from other failures; `EPERM`
    /// is not taken for a file system without hard links, and its message
    /// names both causes with the system's error. The place that cannot
    /// take a file safely answers with an error of its own kind and keeps
    /// the file beside it.
    #[test]
    fn a_file_system_without_a_safe_rename_is_named_and_keeps_the_file_beside() {
        use rustix::io::Errno;
        for errno in [Errno::OPNOTSUPP, Errno::NOSYS] {
            assert_eq!(no_link(&errno.into()), Some(NoLink::Unsupported));
        }
        assert_eq!(no_link(&Errno::PERM.into()), Some(NoLink::NotPermitted));
        for errno in [
            Errno::NOENT,
            Errno::IO,
            Errno::NOSPC,
            Errno::ACCESS,
            Errno::MLINK,
        ] {
            assert_eq!(no_link(&errno.into()), None, "{errno:?}");
        }
        let (from, to) = (Path::new("/d/hub.db.copying"), Path::new("/d/hub.db"));
        let e: std::io::Error = Errno::PERM.into();
        let said = no_safe_rename(NoLink::NotPermitted, &e, from, to).to_string();
        assert!(said.contains(&e.to_string()), "{said}");
        assert!(said.contains("makes no hard links, or the host"), "{said}");
        assert!(said.contains("another owner"), "{said}");
        let e: std::io::Error = Errno::OPNOTSUPP.into();
        let said = no_safe_rename(NoLink::Unsupported, &e, from, to).to_string();
        assert!(said.contains(&e.to_string()), "{said}");
        assert!(!said.contains("another owner"), "{said}");

        let dir = tempfile::tempdir().unwrap();
        let mut target = SqliteStore::lock_target(&dir.path().join("hub.db")).unwrap();
        target.without_safe_rename();
        std::fs::write(target.beside(), b"the copy's file").unwrap();
        let sha = file_sha256(&target.beside()).unwrap();
        let e = target.put_in_place_from_beside(&sha).unwrap_err();
        assert!(matches!(e, CopyError::NoSafeRename(_)), "{e}");
        assert!(!target.path().exists());
        assert_eq!(std::fs::read(target.beside()).unwrap(), b"the copy's file");
        target.release();
    }

    /// C64(4): the file beside the place is removed only when it is the
    /// copy's, by its digest, with its side files; another file, or
    /// something that is not a file, is left. A second name of the
    /// database in place is the copy's file.
    #[test]
    fn only_the_copy_s_file_beside_the_place_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let target = SqliteStore::lock_target(&dir.path().join("hub.db")).unwrap();
        std::fs::write(target.path(), b"the copy's file").unwrap();
        let sha = file_sha256(target.path()).unwrap();
        assert_eq!(target.remove_copy_beside(&sha).unwrap(), Leftover::None);
        // C65(3): side files without their database go.
        let journal = beside(&target.beside(), "-journal");
        std::fs::write(&journal, b"").unwrap();
        assert_eq!(target.remove_copy_beside(&sha).unwrap(), Leftover::None);
        assert!(!journal.exists());
        // Another file is left, with its side files.
        std::fs::write(target.beside(), b"another file").unwrap();
        std::fs::write(&journal, b"another's").unwrap();
        assert_eq!(
            target.remove_copy_beside(&sha).unwrap(),
            Leftover::OtherKept
        );
        assert_eq!(std::fs::read(target.beside()).unwrap(), b"another file");
        assert_eq!(std::fs::read(&journal).unwrap(), b"another's");
        std::fs::remove_file(&journal).unwrap();
        std::fs::remove_file(target.beside()).unwrap();
        std::fs::create_dir(target.beside()).unwrap();
        assert_eq!(
            target.remove_copy_beside(&sha).unwrap(),
            Leftover::OtherKept
        );
        std::fs::remove_dir(target.beside()).unwrap();
        // The second name a rename by a hard link left.
        std::fs::hard_link(target.path(), target.beside()).unwrap();
        std::fs::write(beside(&target.beside(), "-journal"), b"").unwrap();
        assert_eq!(target.remove_copy_beside(&sha).unwrap(), Leftover::Removed);
        assert!(!target.beside().exists());
        assert!(!beside(&target.beside(), "-journal").exists());
        assert_eq!(std::fs::read(target.path()).unwrap(), b"the copy's file");
        assert_eq!(std::fs::metadata(target.path()).unwrap().nlink(), 1);
        // C67(1): a side file that cannot be removed (here a directory of
        // its name) is an error to the one, and left and named by the
        // other, without and with the copy's file.
        let wal = beside(&target.beside(), "-wal");
        std::fs::create_dir(&wal).unwrap();
        for with_file in [false, true] {
            if with_file {
                std::fs::hard_link(target.path(), target.beside()).unwrap();
            }
            let (left, sides) = target.remove_copy_beside_leaving(&sha).unwrap();
            let expected = if with_file {
                Leftover::Removed
            } else {
                Leftover::None
            };
            assert_eq!(left, expected);
            assert_eq!(sides.len(), 1, "{sides:?}");
            assert_eq!(sides[0].path, wal);
            assert!(sides[0].why.contains("cannot be removed"), "{sides:?}");
            assert!(!target.beside().exists());
            assert!(wal.is_dir());
            let e = target.remove_copy_beside(&sha).unwrap_err();
            assert!(e.to_string().contains("cannot be removed"), "{e}");
        }
        std::fs::remove_dir(&wal).unwrap();
        target.release();
    }

    /// C65(4): a target that is dropped gives its lock up, while another
    /// descriptor of the same open file, as a child process made meanwhile
    /// has, is still open.
    #[test]
    fn a_dropped_target_gives_its_lock_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let target = SqliteStore::lock_target(&path).unwrap();
        let second = target.lock.as_ref().unwrap().try_clone().unwrap();
        assert!(matches!(
            SqliteStore::lock_target(&path),
            Err(CopyError::InUse(_))
        ));
        drop(target);
        SqliteStore::lock_target(&path).unwrap().release();
        drop(second);
    }

    /// C63(6): a lock file that is there with another mode, as an earlier
    /// build made it, is made private when it is opened.
    #[test]
    fn a_lock_file_that_exists_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("hub.db.lock");
        std::fs::write(&lock, b"").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
        let target = SqliteStore::lock_target(&dir.path().join("hub.db")).unwrap();
        assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o7777, 0o600);
        target.release();
    }

    /// C61(5): the new database is private, and its directory's owner's,
    /// whoever makes it. The hand-over to another owner needs root.
    #[test]
    fn the_new_file_is_private_and_the_directory_owner_s() {
        let dir = tempfile::tempdir().unwrap();
        let root = rustix::process::geteuid().is_root();
        if root {
            std::os::unix::fs::chown(dir.path(), Some(65534), Some(65534)).unwrap();
        }
        let file = dir.path().join("hub.db.copying");
        make_private_file(&file).unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let owner = std::fs::metadata(dir.path()).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (owner.uid(), owner.gid()));
        if !root {
            eprintln!("skipped in part: the hand-over to another owner needs root");
        }
    }

    /// C62(4): the lock file a copy back makes is private and its
    /// directory's owner's, as the new database is.
    #[test]
    fn the_lock_file_is_private_and_the_directory_owner_s() {
        let dir = tempfile::tempdir().unwrap();
        let root = rustix::process::geteuid().is_root();
        if root {
            std::os::unix::fs::chown(dir.path(), Some(65534), Some(65534)).unwrap();
        }
        let target = SqliteStore::lock_target(&dir.path().join("hub.db")).unwrap();
        let meta = std::fs::metadata(dir.path().join("hub.db.lock")).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let owner = std::fs::metadata(dir.path()).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (owner.uid(), owner.gid()));
        target.release();
        if !root {
            eprintln!("skipped in part: the hand-over to another owner needs root");
        }
    }

    /// C62(2): the file beside the place is put in place only when its
    /// SHA-256 is the marker's, and never over a file at the place.
    #[test]
    fn a_file_beside_is_put_in_place_only_with_its_digest() {
        let dir = tempfile::tempdir().unwrap();
        let target = SqliteStore::lock_target(&dir.path().join("hub.db")).unwrap();
        let sha = |text: &[u8]| {
            let file = dir.path().join("probe");
            std::fs::write(&file, text).unwrap();
            let sha = file_sha256(&file).unwrap();
            std::fs::remove_file(&file).unwrap();
            sha
        };
        let made = sha(b"the copy's file");
        assert_eq!(
            target.put_in_place_from_beside(&made).unwrap(),
            Beside::Missing
        );
        std::fs::write(target.beside(), b"another file").unwrap();
        assert_eq!(
            target.put_in_place_from_beside(&made).unwrap(),
            Beside::Other
        );
        assert!(!target.path().exists());
        std::fs::write(target.beside(), b"the copy's file").unwrap();
        std::fs::write(target.path(), b"there before").unwrap();
        assert!(target.put_in_place_from_beside(&made).is_err());
        assert_eq!(std::fs::read(target.path()).unwrap(), b"there before");
        assert!(target.beside().exists());
        std::fs::remove_file(target.path()).unwrap();
        assert_eq!(
            target.put_in_place_from_beside(&made).unwrap(),
            Beside::Placed
        );
        assert_eq!(std::fs::read(target.path()).unwrap(), b"the copy's file");
        assert!(!target.beside().exists());
        target.release();
    }
}
