//! The Postgres side of a copy between databases (stage 5, pieces 5.1-D1
//! and 5.1-D2; C30, C50, C51): one transaction that writes every table
//! ([`PgImport`]), or, for the copy back to SQLite, one `REPEATABLE READ`
//! transaction that only reads ([`PgExport`]).
//!
//! The copy is the one writer of the store outside its repositories, and
//! it keeps their rule (C56, C57(1)): it begins only while this store
//! holds the `hub` lease and its local deadline has not passed, and its
//! `COMMIT` follows the read of the lease row that every writing
//! transaction ends with. A target is filled by nobody but the copy: the
//! caller takes its `hub` lease first, so that no Hub starts on it until
//! the copy has committed or rolled back. `tests/write_fence.rs` names
//! this file and checks both steps.

use super::leases::{HUB_LEASE, not_held_on_the_server, read_lease_for_commit};
use super::{PgStore, map_error, sql};
use crate::copy::{
    ColumnKind, CopyError, Digest, Digester, FORMER_USERS_COPIED, Row, Source, TableSpec, Target,
    Value, differences,
};
use crate::ident;
use crate::model::Millis;
use futures_util::TryStreamExt;
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{Connection, Row as _};
use tokio::sync::mpsc;

/// How many members of a cluster the target has that are not ended.
const LIVE_MEMBERS: &str = "SELECT count(*) AS n FROM nodes WHERE ended_at IS NULL";

/// Sessions are read-only by default (C58(4)); the copy's transaction
/// asks to write.
const BEGIN: &str = "BEGIN READ WRITE";
/// A copy may take longer than a request (C50).
const NO_STATEMENT_TIMEOUT: &str = "SET LOCAL statement_timeout = 0";
/// The transaction waits, idle, while the source's side of a large table
/// is read and digested; the sessions' idle limit (60 s) would end it
/// (C59(8)). The commit sets the 2 s of a stalled writer again before it
/// reads the lease (C58(1)).
const NO_IDLE_LIMIT: &str = "SET LOCAL idle_in_transaction_session_timeout = 0";
/// References are checked at the end, so that tables are written in any
/// order (every reference of the schema is deferrable).
const DEFER_REFERENCES: &str = "SET CONSTRAINTS ALL DEFERRED";
const CHECK_REFERENCES: &str = "SET CONSTRAINTS ALL IMMEDIATE";
const COMMIT: &str = "COMMIT";
const ROLLBACK: &str = "ROLLBACK";
/// Leases other than the `hub` lease: a database a Hub has worked on.
const OTHER_LEASES: &str = "SELECT count(*) AS n FROM leases WHERE name <> $1";
const EXTERNAL_IDS: &str = r#"SELECT "only", last FROM external_ids"#;
const USER_NUMBERS: &str = "SELECT last FROM user_numbers";
/// The rows the target's migrations made, which the source's replace: the
/// two counters at their first value, and the target's own installation
/// id.
const CLEAR_EXTERNAL_IDS: &str = "DELETE FROM external_ids";
const CLEAR_USER_NUMBERS: &str = "DELETE FROM user_numbers";
const CLEAR_INSTALLATION: &str = "DELETE FROM installation";
const CLEAR_ROLES: &str = "DELETE FROM roles";
const CLEAR_ACCESS_REVISION: &str = "DELETE FROM access_revision";

/// The copy back reads every table in one snapshot, and writes nothing
/// (C51).
const BEGIN_SNAPSHOT: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";
const END_SNAPSHOT: &str = "ROLLBACK";

/// How many rows one insert writes.
const BATCH: usize = 1000;

/// A Postgres schema being filled by a copy, in one transaction that
/// [`PgImport::commit`] ends. Dropped without it, the connection is
/// closed, and the server rolls the transaction back.
pub struct PgImport {
    store: PgStore,
    conn: Option<PgConnection>,
}

fn failed(e: sqlx::Error) -> CopyError {
    CopyError::Store(map_error(e))
}

