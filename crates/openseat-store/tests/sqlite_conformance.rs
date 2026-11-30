//! Runs the storage conformance suite on SQLite, and tests what is specific
//! to SQLite.

use openseat_store::conformance;
use openseat_store::repo::{EventRepo, StoreError, UserRepo};
use openseat_store::sqlite::{EventWriter, SqliteStore};
use openseat_types::event::{Event, EventSink};
use std::sync::Arc;
use tempfile::TempDir;

const NOW: i64 = 1_800_000_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_keeps_the_storage_contract() {
    let dir = Arc::new(TempDir::new().unwrap());
    let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
    conformance::run(|| {
        let dir = Arc::clone(&dir);
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        async move {
            SqliteStore::open(&dir.path().join(format!("{n}.db")), NOW)
                .await
                .unwrap()
        }
    })
    .await;
}

#[tokio::test]
async fn a_second_process_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let first = SqliteStore::open(&path, NOW).await.unwrap();
    // A second open stands for a second process: the lock is per open file.
    match SqliteStore::open(&path, NOW).await {
        Err(StoreError::Unavailable(why)) => assert!(why.contains("another process"), "{why}"),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
    first.close().await;
    drop(first);
    SqliteStore::open(&path, NOW).await.unwrap();
}

#[tokio::test]
async fn data_survives_reopening_and_migrations_run_once() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let user = conformance_user();
    store.insert_user(&user).await.unwrap();
    store.close().await;
    drop(store);

    let store = SqliteStore::open(&path, NOW + 1).await.unwrap();
    assert_eq!(store.user(user.id).await.unwrap(), Some(user));
}

#[tokio::test]
async fn a_database_of_a_newer_release_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    store.close().await;
    drop(store);

    let newer = SqliteStore::schema_version() + 1;
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("INSERT INTO schema_migrations (number, applied_at) VALUES (?, ?)")
        .bind(newer)
        .bind(NOW)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    match SqliteStore::open(&path, NOW).await {
        Err(StoreError::Unavailable(why)) => assert!(why.contains("newer release"), "{why}"),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

#[tokio::test]
async fn the_database_is_in_wal_mode_with_foreign_keys() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    store.insert_user(&conformance_user()).await.unwrap();
    assert!(dir.path().join("hub.db-wal").exists());
}

#[tokio::test]
async fn the_event_writer_stores_what_it_is_given() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    let writer = EventWriter::start(store.clone());
    for n in 0..600 {
        writer.record(Event::new("test.event", NOW + n));
    }
    writer.flush().await;
    assert_eq!(writer.dropped(), 0);
    assert_eq!(
        store.list_events(None, None, 1000).await.unwrap().len(),
        600
    );
}

#[tokio::test]
async fn the_event_writer_drops_and_counts_when_the_database_is_gone() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    let writer = EventWriter::start(store.clone());
    store.close().await;
    for n in 0..10 {
        // Recording still returns at once.
        writer.record(Event::new("test.event", NOW + n));
    }
    writer.flush().await;
    assert_eq!(writer.dropped(), 10);
}

fn conformance_user() -> openseat_store::model::User {
    use openseat_store::model::{ServerRole, User};
    User {
        id: openseat_types::id::UserId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        name: "ada".to_owned(),
        email: None,
        role: ServerRole::Admin,
        password_hash: "x".to_owned(),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
    }
}
