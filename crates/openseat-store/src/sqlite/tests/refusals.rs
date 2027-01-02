//! The store's errors for what SQLite refuses.

use sqlx::Connection;

use super::*;

/// What SQLite refuses is told apart by its codes: each refusal is
/// made to happen here, by the SQLite that is built in.
#[tokio::test]
async fn what_sqlite_refuses_is_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("refused.db"))
        .create_if_missing(true)
        .busy_timeout(Duration::ZERO);
    let mut conn = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT UNIQUE);
         CREATE TABLE b (a INTEGER REFERENCES a (id), filler BLOB);
         INSERT INTO a (id, name) VALUES (1, 'one')",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    async fn refused(conn: &mut sqlx::SqliteConnection, sql: &'static str) -> StoreError {
        map_error(sqlx::query(sql).execute(conn).await.unwrap_err())
    }
    let why = |e: StoreError| match e {
        StoreError::Unavailable(why) => why,
        other => panic!("{other:?}"),
    };
    for same in [
        "INSERT INTO a (id, name) VALUES (2, 'one')",
        "INSERT INTO a (id, name) VALUES (1, 'two')",
    ] {
        let e = refused(&mut conn, same).await;
        assert!(matches!(e, StoreError::NameTaken), "{e:?}");
    }
    let e = refused(&mut conn, "INSERT INTO b (a) VALUES (9)").await;
    assert!(matches!(e, StoreError::InUse), "{e:?}");

    // Another connection writes: busy.
    let mut other = sqlx::SqliteConnection::connect_with(&options)
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut other)
        .await
        .unwrap();
    let busy = why(refused(&mut conn, "INSERT INTO a (id) VALUES (3)").await);
    assert!(busy.contains("(SQLite code 5)"), "{busy}");
    other.close().await.unwrap();

    // No room for more pages, and a connection that only reads.
    sqlx::query("PRAGMA max_page_count = 1")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    let e = refused(
        &mut conn,
        "INSERT INTO b (filler) VALUES (zeroblob(100000))",
    )
    .await;
    assert!(matches!(e, StoreError::NoSpace), "{e:?}");
    let mut reader = sqlx::SqliteConnection::connect_with(&options.read_only(true))
        .await
        .unwrap();
    let only_read = why(refused(&mut reader, "DELETE FROM b").await);
    assert!(only_read.contains("(SQLite code 8)"), "{only_read}");
}