impl PgStore {
    /// Begins the transaction of a copy into this schema, which must hold
    /// no rows: the counters at their first value, the installation's id
    /// and the `hub` lease aside, which the copy replaces or keeps. The
    /// caller holds the `hub` lease ([`PgStore::hold_hub`]); without it
    /// nothing begins.
    pub async fn begin_import(&self) -> Result<PgImport, CopyError> {
        if self.fence.server_check().is_none() {
            return Err(CopyError::Refused(format!(
                "the copy does not hold the target's `{HUB_LEASE}` lease"
            )));
        }
        let found = differences(&self.schema().await?);
        if !found.is_empty() {
            return Err(CopyError::Refused(format!(
                "the PostgreSQL schema's tables are not those this release copies: {}",
                found.join("; ")
            )));
        }
        // No transaction is begun once the lease's local deadline has
        // passed (C56).
        self.fence()?;
        let conn = self.lease_connection().await?;
        let mut import = PgImport {
            store: self.clone(),
            conn: Some(conn),
        };
        let conn = import.conn();
        for statement in [BEGIN, NO_STATEMENT_TIMEOUT, NO_IDLE_LIMIT, DEFER_REFERENCES] {
            sql(statement).execute(&mut *conn).await.map_err(failed)?;
        }
        import.refuse_rows().await?;
        let conn = import.conn();
        for statement in [
            CLEAR_EXTERNAL_IDS,
            CLEAR_USER_NUMBERS,
            CLEAR_INSTALLATION,
            CLEAR_ROLES,
            CLEAR_ACCESS_REVISION,
        ] {
            sql(statement).execute(&mut *conn).await.map_err(failed)?;
        }
        Ok(import)
    }
}

/// What a failed `COMMIT` means. The server's refusal is an answer:
/// nothing was committed. Any other failure (the connection lost, the
/// answer not read) leaves the outcome unknown (C59(2)): the server may
/// have committed before the answer was lost.
fn commit_failed(e: sqlx::Error) -> CopyError {
    match e {
        sqlx::Error::Database(_) => failed(e),
        other => {
            let why = map_error(other);
            tracing::warn!("the copy's commit has no answer: {why}");
            CopyError::Unknown(format!(
                "the answer to the copy's commit was lost ({}): the copy may have committed, \
                 or not",
                crate::repo::composed_cause(&why.to_string())
            ))
        }
    }
}

impl PgImport {
    fn conn(&mut self) -> &mut PgConnection {
        self.conn
            .as_mut()
            .expect("the connection lives until the import ends")
    }

    /// Refuses a target that holds rows: any table but the counters at
    /// their first value, one installation id and the `hub` lease.
    async fn refuse_rows(&mut self) -> Result<(), CopyError> {
        let conn = self.conn();
        let not_empty = |what: String| {
            CopyError::Refused(format!(
                "the target is not empty: {what}. A copy goes into a schema with no rows; \
                 give it a new schema, or empty this one"
            ))
        };
        for table in crate::copy::TABLES {
            let count = ident::count_rows(table.name).ok_or_else(|| {
                CopyError::Refused(format!("table `{}`: its name cannot be quoted", table.name))
            })?;
            let rows: i64 = ident::pg(&count)
                .fetch_one(&mut *conn)
                .await
                .map_err(failed)?
                .try_get("n")
                .map_err(failed)?;
            let allowed = match table.name {
                "external_ids" | "user_numbers" | "installation" | "access_revision" => 1,
                // The ten roles the target's own migrations made.
                "roles" => 10,
                _ => 0,
            };
            if rows > allowed {
                return Err(not_empty(format!("`{}` has {rows} rows", table.name)));
            }
        }
        let other: i64 = sql(OTHER_LEASES)
            .bind(HUB_LEASE)
            .fetch_one(&mut *conn)
            .await
            .map_err(failed)?
            .try_get("n")
            .map_err(failed)?;
        if other > 0 {
            return Err(not_empty(format!("`leases` has {other} rows of a Hub")));
        }
        let members: i64 = sql(LIVE_MEMBERS)
            .fetch_one(&mut *conn)
            .await
            .map_err(failed)?
            .try_get("n")
            .map_err(failed)?;
        if members > 0 {
            return Err(CopyError::Refused(format!(
                "the target has {members} nodes that are not ended: a copy does not go into a \
                 database that Hubs use. Stop them, or give the copy a new schema"
            )));
        }
        let external: Vec<(i64, i64)> = sql(EXTERNAL_IDS)
            .fetch_all(&mut *conn)
            .await
            .map_err(failed)?
            .iter()
            .map(|row| Ok((row.try_get("only")?, row.try_get("last")?)))
            .collect::<Result<_, sqlx::Error>>()
            .map_err(failed)?;
        if !(external.is_empty() || external == [(1, 0)]) {
            return Err(not_empty("`external_ids` has given numbers".to_owned()));
        }
        let numbers: Vec<i64> = sql(USER_NUMBERS)
            .fetch_all(&mut *conn)
            .await
            .map_err(failed)?
            .iter()
            .map(|row| row.try_get("last"))
            .collect::<Result<_, sqlx::Error>>()
            .map_err(failed)?;
        if !(numbers.is_empty() || numbers == [0]) {
            return Err(not_empty("`user_numbers` has given numbers".to_owned()));
        }
        Ok(())
    }

