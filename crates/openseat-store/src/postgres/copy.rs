//! The Postgres side of a copy between databases (stage 5, piece 5.1-D1;
//! C30, C50): one transaction that writes every table.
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
    ColumnKind, CopyError, Digest, Digester, Row, TableSpec, Target, Value, differences,
};
use crate::ident;
use crate::repo::StoreError;
use futures_util::TryStreamExt;
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{Connection, Row as _};
use tokio::sync::mpsc;

/// Sessions are read-only by default (C58(4)); the copy's transaction
/// asks to write.
const BEGIN: &str = "BEGIN READ WRITE";
/// A copy may take longer than a request (C50).
const NO_STATEMENT_TIMEOUT: &str = "SET LOCAL statement_timeout = 0";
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
        if self.inner.fence.server_check().is_none() {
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
        for statement in [BEGIN, NO_STATEMENT_TIMEOUT, DEFER_REFERENCES] {
            sql(statement).execute(&mut *conn).await.map_err(failed)?;
        }
        import.refuse_rows().await?;
        let conn = import.conn();
        for statement in [CLEAR_EXTERNAL_IDS, CLEAR_USER_NUMBERS, CLEAR_INSTALLATION] {
            sql(statement).execute(&mut *conn).await.map_err(failed)?;
        }
        Ok(import)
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
                "external_ids" | "user_numbers" | "installation" => 1,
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
        match read_lease_for_commit(&store.inner.fence, conn).await {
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
        committed.map(|_| ()).map_err(|e| match e {
            sqlx::Error::Database(_) => failed(e),
            other => CopyError::Store(StoreError::Unavailable(format!(
                "outcome unknown: {other} while the commit was under way. The target has rows \
                 if the copy committed, and none if it did not"
            ))),
        })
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
        let select = ident::select_ordered(table.name, &table.column_names(), table.key)
            .ok_or_else(|| unquotable(table))?;
        let mut digester = Digester::new();
        let mut rows = ident::pg(&select).fetch(self.conn());
        while let Some(row) = rows.try_next().await.map_err(failed)? {
            digester.add(&read_row(table, &row).map_err(failed)?);
        }
        Ok(digester.finish())
    }
}
