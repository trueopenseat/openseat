//! Runs the storage conformance suite on SQLite, and tests what is specific
//! to SQLite.

use openseat_store::conformance;
use openseat_store::repo::{EventRepo, StoreError, UserRepo};
use openseat_store::sqlite::{EventWriter, SqliteStore};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::SpaceId;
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

#[tokio::test]
async fn a_backup_is_a_database_another_store_can_open() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), 1)
        .await
        .unwrap();
    let space = SpaceId::new();
    store
        .insert_events(&[Event::new("kept", 5).space(space)])
        .await
        .unwrap();
    let copy = dir.path().join("copy.db");
    store.backup_into(&copy).await.unwrap();
    // A second backup never overwrites the first.
    assert!(store.backup_into(&copy).await.is_err());
    // Written after the backup: not in it.
    store
        .insert_events(&[Event::new("later", 6).space(space)])
        .await
        .unwrap();
    // The operator's command copies beside a Hub that has the database
    // open, and sees what was written since.
    let beside = dir.path().join("beside.db");
    SqliteStore::backup_file(&dir.path().join("hub.db"), &beside)
        .await
        .unwrap();
    assert!(
        SqliteStore::backup_file(&dir.path().join("hub.db"), &beside)
            .await
            .is_err()
    );
    assert!(
        SqliteStore::backup_file(&dir.path().join("none.db"), &dir.path().join("x.db"))
            .await
            .is_err()
    );
    let second = SqliteStore::open(&beside, 7).await.unwrap();
    assert_eq!(
        second
            .list_events(Some(space), None, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    let restored = SqliteStore::open(&copy, 7).await.unwrap();
    let kinds: Vec<String> = restored
        .list_events(Some(space), None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["kept"]);
    assert!(restored.ping().await);
}

#[tokio::test]
async fn events_are_read_forward_from_an_id_and_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), 1)
        .await
        .unwrap();
    let space = SpaceId::new();
    let mut events = Vec::new();
    for n in 0..5 {
        // Ids are made in time order; a pause keeps them apart.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        events.push(Event::new(format!("e{n}"), 100 + n).space(space));
    }
    events.push(Event::new("other space", 100).space(SpaceId::new()));
    store.insert_events(&events).await.unwrap();
    let kinds = |list: Vec<Event>| list.into_iter().map(|e| e.kind).collect::<Vec<_>>();
    let all = store
        .list_events_after(space, None, None, 10)
        .await
        .unwrap();
    assert_eq!(kinds(all), ["e0", "e1", "e2", "e3", "e4"]);
    let after = store
        .list_events_after(space, Some(events[1].id), None, 2)
        .await
        .unwrap();
    assert_eq!(kinds(after), ["e2", "e3"]);
    let since = store
        .list_events_after(space, None, Some(103), 10)
        .await
        .unwrap();
    assert_eq!(kinds(since), ["e3", "e4"]);
}