    /// Ends the transaction: references are checked, and the `COMMIT`
    /// follows the read of the lease row that ends every writing
    /// transaction (C57(1)). Nothing is committed once the lease is lost.
    pub async fn commit(mut self) -> Result<(), CopyError> {
        let store = self.store.clone();
        let conn = self.conn();
        if let Err(e) = sql(CHECK_REFERENCES).execute(&mut *conn).await {
            let refused = match &e {
                sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                    CopyError::Refused(format!(
                        "the source has a row that refers to a row it does not have ({}); \
                         nothing was committed",
                        db.constraint().unwrap_or("a reference")
                    ))
                }
                _ => failed(e),
            };
            self.rollback().await;
            return Err(refused);
        }
        // Nor is a commit sent once the local deadline has passed (C56).
        if let Err(e) = store.fence() {
            self.rollback().await;
            return Err(e.into());
        }
        let conn = self.conn();
        match read_lease_for_commit(&store.fence, conn).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                self.rollback().await;
                return Err(CopyError::Store(not_held_on_the_server()));
            }
            Ok(None) => {
                self.rollback().await;
                return Err(CopyError::Refused(format!(
                    "the copy no longer holds the target's `{HUB_LEASE}` lease; nothing was \
                     committed"
                )));
            }
            Err(e) => {
                self.rollback().await;
                return Err(failed(e));
            }
        }
        let mut conn = self.conn.take().expect("the connection is there");
        let committed = sql(COMMIT).execute(&mut conn).await;
        let _ = conn.close().await;
        committed.map(|_| ()).map_err(commit_failed)
    }

    /// Rolls the transaction back and closes the connection.
    pub async fn rollback(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = sql(ROLLBACK).execute(&mut conn).await;
            let _ = conn.close().await;
        }
    }
}

