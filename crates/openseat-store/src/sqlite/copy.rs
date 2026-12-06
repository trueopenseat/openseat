//! The SQLite side of a copy between databases (stage 5, piece 5.1-D1):
//! a database read for a copy, which nothing writes meanwhile.
//!
//! [`SqliteStore::export`] takes the lock that a Hub holds on the file, so
//! that no Hub opens it during the copy, and opens it read-only: immutable
//! when it has no write-ahead log, as `check` does, so that the copy
//! leaves no file beside it. The main file and the write-ahead log are
//! hashed when it is opened, and again by [`SqliteExport::finish`]: they
//! must not have changed.

use super::{SqliteStore, lock_for_this_process, map_error, options_for_check};
use crate::copy::{
    ColumnKind, CopyError, Digest, Digester, Row, Source, TableSpec, Value, differences,
    flag_refusal, refusal,
};
use crate::ident;
use crate::repo::StoreError;
use futures_util::TryStreamExt;
use sha2::{Digest as _, Sha256};
use sqlx::Connection as _;
use sqlx::Row as _;
use sqlx::sqlite::{SqliteConnection, SqlitePoolOptions, SqliteRow};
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
        let lock = lock_for_this_process(path).map_err(|e| match e {
            StoreError::Unavailable(why) if why.contains("another process") => {
                CopyError::InUse(format!(
                    "a Hub has the database {} open: stop it, then copy",
                    path.display()
                ))
            }
            other => CopyError::Store(other),
        })?;
        let before = file_hashes(path)?;
        let options = options_for_check(path).map_err(CopyError::Refused)?;
        // The catalogue first, through a pool of its own.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .map_err(map_error)?;
        let described = super::schema::describe(&pool).await;
        pool.close().await;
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
    if let Some(why) = refusal(table, &values) {
        return Err(CopyError::Refused(why));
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