/// The values of a batch of rows, one array per column, bound in order.
fn insert_batch<'q>(
    statement: &'q ident::Built,
    table: &TableSpec,
    rows: &[Row],
) -> super::Query<'q> {
    let mut query = ident::pg(statement);
    for (at, column) in table.columns.iter().enumerate() {
        let values = rows.iter().map(|row| row.get(at).unwrap_or(&Value::Null));
        query = match column.kind {
            ColumnKind::Integer => query.bind(
                values
                    .map(|v| match v {
                        Value::Integer(n) => Some(*n),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            ColumnKind::Flag => query.bind(
                values
                    .map(|v| match v {
                        Value::Flag(b) => Some(*b),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            ColumnKind::Real => query.bind(
                values
                    .map(|v| match v {
                        Value::Real(x) => Some(*x),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            ColumnKind::Text => query.bind(
                values
                    .map(|v| match v {
                        Value::Text(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            ColumnKind::Bytes => query.bind(
                values
                    .map(|v| match v {
                        Value::Bytes(b) => Some(b.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
            ),
        };
    }
    query
}

/// One row read back by the names of `table`'s columns.
fn read_row(table: &TableSpec, row: &PgRow) -> Result<Row, sqlx::Error> {
    table
        .columns
        .iter()
        .map(|column| {
            let name = column.name;
            Ok(match column.kind {
                ColumnKind::Integer => row
                    .try_get::<Option<i64>, _>(name)?
                    .map_or(Value::Null, Value::Integer),
                ColumnKind::Flag => row
                    .try_get::<Option<bool>, _>(name)?
                    .map_or(Value::Null, Value::Flag),
                ColumnKind::Real => row
                    .try_get::<Option<f64>, _>(name)?
                    .map_or(Value::Null, Value::Real),
                ColumnKind::Text => row
                    .try_get::<Option<String>, _>(name)?
                    .map_or(Value::Null, Value::Text),
                ColumnKind::Bytes => row
                    .try_get::<Option<Vec<u8>>, _>(name)?
                    .map_or(Value::Null, Value::Bytes),
            })
        })
        .collect()
}

fn unquotable(table: &TableSpec) -> CopyError {
    CopyError::Refused(format!(
        "table `{}`: a name of the list cannot be quoted",
        table.name
    ))
}

impl Target for PgImport {
    async fn restart_former_users(&mut self, now: Millis) -> Result<(), CopyError> {
        sql(FORMER_USERS_COPIED)
            .bind(now)
            .execute(&mut *self.conn())
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn import(
        &mut self,
        table: &'static TableSpec,
        mut from: mpsc::Receiver<Row>,
    ) -> Result<u64, CopyError> {
        let columns: Vec<(&str, &str)> = table
            .columns
            .iter()
            .map(|c| (c.name, c.kind.pg_array()))
            .collect();
        let insert = ident::insert_unnest(table.name, &columns).ok_or_else(|| unquotable(table))?;
        let mut written = 0;
        let mut batch = Vec::with_capacity(BATCH);
        loop {
            let next = from.recv().await;
            let end = next.is_none();
            if let Some(row) = next {
                batch.push(row);
            }
            if batch.len() >= BATCH || (end && !batch.is_empty()) {
                let rows = insert_batch(&insert, table, &batch)
                    .execute(&mut *self.conn())
                    .await
                    .map_err(|e| match &e {
                        sqlx::Error::Database(db) if db.is_unique_violation() => {
                            CopyError::Refused(format!(
                                "table `{}`: two rows of the source have one key ({}); \
                                 nothing was committed",
                                table.name,
                                db.constraint().unwrap_or("a unique key")
                            ))
                        }
                        _ => failed(e),
                    })?
                    .rows_affected();
                written += rows;
                batch.clear();
            }
            if end {
                return Ok(written);
            }
        }
    }

    async fn digest(&mut self, table: &'static TableSpec) -> Result<Digest, CopyError> {
        digest_on(self.conn(), table).await
    }
}

/// A Postgres schema read for a copy back to SQLite (stage 5, piece
/// 5.1-D2; C51): one `REPEATABLE READ`, read-only transaction, so that
/// every table and its digest are read in one snapshot. The caller holds
/// the `hub` lease, so that no Hub writes meanwhile.
pub struct PgExport {
    conn: Option<PgConnection>,
    schema_version: i64,
    installation_id: String,
}

impl PgStore {
    /// Begins the read of a copy back from this schema, whose tables and
    /// columns must be those of [`crate::copy::TABLES`]. The caller holds
    /// the `hub` lease ([`PgStore::hold_hub`]); without it nothing begins.
    pub async fn begin_export(&self) -> Result<PgExport, CopyError> {
        if self.fence.server_check().is_none() {
            return Err(CopyError::Refused(format!(
                "the copy does not hold the source's `{HUB_LEASE}` lease"
            )));
        }
        let found = differences(&self.schema().await?);
        if !found.is_empty() {
            return Err(CopyError::Refused(format!(
                "the PostgreSQL schema's tables are not those this release copies: {}",
                found.join("; ")
            )));
        }
        let conn = self.lease_connection().await?;
        let mut export = PgExport {
            conn: Some(conn),
            schema_version: 0,
            installation_id: String::new(),
        };
        let opened = async {
            let conn = export.conn();
            for statement in [BEGIN_SNAPSHOT, NO_STATEMENT_TIMEOUT, NO_IDLE_LIMIT] {
                sql(statement).execute(&mut *conn).await.map_err(failed)?;
            }
            let version = super::migrate::applied(conn).await?.unwrap_or(0);
            let id = super::migrate::installation_id(conn).await?;
            Ok::<_, CopyError>((version, id))
        }
        .await;
        match opened {
            Ok((version, Some(id))) => {
                export.schema_version = version;
                export.installation_id = id;
                Ok(export)
            }
            Ok((_, None)) => {
                export.finish().await;
                Err(CopyError::Refused(
                    "the PostgreSQL schema holds no installation: there is nothing to copy"
                        .to_owned(),
                ))
            }
            Err(e) => {
                export.finish().await;
                Err(e)
            }
        }
    }
}

impl PgExport {
    fn conn(&mut self) -> &mut PgConnection {
        self.conn
            .as_mut()
            .expect("the connection lives until the export ends")
    }

    /// The number of the newest migration the schema has.
    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// The installation's id the schema holds.
    pub fn installation_id(&self) -> &str {
        &self.installation_id
    }

    /// Ends the read and closes the connection.
    pub async fn finish(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = sql(END_SNAPSHOT).execute(&mut conn).await;
            let _ = conn.close().await;
        }
    }
}

impl Source for PgExport {
    /// Every value of Postgres can be stored in SQLite: nothing is
    /// refused here (C51). The digest compares what was written.
    async fn export(
        &mut self,
        table: &'static TableSpec,
        to: mpsc::Sender<Row>,
    ) -> Result<u64, CopyError> {
        let select = ident::select_ordered(table.name, &table.column_names(), table.key)
            .ok_or_else(|| unquotable(table))?;
        let mut rows = ident::pg(&select).fetch(self.conn());
        let mut count = 0;
        while let Some(row) = rows.try_next().await.map_err(failed)? {
            let row = read_row(table, &row).map_err(failed)?;
            if to.send(row).await.is_err() {
                return Err(CopyError::Store(crate::repo::StoreError::Unavailable(
                    "the target stopped taking rows".to_owned(),
                )));
            }
            count += 1;
        }
        Ok(count)
    }

    async fn digest(&mut self, table: &'static TableSpec) -> Result<Digest, CopyError> {
        digest_on(self.conn(), table).await
    }
}

/// The digest of `table`, read in the order of its key on `conn`.
async fn digest_on(
    conn: &mut PgConnection,
    table: &'static TableSpec,
) -> Result<Digest, CopyError> {
    let select = ident::select_ordered(table.name, &table.column_names(), table.key)
        .ok_or_else(|| unquotable(table))?;
    let mut digester = Digester::new();
    let mut rows = ident::pg(&select).fetch(conn);
    while let Some(row) = rows.try_next().await.map_err(failed)? {
        digester.add(&read_row(table, &row).map_err(failed)?);
    }
    Ok(digester.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C59(2): a commit without an answer is unknown, never "nothing was
    /// committed"; the server's refusal is an answer.
    #[test]
    fn a_commit_without_an_answer_is_unknown() {
        let lost = commit_failed(sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset by peer at 192.0.2.1",
        )));
        let CopyError::Unknown(why) = lost else {
            panic!("{lost:?}");
        };
        assert!(why.contains("may have committed"), "{why}");
        assert!(!why.contains("192.0.2.1"), "{why}");
        assert!(!why.contains("nothing was committed"), "{why}");
        for other in [sqlx::Error::PoolClosed, sqlx::Error::WorkerCrashed] {
            assert!(matches!(commit_failed(other), CopyError::Unknown(_)));
        }
    }
}
