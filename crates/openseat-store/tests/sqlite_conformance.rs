//! Runs the storage conformance suite on SQLite, and tests what is specific
//! to SQLite.

use openseat_store::conformance;
use openseat_store::repo::{
    EventRepo, IntegrationRepo, RoleRepo, SpaceRepo, StoreError, StoreResult, UserRepo,
};
use openseat_store::sqlite::{EventWriter, SqliteStore};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::SpaceId;
use std::sync::Arc;
use tempfile::TempDir;

#[path = "role_keys/mod.rs"]
mod role_keys;

const NOW: i64 = 1_800_000_000_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_keeps_the_storage_contract() {
    let dir = Arc::new(TempDir::new().unwrap());
    let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
    // What SQLite does today: it stores both.
    let expect = conformance::Expectations {
        nul_in_text: conformance::Outcome::Kept,
        long_indexed_text: conformance::Outcome::Kept,
        several_members: false,
    };
    conformance::run(
        || {
            let dir = Arc::clone(&dir);
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                SqliteStore::open(&dir.path().join(format!("{n}.db")), NOW)
                    .await
                    .unwrap()
            }
        },
        expect,
    )
    .await;
}

/// Two active members, on SQLite too. It ends every other member at a
/// join, so the row of the first is made active again by hand.
async fn two_members(dir: &TempDir) -> (SqliteStore, [openseat_store::model::Member; 2]) {
    use openseat_store::conformance::members::joined;
    use openseat_store::repo::MemberRepo;
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let beta = joined(&store, "beta").await;
    let alpha = joined(&store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let pool = one_connection(&path).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET state = 'active', ended_at = NULL, ended_why = NULL,
            cleaned_at = NULL WHERE id = ?",
    )
    .bind(beta.id.as_str())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    (store, [alpha, beta])
}

#[tokio::test]
async fn a_full_space_is_replaced_in_a_drain_as_on_postgres() {
    let dir = TempDir::new().unwrap();
    let (store, [alpha, beta]) = two_members(&dir).await;
    conformance::placement::a_full_space_is_replaced_by(&store, &alpha, &beta).await;
}

#[tokio::test]
async fn a_draining_member_s_place_is_found_at_the_new_number_as_on_postgres() {
    let dir = TempDir::new().unwrap();
    let (store, [alpha, _]) = two_members(&dir).await;
    conformance::placement::a_place_is_found_at_the_new_number(&store, &alpha).await;
}

/// Stage 5, piece 5.2a1: on SQLite a join removes the ended rows that
/// ended more than a day ago, and no younger one.
#[tokio::test]
async fn a_join_removes_ended_rows_older_than_a_day_and_no_younger_one() {
    use openseat_store::conformance::members::{joined, new_member, rule};
    use openseat_store::model::{JoinRule, Joined, MemberState};
    use openseat_store::repo::MemberRepo;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let old = joined(&store, "hub").await;
    // Each start succeeds, or finds, the row before.
    let young = joined(&store, "hub").await;
    let now = joined(&store, "hub").await;
    for ended in [&old, &young] {
        let row = store.member(&ended.id).await.unwrap().unwrap();
        assert_eq!(row.state, MemberState::Gone);
        assert!(row.cleaned_at.is_some());
    }
    assert_eq!(store.members().await.unwrap().len(), 3);
    store.close().await;
    drop(store);
    // One ended a day and a second ago, the other a second less than a
    // day ago.
    let pool = one_connection(&path).await.unwrap();
    for (id, ago) in [(&old.id, 86_401_000_i64), (&young.id, 86_399_000)] {
        sqlx::query(
            "UPDATE nodes SET ended_at = ended_at - ?, cleaned_at = cleaned_at - ? WHERE id = ?",
        )
        .bind(ago)
        .bind(ago)
        .bind(id.as_str())
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert_eq!(
        store.members().await.unwrap().len(),
        3,
        "an open removes none"
    );
    let next = new_member("hub");
    let succeeding = JoinRule {
        succeeds: Some(now.id.clone()),
        ..rule()
    };
    assert!(matches!(
        store.join_member(&next, &succeeding).await.unwrap(),
        Joined::Member(_)
    ));
    assert_eq!(
        store.member(&old.id).await.unwrap(),
        None,
        "older than a day"
    );
    assert!(store.member(&young.id).await.unwrap().is_some());
    assert!(store.member(&now.id).await.unwrap().is_some());
    assert_eq!(store.members().await.unwrap().len(), 3);
    // On SQLite a join writes no heartbeat, and a hold's beat none.
    assert!(
        store
            .members()
            .await
            .unwrap()
            .iter()
            .all(|(_, beat)| beat.is_none())
    );
    let hub: openseat_store::HubStore = store.clone().into();
    let openseat_store::HeldMember::Held(hold) = hub
        .hold_member(&new_member("hub"), &JoinRule { ..rule() })
        .await
        .unwrap()
    else {
        panic!("a join on SQLite is never refused");
    };
    assert_eq!(
        store.member(&next.id).await.unwrap().unwrap().state,
        MemberState::Gone
    );
    let before = hold.beat_sent_at();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert!(matches!(
        hold.beat(Some("published")).await.unwrap(),
        openseat_store::model::Beaten::Is(MemberState::Joining, _)
    ));
    assert!(hold.beat_sent_at() > before);
    assert!(
        store
            .members()
            .await
            .unwrap()
            .iter()
            .all(|(_, beat)| beat.is_none())
    );
    assert_eq!(hold.member().name, "hub");
    assert_eq!(
        hold.activate().await.unwrap(),
        openseat_store::model::MemberActivated::Yes
    );
    // The hold's handle, and the store's own, write: the file's lock is
    // the fence here.
    hold.store()
        .insert_user(&conformance::user("ada"))
        .await
        .unwrap();
    store.insert_user(&conformance::user("bob")).await.unwrap();
    let id = hold.id().clone();
    assert!(hold.leave(false).await.unwrap());
    assert_eq!(
        store.member(&id).await.unwrap().unwrap().state,
        MemberState::Left
    );
}

/// [5.2a3, C118(4)] On SQLite too a cleaning answers the deployments it
/// failed. A join here ends every other member, so the member that holds
/// the janitor's lease is made not ended again by hand, through a
/// connection of the test's own.
#[tokio::test]
async fn a_cleaning_names_the_deployments_it_failed() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    conformance::members::a_cleaning_names_the_deployments_it_failed_with(&store, async |id| {
        let pool = one_connection(&path).await.unwrap();
        sqlx::query(
            "UPDATE nodes SET state = 'active', ended_at = NULL, ended_why = NULL, \
                 last_beat_at = NULL, cleaned_at = NULL WHERE id = ?",
        )
        .bind(id.as_str())
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    })
    .await;
}

/// Makes the member active again by hand, through a connection of the
/// test's own: a join here ends every other member.
async fn revive(path: &std::path::Path, id: &openseat_store::model::NodeId) {
    let pool = one_connection(path).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET state = 'active', ended_at = NULL, ended_why = NULL, \
             last_beat_at = NULL, cleaned_at = NULL WHERE id = ?",
    )
    .bind(id.as_str())
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

/// On SQLite too a drain that ended is on no row of the node any more.
#[tokio::test]
async fn a_drain_that_ended_does_not_come_back() {
    use conformance::members as shared;
    let dir = TempDir::new().unwrap();
    let paths = ["a", "b", "c"].map(|name| dir.path().join(name));
    let opened = async |path: &std::path::Path| SqliteStore::open(path, NOW).await.unwrap();
    let [a, b, c] = &paths;
    let store = opened(a).await;
    shared::an_orderly_stop_with_something_running_ends_a_drain_with(&store, async |id| {
        revive(a, id).await;
    })
    .await;
    let store = opened(b).await;
    shared::an_orderly_stop_ends_a_drain_that_was_carried_with(&store, async |id| {
        revive(b, id).await;
    })
    .await;
    let store = opened(c).await;
    shared::a_dropped_drain_does_not_come_back_with(&store, async |id| revive(c, id).await).await;
}

/// [6.3-A, C34] On SQLite too a cleaning leaves the member's pods to the
/// cleaner, as [`a_cleaning_names_the_deployments_it_failed`] makes the
/// cleaner not ended again by hand.
#[tokio::test]
async fn a_cleaned_member_s_pods_are_its_cleaners() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    conformance::members::a_cleaned_member_s_pods_are_its_cleaners_with(&store, async |id| {
        let pool = one_connection(&path).await.unwrap();
        sqlx::query(
            "UPDATE nodes SET state = 'active', ended_at = NULL, ended_why = NULL, \
                 last_beat_at = NULL, cleaned_at = NULL WHERE id = ?",
        )
        .bind(id.as_str())
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    })
    .await;
}

/// [6.3-A, C34, C106] A Hub that joins on SQLite ends and cleans every
/// other member: their pods are its own from then on, each with the epoch
/// it had; a run's row stays with its run.
#[tokio::test]
async fn a_join_on_sqlite_takes_the_pods_of_the_members_it_cleans() {
    use openseat_store::model::RemoteKind;
    use openseat_store::repo::RemoteRepo;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let alpha = conformance::members::joined(&store, "alpha").await;
    let mut instance = conformance::remote::instance(alpha.id.as_str(), 4);
    instance.kind = RemoteKind::Instance;
    let mut run = conformance::remote::instance(alpha.id.as_str(), 4);
    run.kind = RemoteKind::Run;
    for row in [&instance, &run] {
        assert!(store.insert_remote_instance(row).await.unwrap());
    }
    let beta = conformance::members::joined(&store, "beta").await;
    let stored = store.remote_instance(&instance.id).await.unwrap().unwrap();
    assert_eq!(
        (stored.member_id.as_str(), stored.owner_epoch),
        (beta.id.as_str(), 4)
    );
    let stored = store.remote_instance(&run.id).await.unwrap().unwrap();
    assert_eq!(stored.member_id.as_str(), alpha.id.as_str());
}

/// [C166] The spread of a minimum reads the active members and what
/// they publish on SQLite too. A join here ends every other member, so
/// four members are made active again by hand, through a connection of
/// the test's own.
#[tokio::test]
async fn a_minimum_is_spread_among_members_made_active_by_hand() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let mut members = Vec::new();
    for name in ["alpha", "beta", "gamma", "delta"] {
        members.push(conformance::members::joined(&store, name).await);
    }
    let pool = one_connection(&path).await.unwrap();
    sqlx::query(
        "UPDATE nodes SET state = 'active', ended_at = NULL, ended_why = NULL, \
             last_beat_at = NULL, cleaned_at = NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let members: [openseat_store::model::Member; 4] = members.try_into().unwrap();
    conformance::placement::the_minimum_is_spread_among(&store, members).await;
}

/// `check` reads the safeguards' facts from the file, read-only; the Hub's
/// store reads the same through `HubStore` (5.1-C2).
#[tokio::test]
async fn the_facts_of_the_safeguards_are_read_alike() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store: openseat_store::HubStore = SqliteStore::open(&path, NOW).await.unwrap().into();
    let facts = conformance::backends::the_facts_of_the_safeguards(&store).await;
    store.close().await;
    assert_eq!(
        SqliteStore::read_safeguard_facts(&path).await.unwrap(),
        facts
    );
}

/// `check` reads from the file which spaces serve an uploaded program: by the
/// version that is active, and only a program that a Hub checked.
#[tokio::test]
async fn the_spaces_that_serve_an_uploaded_program_are_read_for_check() {
    use openseat_store::repo::{DeploymentRepo, SpaceRepo, UserRepo};
    use openseat_types::plan::VersionPlan;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let read = async || SqliteStore::read_spaces_with_uploaded_program(&path).await;
    assert_eq!(read().await.unwrap(), Vec::<String>::new(), "no file");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let owner = conformance::user("owner");
    store.insert_user(&owner).await.unwrap();
    let plan = |environment: &str| {
        let mut plan = serde_json::to_value(VersionPlan::placeholder()).unwrap();
        plan["environment"] = serde_json::from_str(environment).unwrap();
        serde_json::from_value::<VersionPlan>(plan).unwrap()
    };
    let python = VersionPlan::placeholder();
    let unchecked = plan(r#"{"kind": "prebuilt_binary", "path": "a"}"#);
    let uploaded = plan(
        r#"{"kind": "prebuilt_binary", "path": "a", "checked":
            {"sha256": "ab", "size": 1, "arch": "x86_64", "linking": "static"}}"#,
    );
    for (name, versions) in [
        ("b-serves", vec![&python, &uploaded]),
        ("a-serves", vec![&uploaded]),
        ("c-served", vec![&uploaded, &python]),
        ("d-unchecked", vec![&unchecked]),
        ("e-empty", vec![]),
    ] {
        let mut space = conformance::space(name, &owner);
        store.insert_space(&space).await.unwrap();
        let bundle = conformance::bundle(&space, &"a".repeat(64));
        store.insert_bundle(&bundle).await.unwrap();
        for plan in versions {
            let mut version = conformance::version(&bundle);
            version.plan = plan.clone();
            store.insert_version(&version).await.unwrap();
            space.active_version_id = Some(version.id);
        }
        store.update_space(&space).await.unwrap();
    }
    assert_eq!(read().await.unwrap(), ["a-serves", "b-serves"]);
    store.close().await;
}

/// `check` reads an address from the file and makes no file: no `-wal` and
/// no `-shm` appear beside a database that has none.
#[tokio::test]
async fn the_reader_of_an_address_for_check_makes_no_side_file() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    store.close().await;
    drop(store);
    for suffix in ["-wal", "-shm"] {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        let _ = std::fs::remove_file(side);
    }
    let found = SqliteStore::read_address_kind(&path, "dash.test").await;
    assert_eq!(found.unwrap(), None);
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.ends_with("-wal") || n.ends_with("-shm")),
        "{names:?}"
    );
    // Half of the side files is a database in use: not read.
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    std::fs::write(&wal, b"").unwrap();
    assert!(matches!(
        SqliteStore::read_address_kind(&path, "dash.test").await,
        Err(StoreError::Unavailable(_))
    ));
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

/// Records a migration this release does not know, as the release of
/// serial `serial` would have, and opens the database again.
async fn open_with_unknown_migration(serial: u32) -> (TempDir, StoreResult<SqliteStore>) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    store.close().await;
    drop(store);

    let newer = SqliteStore::schema_version() + 1;
    let pool = one_connection(&path).await.unwrap();
    sqlx::query(
        "INSERT INTO schema_migrations (number, applied_at, release_serial) VALUES (?, ?, ?)",
    )
    .bind(newer)
    .bind(NOW)
    .bind(i64::from(serial))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let opened = SqliteStore::open(&path, NOW).await;
    (dir, opened)
}

#[tokio::test]
async fn a_database_more_than_one_release_ahead_is_refused() {
    let own = openseat_types::release::serial();
    match open_with_unknown_migration(own + 2).await.1 {
        Err(StoreError::Unavailable(why)) => {
            assert!(why.contains("at most one ahead"), "{why}");
            assert!(
                why.contains(&format!("release serial {}", own + 2)),
                "{why}"
            );
        }
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

/// [6.4-D] A binary of the release before the lock (it knows migrations
/// up to 37, and serial 1) opens a database that has migration 38 as a
/// binary of the same serial: refused, since 38 records that every Hub
/// takes `hub.lock` (C94). Stood in for by removing 38 from what this
/// binary would know: the recorded serial alone decides.
#[tokio::test]
async fn a_database_with_the_lock_migration_is_refused_by_a_binary_that_does_not_know_it() {
    let own = openseat_types::release::serial();
    let unknown = [(38, openseat_store::releases::recorded_serial(38))];
    let found = openseat_store::releases::too_new(&unknown, own).expect("refused");
    let why = openseat_store::releases::refusal(38, 37, found, own);
    assert!(why.contains("migration 38 changes what every Hub"), "{why}");
    // And as a database records it, for a binary that knows less.
    match open_with_unknown_migration(openseat_store::releases::MUST_KNOW_SERIAL)
        .await
        .1
    {
        Err(StoreError::Unavailable(why)) => {
            assert!(why.contains("changes what every Hub"), "{why}");
        }
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
}

/// [6.4-D] The record that the installation's Hubs take `hub.lock` (C94).
#[tokio::test]
async fn the_database_records_that_its_hubs_take_the_lock() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert!(store.hub_lock_recorded().await.unwrap());
    store.close().await;
    drop(store);
    let pool = one_connection(&path).await.unwrap();
    sqlx::query("DELETE FROM hub_lock")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert!(!store.hub_lock_recorded().await.unwrap());
}

#[tokio::test]
async fn a_database_one_release_ahead_is_served() {
    // The next release's migration is there, unknown, and this release
    // starts and uses the database (C13).
    let own = openseat_types::release::serial();
    let store = open_with_unknown_migration(own + 1).await.1.unwrap();
    store.insert_user(&conformance_user()).await.unwrap();
    // A migration of this release's own serial that this binary does not
    // know is not refused either.
    open_with_unknown_migration(own).await.1.unwrap();
}

#[tokio::test]
async fn a_migration_is_recorded_with_the_release_that_added_it() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    store.close().await;
    drop(store);
    let pool = one_connection(&path).await.unwrap();
    let recorded: Vec<(i64, i64)> =
        sqlx::query_as("SELECT number, release_serial FROM schema_migrations ORDER BY number")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(recorded.len(), 43);
    // Every migration up to 39 was added by a release of serial 1, and 40
    // (galaxies) to 43 by the one of serial 2; the one every Hub must know (38,
    // `hub.lock`) is recorded above any serial, so that a binary that does
    // not know it refuses the database.
    assert!(
        recorded
            .iter()
            .filter(|(n, _)| *n < 40 && *n != 38)
            .all(|(_, serial)| *serial == 1),
        "{recorded:?}"
    );
    assert!(recorded.contains(&(38, i64::from(openseat_store::releases::MUST_KNOW_SERIAL))));
    assert_eq!(recorded.last(), Some(&(43, 2)));
}

// ---------------------------------------------------------------------
// Fields of the next release in stored JSON (C13, piece 5.2e2).

/// The settings a space of the next release has: fields of the capacity, of
/// the job (which this release leaves out when they are all default) and of
/// the top that this release does not know.
const NEXT_RELEASE_SETTINGS: &str = r#"{"capacity":{"min_instances":2,"next_limit":9},"future_top":{"x":[1,2]},"job":{"next_job_field":"y"}}"#;

#[tokio::test]
async fn a_space_settings_row_of_the_next_release_keeps_its_fields_when_updated() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let user = conformance_user();
    store.insert_user(&user).await.unwrap();
    let space = conformance::space("report", &user);
    store.insert_space(&space).await.unwrap();
    // The next release wrote this row.
    let pool = one_connection(&path).await.unwrap();
    sqlx::query("UPDATE spaces SET settings = ? WHERE id = ?")
        .bind(NEXT_RELEASE_SETTINGS)
        .bind(space.id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    // This release reads it (the fields it knows) ...
    let mut stored = store.space(space.id).await.unwrap().unwrap();
    assert_eq!(stored.settings.capacity.min_instances, Some(2));
    // ... changes a field it knows, and updates the row.
    stored.settings.capacity.min_instances = Some(3);
    stored.updated_at = NOW + 1;
    store.update_space(&stored).await.unwrap();
    // The title-and-settings write of the Hub's own socket keeps them too.
    let mut again = store.space(space.id).await.unwrap().unwrap();
    again.title = Some("A title".to_owned());
    again.updated_at = NOW + 2;
    store
        .update_title_settings_and_self_access(&again, None)
        .await
        .unwrap();
    let text: String = sqlx::query_scalar("SELECT settings FROM spaces WHERE id = ?")
        .bind(space.id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["capacity"]["min_instances"], 3, "{text}");
    assert_eq!(value["capacity"]["next_limit"], 9, "{text}");
    assert_eq!(
        value["future_top"]["x"],
        serde_json::json!([1, 2]),
        "{text}"
    );
    assert_eq!(value["job"]["next_job_field"], "y", "{text}");
    pool.close().await;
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
        password_hash: Some("x".to_owned()),
        must_change_password: false,
        otp_expires_at: None,
        disabled: false,
        mail_off: false,
        email_verified: true,
    }
}

/// The lock on the database is given up at `close`, not when the last
/// clone of the store goes: a task that still holds a clone does not keep
/// the next open out (the fault of
/// `backends::nothing_of_a_space_falls_through_to_another_backend`).
#[tokio::test]
async fn a_closed_database_opens_again_at_once_while_a_clone_lives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let mut kept = Vec::new();
    for round in 0..20 {
        let store = SqliteStore::open(&path, NOW)
            .await
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        // Another process is kept out while it is open.
        assert!(SqliteStore::open(&path, NOW).await.is_err());
        let clone = store.clone();
        store.close().await;
        drop(store);
        kept.push(clone);
    }
}

/// C56(6): a database that had tables before the migration that makes
/// the installation's id takes the id it is given; a new one makes its
/// own, and what a database says is read before anything is migrated.
#[tokio::test]
async fn an_upgraded_database_takes_the_installation_s_id_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let peek = SqliteStore::peek_installation(&path).await.unwrap();
    assert!(!peek.tables && peek.id.is_none());
    assert!(!path.exists(), "the peek made the database");
    stage_1_database(&path).await;
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20 {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let peek = SqliteStore::peek_installation(&path).await.unwrap();
    assert!(peek.tables);
    assert_eq!(peek.id, None);
    let store = SqliteStore::open_adopting(&path, NOW, Some("kept-in-the-data-directory"))
        .await
        .unwrap();
    assert_eq!(
        store.installation_id().await.unwrap(),
        "kept-in-the-data-directory"
    );
    store.close().await;
    let peek = SqliteStore::peek_installation(&path).await.unwrap();
    assert_eq!(peek.id.as_deref(), Some("kept-in-the-data-directory"));
    // A new database makes an id of its own.
    let fresh = dir.path().join("fresh.db");
    let store = SqliteStore::open_adopting(&fresh, NOW, Some("kept-in-the-data-directory"))
        .await
        .unwrap();
    assert_ne!(
        store.installation_id().await.unwrap(),
        "kept-in-the-data-directory"
    );
    store.close().await;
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
async fn a_backup_holds_the_roles_and_the_access_revision() {
    use sqlx::Connection;
    const K2: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, 1).await.unwrap();
    let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO roles (kind, key, name, description, permissions, reach, every_space,
            locked, seeded, revision, created_at, updated_at)
         VALUES ('space', ?, 'log-reader', '', 'space.logs.read space.open', NULL, NULL,
            0, 0, 3, 1, 2)",
    )
    .bind(K2)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("UPDATE access_revision SET value = 7")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    let copy = dir.path().join("copy.db");
    store.backup_into(&copy).await.unwrap();
    store.close().await;
    drop(store);

    let restored = SqliteStore::open(&copy, 7).await.unwrap();
    let roles = restored.list_roles().await.unwrap();
    assert_eq!(roles.len(), 11);
    assert!(roles.iter().any(|r| r.key == K2 && r.revision == 3));
    assert_eq!(restored.access_revision().await.unwrap(), 7);
    restored.close().await;
}

#[tokio::test]
async fn the_whole_log_is_read_forward() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), 1)
        .await
        .unwrap();
    openseat_store::conformance::crud::all_events_forward(&store.into()).await;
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

/// Undoes the fourteenth migration: the tables and the columns it added go.
const UNDO_14: [&str; 6] = [
    "DROP TABLE saml_requests",
    "DROP TABLE saml_assertions",
    "ALTER TABLE sessions DROP COLUMN not_after",
    "ALTER TABLE device_codes DROP COLUMN signed_in_at",
    "ALTER TABLE device_codes DROP COLUMN fresh",
    "DELETE FROM schema_migrations WHERE number = 14",
];

/// Undoes the fifteenth migration: the columns of parameters go.
const UNDO_15: [&str; 4] = [
    "ALTER TABLE runs DROP COLUMN params_given",
    "ALTER TABLE runs DROP COLUMN params",
    "ALTER TABLE versions DROP COLUMN params",
    "DELETE FROM schema_migrations WHERE number = 15",
];

/// A pool of one connection to the database at `path`. The undoing of a
/// migration drops a table and makes another of its name; a second
/// connection could still read the name as taken.
async fn one_connection(path: &std::path::Path) -> Result<sqlx::SqlitePool, sqlx::Error> {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
}

/// Undoes the sixteenth migration: the columns and tables of variants go,
/// and `schedules` and `space_mail` are rebuilt keyed by the space alone.
const UNDO_16: [&str; 17] = [
    "DROP TABLE variants_gone",
    "DROP TABLE variant_outputs",
    "DROP INDEX runs_space_id_variant",
    "ALTER TABLE runs DROP COLUMN variant",
    "ALTER TABLE outputs DROP COLUMN variant",
    "ALTER TABLE mail_outbox DROP COLUMN variant",
    "CREATE TABLE schedules_old (
        space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        key TEXT NOT NULL,
        mark INTEGER NOT NULL,
        paused INTEGER NOT NULL DEFAULT 0,
        last_fired_at INTEGER,
        last_run_id TEXT,
        next_at INTEGER
    ) STRICT",
    "INSERT INTO schedules_old SELECT space_id, created_at, updated_at, revision, key, mark,
        paused, last_fired_at, last_run_id, next_at FROM schedules WHERE variant = ''",
    "DROP TABLE schedules",
    "ALTER TABLE schedules_old RENAME TO schedules",
    "CREATE INDEX schedules_next_at ON schedules (next_at)",
    "CREATE INDEX schedules_mark ON schedules (mark)",
    "CREATE TABLE space_mail_old (
        space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        on_success TEXT NOT NULL,
        on_failure TEXT NOT NULL,
        set_by TEXT
    ) STRICT",
    "INSERT INTO space_mail_old SELECT space_id, created_at, updated_at, revision, on_success,
        on_failure, set_by FROM space_mail WHERE variant = ''",
    "DROP TABLE space_mail",
    "ALTER TABLE space_mail_old RENAME TO space_mail",
    "DELETE FROM schema_migrations WHERE number = 16",
];

/// Undoes the seventeenth migration: the tables, columns and indexes of
/// backends go. SQLite refuses to drop an indexed column, so the index
/// goes before its column.
const UNDO_17: [&str; 12] = [
    "DROP INDEX rebuild_spaces_space_id",
    "DROP TABLE rebuild_spaces",
    "DROP INDEX rebuilds_running",
    "DROP TABLE rebuilds",
    "DROP TABLE protection_checks",
    "ALTER TABLE space_hub DROP COLUMN approved_backend",
    "ALTER TABLE environments DROP COLUMN backend",
    "ALTER TABLE versions DROP COLUMN backend",
    "DROP INDEX spaces_backend",
    "ALTER TABLE spaces DROP COLUMN backend",
    "DROP TABLE backends",
    "DELETE FROM schema_migrations WHERE number = 17",
];

/// Undoes the thirty-eighth (6.4-D): the row of the lock goes, first.
/// Then the thirty-second (W4): the mark of a told end goes.
/// Then the twenty-ninth migration (DB-31): the note of a change goes.
/// Then the twenty-eighth (D3a4): the table of review proofs
/// goes. Then the twenty-seventh (D3a3): the table of reviews goes.
/// Then the twenty-sixth (D3a2): the tables of the dashboard's token go.
/// Then the twenty-fifth (5.2c2): the count of bound instances (the table
/// goes with the twenty-third). Then the twenty-fourth (5.2b2): the claims'
/// tables go.
/// Then the thirty-first (webhooks W1): the hooks and the notification
/// go. Then the twenty-third (5.2c1): the tables of placement
/// go. Then the twenty-second (5.2d1): the flag of a run's deadline
/// goes. Then the twenty-first (5.2a1), which every database has after
/// the twentieth: the members' tables go. Then the twentieth
/// (5.1-C2): the installation's id goes.
const UNDO_20: [&str; 62] = [
    openseat_store::testing_galaxies::UNDO_ON_SQLITE,
    "DROP TABLE roles",
    "DROP TABLE access_revision",
    "ALTER TABLE groups DROP COLUMN server_role",
    "DELETE FROM schema_migrations WHERE number = 39",
    "DROP TABLE hub_lock",
    "DELETE FROM schema_migrations WHERE number = 38",
    "DROP INDEX remote_instances_member",
    "DROP TABLE remote_room",
    "DROP TABLE remote_capacity",
    "DELETE FROM schema_migrations WHERE number = 37",
    "DROP TABLE remote_sweeps",
    "DELETE FROM schema_migrations WHERE number = 36",
    "DROP TABLE member_pods",
    "DROP INDEX remote_instances_ended",
    "DROP INDEX remote_instances_holder",
    "DROP TABLE remote_instances",
    "DELETE FROM schema_migrations WHERE number = 35",
    "ALTER TABLE schema_migrations DROP COLUMN release_serial",
    "DELETE FROM schema_migrations WHERE number = 34",
    "ALTER TABLE nodes DROP COLUMN drained_at",
    "DELETE FROM schema_migrations WHERE number = 33",
    "ALTER TABLE deployments DROP COLUMN notify_written",
    "DELETE FROM schema_migrations WHERE number = 32",
    "DROP TABLE notify_outbox",
    "DROP TABLE space_notify",
    "ALTER TABLE sources DROP COLUMN early_polled_at",
    "ALTER TABLE sources DROP COLUMN poll_requested_at",
    "ALTER TABLE runs DROP COLUMN hook_id",
    "DROP TABLE space_hooks",
    "DELETE FROM schema_migrations WHERE number = 31",
    "ALTER TABLE installation DROP COLUMN confirmed_by",
    "ALTER TABLE installation DROP COLUMN confirmed_at",
    "DELETE FROM schema_migrations WHERE number = 30",
    "ALTER TABLE changes DROP COLUMN note",
    "DELETE FROM schema_migrations WHERE number = 29",
    "DROP TABLE review_proofs",
    "DELETE FROM schema_migrations WHERE number = 28",
    "DROP TABLE reviews",
    "DELETE FROM schema_migrations WHERE number = 27",
    "DROP TABLE dashboard_tokens",
    "DROP TABLE dashboard_codes",
    "DELETE FROM schema_migrations WHERE number = 26",
    "DELETE FROM schema_migrations WHERE number = 25",
    "DROP TABLE cache_claims",
    "DROP TABLE old_trees",
    "DROP TABLE environment_builds",
    "DROP TABLE environment_claims",
    "DELETE FROM schema_migrations WHERE number = 24",
    "DROP TABLE bound_instances",
    "DROP TABLE placement_entries",
    "DELETE FROM schema_migrations WHERE number = 23",
    "ALTER TABLE runs DROP COLUMN has_deadline",
    "DELETE FROM schema_migrations WHERE number = 22",
    "DROP TABLE space_placement",
    "DROP TABLE node_beats",
    "DROP INDEX nodes_state",
    "DROP INDEX nodes_name_not_ended",
    "DROP TABLE nodes",
    "DELETE FROM schema_migrations WHERE number = 21",
    "DROP TABLE installation",
    "DELETE FROM schema_migrations WHERE number = 20",
];

/// Undoes the nineteenth migration: the rows of remains, the time a
/// move holds its space and its source go, the index before its table.
const UNDO_19: [&str; 5] = [
    "DROP INDEX remains_tried_at",
    "DROP TABLE remains",
    "ALTER TABLE rebuild_spaces DROP COLUMN from_backend",
    "ALTER TABLE rebuild_spaces DROP COLUMN held_since",
    "DELETE FROM schema_migrations WHERE number = 19",
];

/// Undoes the eighteenth migration: the `podman` kind's tables and
/// columns go, each index before its column.
const UNDO_18: [&str; 7] = [
    "DROP TABLE images",
    "DROP INDEX environments_image_id",
    "ALTER TABLE environments DROP COLUMN image_id",
    "DROP INDEX versions_image_id",
    "ALTER TABLE versions DROP COLUMN image_id",
    "DROP TABLE container_uids",
    "DELETE FROM schema_migrations WHERE number = 18",
];

/// Undoes the thirteenth migration: the columns, tables and index it
/// added go.
const UNDO_13: [&str; 8] = [
    "DROP TRIGGER tokens_retire_connect",
    "DROP TABLE retired_connect_keys",
    "ALTER TABLE sessions DROP COLUMN signed_in_at",
    "DROP TABLE user_numbers",
    "DROP INDEX users_number",
    "ALTER TABLE users DROP COLUMN number",
    "ALTER TABLE tokens DROP COLUMN form",
    "DELETE FROM schema_migrations WHERE number = 13",
];

/// Undoes the twelfth migration as far as the upgrade tests need: the
/// columns and tables it added go; `deployments.bundle_id` stays nullable.
const UNDO_12: [&str; 9] = [
    "DROP INDEX spaces_external_id",
    "DROP INDEX spaces_owner_external_name",
    "ALTER TABLE spaces DROP COLUMN external_name",
    "ALTER TABLE spaces DROP COLUMN external_id",
    "DROP TABLE external_ids",
    "DROP TABLE foreign_bundles",
    "ALTER TABLE deployments DROP COLUMN foreign_bundle_id",
    "ALTER TABLE deployments DROP COLUMN keep_settings",
    "DELETE FROM schema_migrations WHERE number = 12",
];

/// A database as stage 1 left it: migration 1 only, with rows in the
/// tables migration 2 rebuilds and in tables that refer to them.
async fn stage_1_database(path: &std::path::Path) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (
            number INTEGER PRIMARY KEY NOT NULL,
            applied_at INTEGER NOT NULL
        ) STRICT",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!("../migrations/sqlite/0001_initial.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO schema_migrations (number, applied_at) VALUES (1, 1700000000000);
         INSERT INTO users (id, created_at, updated_at, revision, name, email, role,
             password_hash, must_change_password, otp_expires_at, disabled)
         VALUES ('018f0000-0000-7000-8000-000000000001', 10, 11, 3, 'ada', 'ada@example.com',
             'admin', '$argon2id$stage-1', 0, NULL, 0),
            ('018f0000-0000-7000-8000-000000000002', 12, 13, 1, 'bob', NULL,
             'viewer', '$argon2id$other', 1, 99, 1);
         INSERT INTO groups (id, created_at, updated_at, revision, name)
         VALUES ('018f0000-0000-7000-8000-000000000010', 20, 21, 2, 'analysts');
         INSERT INTO group_members (id, created_at, group_id, user_id)
         VALUES ('018f0000-0000-7000-8000-000000000020', 30,
             '018f0000-0000-7000-8000-000000000010', '018f0000-0000-7000-8000-000000000001');
         INSERT INTO tokens (id, created_at, updated_at, revision, user_id, hash, scopes,
             label, expires_at, last_used_at)
         VALUES ('018f0000-0000-7000-8000-000000000030', 40, 40, 1,
             '018f0000-0000-7000-8000-000000000001', 'hash-1', '[\"read\",\"deploy\"]',
             'laptop', 9999999999999, NULL);
         INSERT INTO sessions (id, created_at, updated_at, revision, user_id, value_hash,
             expires_at, last_seen_at)
         VALUES ('018f0000-0000-7000-8000-000000000040', 50, 50, 1,
             '018f0000-0000-7000-8000-000000000001', 'value-1', 9999999999999, 50);
         INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind, title,
             owner_id, visibility, settings, active_version_id, secrets_revision, node_id)
         VALUES ('018f0000-0000-7000-8000-000000000050', 60, 61, 4, 'sales', 'fastapi',
             'service', NULL, '018f0000-0000-7000-8000-000000000001', 'private', '{}',
             '018f0000-0000-7000-8000-000000000070', 0, 'node-1');
         INSERT INTO bundles (id, created_at, space_id, content_hash, size, file_count)
         VALUES ('018f0000-0000-7000-8000-000000000060', 62,
             '018f0000-0000-7000-8000-000000000050', 'sha256:aa', 10, 1);
         INSERT INTO versions (id, created_at, space_id, bundle_id, number, plan,
             plan_version, definition_version, environment_id, interpreter_version,
             interpreter_path, settings)
         VALUES ('018f0000-0000-7000-8000-000000000070', 63,
             '018f0000-0000-7000-8000-000000000050', '018f0000-0000-7000-8000-000000000060',
             1, '{\"plan_version\":1,\"slot_unit\":\"request\",\"environment\":{\"kind\":\"python_uv\",\"lockfile\":\"uv.lock\"},\"launch\":{\"command\":[\"{env}/bin/uvicorn\",\"app:app\",\"--uds\",\"{socket}\"],\"listen\":{\"kind\":\"unix_socket\"}},\"readiness\":{\"kind\":\"http_get\",\"path\":\"/\",\"expect_status\":[200],\"interval\":\"1s\"},\"routing\":{\"websocket\":true}}',
             1, '1.0.0', NULL, '3.13.1', '/usr/bin/python3', '{}');
         INSERT INTO deployments (id, created_at, updated_at, revision, space_id, bundle_id,
             user_id, state, error_code, fault, version_id, finished_at, node_id)
         VALUES ('018f0000-0000-7000-8000-000000000080', 64, 65, 6,
             '018f0000-0000-7000-8000-000000000050', '018f0000-0000-7000-8000-000000000060',
             '018f0000-0000-7000-8000-000000000001', 'succeeded', NULL, NULL,
             '018f0000-0000-7000-8000-000000000070', 65, 'node-1');
         INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind, title,
             owner_id, visibility, settings, active_version_id, secrets_revision, node_id)
         VALUES ('018f0000-0000-7000-8000-000000000051', 66, 66, 1, 'empty', 'fastapi',
             'service', NULL, '018f0000-0000-7000-8000-000000000001', 'private', '{}',
             NULL, 0, 'node-1');
         INSERT INTO content_sessions (id, created_at, updated_at, revision, session_id,
             space_id, value_hash, expires_at)
         VALUES ('018f0000-0000-7000-8000-000000000090', 70, 71, 2,
             '018f0000-0000-7000-8000-000000000040', '018f0000-0000-7000-8000-000000000050',
             'content-1', 9999999999999);
         INSERT INTO auth_codes (id, created_at, updated_at, revision, code_hash, state_hash,
             session_id, space_id, expires_at, used_at)
         VALUES ('018f0000-0000-7000-8000-0000000000a0', 72, 72, 1, 'code-1', 'state-1',
             '018f0000-0000-7000-8000-000000000040', '018f0000-0000-7000-8000-000000000050',
             9999999999999, NULL);",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn a_stage_1_database_is_upgraded_in_place() {
    use openseat_store::model::{LOCAL_SOURCE, ServerRole};
    use openseat_store::repo::{GroupRepo, ProviderRepo, SessionRepo, TokenRepo};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;

    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert_eq!(SqliteStore::schema_version(), 43);

    // Every row is as it was.
    let ada = store.user_by_name("ada").await.unwrap().unwrap();
    assert_eq!(ada.id.to_string(), "018f0000-0000-7000-8000-000000000001");
    assert_eq!((ada.created_at, ada.updated_at, ada.revision), (10, 11, 3));
    assert_eq!(ada.email.as_deref(), Some("ada@example.com"));
    assert_eq!(ada.role, ServerRole::Admin);
    assert_eq!(ada.password_hash.as_deref(), Some("$argon2id$stage-1"));
    let bob = store.user_by_name("bob").await.unwrap().unwrap();
    assert!(bob.disabled && bob.must_change_password);
    assert_eq!(bob.otp_expires_at, Some(99));

    // Every group of stage 1 is local, with its members.
    let groups = store.list_groups_of_user(ada.id).await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "analysts");
    assert_eq!(groups[0].source, LOCAL_SOURCE);
    assert_eq!((groups[0].created_at, groups[0].revision), (20, 2));

    // Rows that refer to the rebuilt tables still do.
    let tokens = store.list_tokens(Some(ada.id)).await.unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].scopes, ["read", "deploy"]);
    // A token of before the seventh migration was not issued to a person
    // who signed in: it is not interactive, and has no sign-in time, so
    // an action that needs a recent sign-in refuses it.
    assert!(!tokens[0].interactive);
    assert_eq!(tokens[0].signed_in_at, None);
    assert!(store.session_by_hash("value-1").await.unwrap().is_some());

    // A stage 1 space, its version with the plan as stage 1 stored it, and
    // its deployment are as they were, and nothing about jobs is set.
    {
        use openseat_store::model::{DeploymentState, SpaceKind};
        use openseat_store::repo::{DeploymentRepo, RunRepo, SpaceRepo};
        let sales = store.space_by_name("sales").await.unwrap().unwrap();
        assert_eq!(sales.kind, SpaceKind::Service);
        assert_eq!(
            (sales.created_at, sales.updated_at, sales.revision),
            (60, 61, 4)
        );
        let version = store
            .version(sales.active_version_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        let plan = version
            .plan
            .service()
            .expect("a stage 1 plan is a service plan");
        assert_eq!(plan.launch.command[0], "{env}/bin/uvicorn");
        assert!(!version.plan.is_job());
        let deployments = store.list_deployments(sales.id, None, 10).await.unwrap();
        assert_eq!(deployments.len(), 1);
        assert_eq!(deployments[0].state, DeploymentState::Succeeded);
        assert_eq!(deployments[0].revision, 6);
        assert_eq!(deployments[0].run_id, None);
        assert_eq!(store.current_output(sales.id, "").await.unwrap(), None);
        assert_eq!(store.list_runs(sales.id, None, 10).await.unwrap(), []);
        assert_eq!(store.list_outputs(sales.id).await.unwrap(), []);
        assert_eq!(store.list_unfinished_runs().await.unwrap(), []);
        // A deployment of before was from no source, and no space has one.
        use openseat_store::repo::IntegrationRepo;
        assert_eq!(
            store.deployment_source(deployments[0].id).await.unwrap(),
            None
        );
        assert_eq!(store.source(sales.id).await.unwrap(), None);
        assert_eq!(store.list_integrations().await.unwrap(), []);
    }

    // Every space of before has its generated address, which is primary,
    // and a content session of before is good at that address.
    {
        use openseat_store::model::SessionAddress;
        use openseat_store::repo::{AddressRepo, SpaceRepo};
        use openseat_types::api::addresses::AddressKind;
        let mut ids = Vec::new();
        for name in ["sales", "empty"] {
            let space = store.space_by_name(name).await.unwrap().unwrap();
            let addresses = store.addresses_of_space(space.id).await.unwrap();
            assert_eq!(addresses.len(), 1, "{name}");
            let address = &addresses[0];
            assert_eq!(address.value.as_str(), name);
            assert_eq!(address.kind, AddressKind::Generated);
            assert!(address.is_primary);
            assert_eq!(
                (address.created_at, address.revision),
                (space.created_at, 1)
            );
            // The id the migration made is one the Hub reads.
            assert_eq!(
                store.address(address.id).await.unwrap().as_ref(),
                Some(address)
            );
            assert_eq!(address.id.to_string().len(), 36);
            ids.push((space.id, address.id));
        }
        assert_ne!(ids[0].1, ids[1].1);
        let content = store
            .content_session_by_hash("content-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            content.at,
            Some(SessionAddress {
                space_id: ids[0].0,
                address_id: ids[0].1
            })
        );
        assert_eq!(
            (content.created_at, content.updated_at, content.revision),
            (70, 71, 2)
        );
        // A code of before names no address; nothing accepts it.
        let code = store.auth_code_by_hash("code-1").await.unwrap().unwrap();
        assert_eq!((code.space_id, code.address_id), (ids[0].0, None));
        // An alias can be added to a space of before, and a name of
        // before cannot become an alias.
        let alias = |value: &str| openseat_store::model::Address {
            id: openseat_types::id::AddressId::new(),
            created_at: NOW,
            updated_at: NOW,
            revision: 1,
            space_id: ids[0].0,
            kind: AddressKind::Alias,
            value: value.parse().unwrap(),
            is_primary: false,
        };
        assert_eq!(
            store.insert_address(&alias("empty"), 5).await,
            Err(StoreError::NameTaken)
        );
        store.insert_address(&alias("shop"), 5).await.unwrap();
    }

    // The new tables are there, and references are enforced again.
    assert_eq!(store.list_provider_records().await.unwrap(), []);
    let mut without_password = conformance_user();
    without_password.name = "carol".to_owned();
    without_password.password_hash = None;
    store.insert_user(&without_password).await.unwrap();
    assert_eq!(
        store.user(without_password.id).await.unwrap(),
        Some(without_password.clone())
    );
    // Users of before are numbered in the order they were created; a new
    // one comes after them.
    let number = |name: &'static str| {
        let store = store.clone();
        async move {
            let user = store.user_by_name(name).await.unwrap().unwrap();
            store.user_number(user.id).await.unwrap()
        }
    };
    assert_eq!(number("ada").await, Some(1));
    assert_eq!(number("bob").await, Some(2));
    assert_eq!(number("carol").await, Some(3));
    assert_eq!(
        store
            .add_group_member(groups[0].id, openseat_types::id::UserId::new(), NOW)
            .await,
        Err(StoreError::InUse)
    );
    store.close().await;
    drop(store);

    // The upgrade is recorded: a second start applies nothing.
    let pool = one_connection(&path).await.unwrap();
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT number FROM schema_migrations ORDER BY number")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        applied,
        [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
            25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43
        ]
    );
    let broken = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(broken.is_empty());
    pool.close().await;
    let store = SqliteStore::open(&path, NOW + 1).await.unwrap();
    assert!(store.user_by_name("ada").await.unwrap().is_some());
}

#[tokio::test]
async fn a_migration_that_would_break_a_reference_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    // A row that refers to nothing, as only a damaged database has.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(false),
        )
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO group_members (id, created_at, group_id, user_id)
         VALUES ('x', 1, '018f0000-0000-7000-8000-000000000010', 'nobody')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    match SqliteStore::open(&path, NOW).await {
        Err(StoreError::Unavailable(why)) => assert!(why.contains("refer to nothing"), "{why}"),
        other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
    }
    let pool = one_connection(&path).await.unwrap();
    let applied: i64 = sqlx::query_scalar("SELECT MAX(number) FROM schema_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(applied, 1);
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('groups')")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(!columns.contains(&"source".to_owned()));
    pool.close().await;
}

#[tokio::test]
async fn a_device_code_that_waits_through_the_fifth_migration_gets_its_network_as_its_prefix() {
    use openseat_store::repo::ProviderRepo;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    // The database as the fourth migration left it, with a code waiting.
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
        .chain([
            "DROP INDEX sources_follow",
            "ALTER TABLE sources DROP COLUMN follow",
            "ALTER TABLE sources DROP COLUMN tried_commit",
            "ALTER TABLE sources DROP COLUMN tries",
            "ALTER TABLE sources DROP COLUMN tried_given_up",
            "ALTER TABLE sources DROP COLUMN stopped_reason",
            "ALTER TABLE deployments DROP COLUMN trigger",
            "ALTER TABLE users DROP COLUMN last_signin_at",
            "ALTER TABLE mail_outbox DROP COLUMN commit_id",
            "ALTER TABLE mail_counts DROP COLUMN follow",
            "DELETE FROM schema_migrations WHERE number = 11",
            "DROP TABLE mail_counts",
            "DROP TABLE mail_outbox",
            "DROP TABLE space_mail",
            "ALTER TABLE users DROP COLUMN email_verified",
            "ALTER TABLE users DROP COLUMN mail_off",
            "DELETE FROM schema_migrations WHERE number = 10",
            "DROP TABLE schedules",
            "ALTER TABLE runs DROP COLUMN scheduled_for",
            "DELETE FROM schema_migrations WHERE number = 9",
            "DROP TABLE stray_units",
            "ALTER TABLE runs DROP COLUMN time_limit",
            "DROP TABLE space_hub",
            "DROP TABLE grants",
            "DROP TABLE space_integrations",
            "DELETE FROM schema_migrations WHERE number = 8",
            "DROP TABLE sources",
            "DROP TABLE connections",
            "DROP TABLE integrations",
            "ALTER TABLE deployments DROP COLUMN source_repository",
            "ALTER TABLE deployments DROP COLUMN source_ref",
            "ALTER TABLE deployments DROP COLUMN source_commit",
            "ALTER TABLE tokens DROP COLUMN interactive",
            "ALTER TABLE tokens DROP COLUMN signed_in_at",
            "ALTER TABLE device_codes DROP COLUMN decided_at",
            "DELETE FROM schema_migrations WHERE number = 7",
            "DROP INDEX addresses_space_id_kind",
            "DELETE FROM schema_migrations WHERE number = 6",
            "DROP INDEX device_codes_pending_prefix",
            "ALTER TABLE device_codes DROP COLUMN client_prefix",
            "DELETE FROM schema_migrations WHERE number = 5",
            "INSERT INTO device_codes (id, created_at, updated_at, revision, device_code_hash,
            user_code_hash, label, client_addr, client_net, scopes, user_id, state,
            last_polled_at, expires_at)
         VALUES ('018f0000-0000-7000-8000-0000000000d1', 1, 1, 1, 'device-hash',
            'user-hash', 'laptop', '2001:db8:1:2::7', '2001:db8:1:2::/64', '[\"read\"]',
            NULL, 'pending', NULL, 600001)",
        ])
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let code = store
        .device_code_by_user_code("user-hash")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(code.client_net, "2001:db8:1:2::/64");
    assert_eq!(code.client_prefix, "2001:db8:1:2::/64");
    assert_eq!(code.revision, 1);
    // The fourteenth migration: no recent sign-in was asked for or made.
    assert!(!code.fresh);
    assert_eq!(code.signed_in_at, None);
}

#[tokio::test]
async fn a_database_of_stage_2a_takes_custom_domains_after_the_sixth_migration() {
    use openseat_store::model::{AddressAdded, Space};
    use openseat_store::repo::{AddressRepo, SpaceRepo};
    use openseat_types::api::addresses::AddressKind;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    // The database as stage 2a left it: five migrations, with an alias.
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        let sales = store.space_by_name("sales").await.unwrap().unwrap();
        let alias = address(&sales, AddressKind::Alias, "shop");
        store.insert_address(&alias, 5).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
        .chain([
            "DROP INDEX sources_follow",
            "ALTER TABLE sources DROP COLUMN follow",
            "ALTER TABLE sources DROP COLUMN tried_commit",
            "ALTER TABLE sources DROP COLUMN tries",
            "ALTER TABLE sources DROP COLUMN tried_given_up",
            "ALTER TABLE sources DROP COLUMN stopped_reason",
            "ALTER TABLE deployments DROP COLUMN trigger",
            "ALTER TABLE users DROP COLUMN last_signin_at",
            "ALTER TABLE mail_outbox DROP COLUMN commit_id",
            "ALTER TABLE mail_counts DROP COLUMN follow",
            "DELETE FROM schema_migrations WHERE number = 11",
            "DROP TABLE mail_counts",
            "DROP TABLE mail_outbox",
            "DROP TABLE space_mail",
            "ALTER TABLE users DROP COLUMN email_verified",
            "ALTER TABLE users DROP COLUMN mail_off",
            "DELETE FROM schema_migrations WHERE number = 10",
            "DROP TABLE schedules",
            "ALTER TABLE runs DROP COLUMN scheduled_for",
            "DELETE FROM schema_migrations WHERE number = 9",
            "DROP TABLE stray_units",
            "ALTER TABLE runs DROP COLUMN time_limit",
            "DROP TABLE space_hub",
            "DROP TABLE grants",
            "DROP TABLE space_integrations",
            "DELETE FROM schema_migrations WHERE number = 8",
            "DROP TABLE sources",
            "DROP TABLE connections",
            "DROP TABLE integrations",
            "ALTER TABLE deployments DROP COLUMN source_repository",
            "ALTER TABLE deployments DROP COLUMN source_ref",
            "ALTER TABLE deployments DROP COLUMN source_commit",
            "ALTER TABLE tokens DROP COLUMN interactive",
            "ALTER TABLE tokens DROP COLUMN signed_in_at",
            "ALTER TABLE device_codes DROP COLUMN decided_at",
            "DELETE FROM schema_migrations WHERE number = 7",
            "DROP INDEX addresses_space_id_kind",
            "DELETE FROM schema_migrations WHERE number = 6",
        ])
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;

    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let sales: Space = store.space_by_name("sales").await.unwrap().unwrap();
    let before: Vec<String> = store
        .addresses_of_space(sales.id)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.value)
        .collect();
    assert_eq!(before, ["sales", "shop"]);
    // Domains are counted apart from aliases, each against its limit.
    let first = address(&sales, AddressKind::Domain, "sales.apps.example.com");
    assert_eq!(
        store.insert_address(&first, 1).await.unwrap(),
        AddressAdded::Added
    );
    assert_eq!(
        store
            .insert_address(
                &address(&sales, AddressKind::Domain, "b.apps.example.com"),
                1
            )
            .await
            .unwrap(),
        AddressAdded::LimitReached
    );
    assert_eq!(
        store
            .insert_address(&address(&sales, AddressKind::Alias, "cart"), 2)
            .await
            .unwrap(),
        AddressAdded::Added
    );
    let stored = store
        .address_by_value("sales.apps.example.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.kind, AddressKind::Domain);
    assert_eq!(stored, first);
    let removed = store
        .delete_address(sales.id, "sales.apps.example.com", NOW)
        .await
        .unwrap();
    assert_eq!(removed, Some(first));
    assert_eq!(
        store
            .address_by_value("sales.apps.example.com")
            .await
            .unwrap(),
        None
    );
}

fn address(
    of: &openseat_store::model::Space,
    kind: openseat_types::api::addresses::AddressKind,
    value: &str,
) -> openseat_store::model::Address {
    openseat_store::model::Address {
        id: openseat_types::id::AddressId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        space_id: of.id,
        kind,
        value: value.to_owned(),
        is_primary: false,
    }
}

#[tokio::test]
async fn a_database_of_milestone_2b2_takes_the_hub_socket_tables_after_the_eighth_migration() {
    use openseat_store::repo::{IntegrationRepo, SpaceRepo};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
        .chain([
            "DROP INDEX sources_follow",
            "ALTER TABLE sources DROP COLUMN follow",
            "ALTER TABLE sources DROP COLUMN tried_commit",
            "ALTER TABLE sources DROP COLUMN tries",
            "ALTER TABLE sources DROP COLUMN tried_given_up",
            "ALTER TABLE sources DROP COLUMN stopped_reason",
            "ALTER TABLE deployments DROP COLUMN trigger",
            "ALTER TABLE users DROP COLUMN last_signin_at",
            "ALTER TABLE mail_outbox DROP COLUMN commit_id",
            "ALTER TABLE mail_counts DROP COLUMN follow",
            "DELETE FROM schema_migrations WHERE number = 11",
            "DROP TABLE mail_counts",
            "DROP TABLE mail_outbox",
            "DROP TABLE space_mail",
            "ALTER TABLE users DROP COLUMN email_verified",
            "ALTER TABLE users DROP COLUMN mail_off",
            "DELETE FROM schema_migrations WHERE number = 10",
            "DROP TABLE schedules",
            "ALTER TABLE runs DROP COLUMN scheduled_for",
            "DELETE FROM schema_migrations WHERE number = 9",
            "DROP TABLE stray_units",
            "ALTER TABLE runs DROP COLUMN time_limit",
            "DROP TABLE space_hub",
            "DROP TABLE grants",
            "DROP TABLE space_integrations",
            "DELETE FROM schema_migrations WHERE number = 8",
        ])
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let sales = store.space_by_name("sales").await.unwrap().unwrap();
    // Every space starts without self-access, attachments or approval.
    let hub = store.space_hub(sales.id).await.unwrap();
    assert!(!hub.self_access);
    assert_eq!(hub.approved, Default::default());
    assert_eq!(store.attachments(sales.id).await.unwrap(), []);
    store.set_self_access(sales.id, true, NOW).await.unwrap();
    assert!(store.space_hub(sales.id).await.unwrap().self_access);
}

#[tokio::test]
async fn a_database_of_stage_2b_takes_the_schedules_after_the_ninth_migration() {
    use openseat_store::repo::{ScheduleRepo, SpaceRepo};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
        .chain([
            "DROP INDEX sources_follow",
            "ALTER TABLE sources DROP COLUMN follow",
            "ALTER TABLE sources DROP COLUMN tried_commit",
            "ALTER TABLE sources DROP COLUMN tries",
            "ALTER TABLE sources DROP COLUMN tried_given_up",
            "ALTER TABLE sources DROP COLUMN stopped_reason",
            "ALTER TABLE deployments DROP COLUMN trigger",
            "ALTER TABLE users DROP COLUMN last_signin_at",
            "ALTER TABLE mail_outbox DROP COLUMN commit_id",
            "ALTER TABLE mail_counts DROP COLUMN follow",
            "DELETE FROM schema_migrations WHERE number = 11",
            "DROP TABLE mail_counts",
            "DROP TABLE mail_outbox",
            "DROP TABLE space_mail",
            "ALTER TABLE users DROP COLUMN email_verified",
            "ALTER TABLE users DROP COLUMN mail_off",
            "DELETE FROM schema_migrations WHERE number = 10",
            "DROP TABLE schedules",
            "ALTER TABLE runs DROP COLUMN scheduled_for",
            "DELETE FROM schema_migrations WHERE number = 9",
        ])
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert_eq!(SqliteStore::schema_version(), 43);
    let sales = store.space_by_name("sales").await.unwrap().unwrap();
    // No space has a schedule, and every run has no firing.
    assert!(store.list_schedules().await.unwrap().is_empty());
    let mut next = sales.clone();
    next.settings.job.schedule = Some("0 7 * * 1-5".to_owned());
    next.updated_at = NOW + 1;
    store.update_space(&next).await.unwrap();
    assert_eq!(
        store.schedule(sales.id).await.unwrap().unwrap().mark,
        NOW + 1
    );
}

#[tokio::test]
async fn a_database_of_milestone_3a1_takes_mail_after_the_tenth_migration() {
    use openseat_store::repo::{MailRepo, UserRepo};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
        .chain([
            "DROP INDEX sources_follow",
            "ALTER TABLE sources DROP COLUMN follow",
            "ALTER TABLE sources DROP COLUMN tried_commit",
            "ALTER TABLE sources DROP COLUMN tries",
            "ALTER TABLE sources DROP COLUMN tried_given_up",
            "ALTER TABLE sources DROP COLUMN stopped_reason",
            "ALTER TABLE deployments DROP COLUMN trigger",
            "ALTER TABLE users DROP COLUMN last_signin_at",
            "ALTER TABLE mail_outbox DROP COLUMN commit_id",
            "ALTER TABLE mail_counts DROP COLUMN follow",
            "DELETE FROM schema_migrations WHERE number = 11",
            "DROP TABLE mail_counts",
            "DROP TABLE mail_outbox",
            "DROP TABLE space_mail",
            "ALTER TABLE users DROP COLUMN email_verified",
            "ALTER TABLE users DROP COLUMN mail_off",
            "DELETE FROM schema_migrations WHERE number = 10",
            // Bob's account came from a provider, with an address.
            "UPDATE users SET email = 'bob@example.com' WHERE name = 'bob'",
            "INSERT INTO identities (id, created_at, user_id, provider, subject)
         VALUES ('018f0000-0000-7000-8000-0000000000e1', 30,
             '018f0000-0000-7000-8000-000000000002', 'corp', 'sub-bob')",
        ])
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert_eq!(SqliteStore::schema_version(), 43);
    // Every user gets mail, and no space has settings.
    let ada = store.user_by_name("ada").await.unwrap().unwrap();
    assert!(!ada.mail_off);
    // An address an administrator set is verified; one a provider gave,
    // which was not asked, is not.
    assert!(ada.email_verified);
    let bob = store.user_by_name("bob").await.unwrap().unwrap();
    assert!(!bob.email_verified);
    for space in openseat_store::repo::SpaceRepo::list_spaces(&store)
        .await
        .unwrap()
    {
        assert_eq!(store.mail_settings(space.id).await.unwrap(), None);
    }
    assert!(store.due_mail(i64::MAX, 10).await.unwrap().is_empty());
    assert!(
        store
            .set_mail_off(ada.id, true, NOW + 1)
            .await
            .unwrap()
            .mail_off
    );
}

#[tokio::test]
async fn a_database_of_milestone_3a2_follows_nothing_after_the_eleventh_migration() {
    use openseat_store::repo::{DeploymentRepo, IntegrationRepo, UserRepo};
    use openseat_types::api::deployments::DeploymentTrigger;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
        .chain([
            "DROP INDEX sources_follow",
            "ALTER TABLE sources DROP COLUMN follow",
            "ALTER TABLE sources DROP COLUMN tried_commit",
            "ALTER TABLE sources DROP COLUMN tries",
            "ALTER TABLE sources DROP COLUMN tried_given_up",
            "ALTER TABLE sources DROP COLUMN stopped_reason",
            "ALTER TABLE deployments DROP COLUMN trigger",
            "ALTER TABLE users DROP COLUMN last_signin_at",
            "ALTER TABLE mail_outbox DROP COLUMN commit_id",
            "ALTER TABLE mail_counts DROP COLUMN follow",
            "DELETE FROM schema_migrations WHERE number = 11",
        ])
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    // Existing deployments were requested; nobody follows, and nobody has
    // signed in since.
    let sales = openseat_store::repo::SpaceRepo::space_by_name(&store, "sales")
        .await
        .unwrap()
        .unwrap();
    let deployments = store.list_deployments(sales.id, None, 10).await.unwrap();
    assert!(!deployments.is_empty());
    assert!(
        deployments
            .iter()
            .all(|d| d.trigger == DeploymentTrigger::Request)
    );
    assert!(store.followed_sources().await.unwrap().is_empty());
    let ada = store.user_by_name("ada").await.unwrap().unwrap();
    assert_eq!(store.last_sign_in(ada.id).await.unwrap(), None);
}

#[tokio::test]
async fn a_database_of_stage_3a_keeps_its_deployments_through_the_twelfth_migration() {
    use openseat_store::repo::{DeploymentRepo, ForeignBundleRepo, SpaceRepo};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
        .chain(UNDO_13)
        .chain(UNDO_12)
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    // A deployment of a run's document, and one that following started
    // from a Git source: the columns of later stages are carried over.
    let (space_id, newest): (String, String) =
        sqlx::query_as("SELECT space_id, id FROM deployments ORDER BY id DESC LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    let run = openseat_types::id::RunId::new().to_string();
    sqlx::query(
        "INSERT INTO runs (id, created_at, updated_at, revision, space_id, version_id,
            version_number, trigger, attempt, state, node_id)
         VALUES (?, 1, 1, 1, ?, 'v', 1, 'request', 1, 'succeeded', 'node')",
    )
    .bind(&run)
    .bind(&space_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE deployments SET run_id = ?, source_repository = 'https://git.test/a.git',
            source_ref = 'main', source_commit = 'abc123', trigger = 'follow' WHERE id = ?",
    )
    .bind(&run)
    .bind(&newest)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let sales = store.space_by_name("sales").await.unwrap().unwrap();
    assert!(sales.has_type());
    assert_eq!(sales.external, None);
    let deployments = store.list_deployments(sales.id, None, 10).await.unwrap();
    assert!(!deployments.is_empty());
    for d in &deployments {
        assert!(d.bundle_id.is_some());
        assert_eq!(d.foreign_bundle_id, None);
        assert!(!d.keep_settings);
    }
    let followed = deployments
        .iter()
        .find(|d| d.id.to_string() == newest)
        .expect("the newest deployment");
    assert_eq!(followed.run_id.map(|r| r.to_string()), Some(run));
    assert_eq!(
        followed.trigger,
        openseat_types::api::deployments::DeploymentTrigger::Follow
    );
    let source = followed.source.as_ref().expect("its source");
    assert_eq!(source.repository, "https://git.test/a.git");
    assert_eq!(source.git_ref, "main");
    assert_eq!(source.commit, "abc123");
    assert!(store.list_foreign_bundles().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_database_before_the_fifteenth_migration_keeps_its_versions_and_runs() {
    use openseat_store::repo::{DeploymentRepo, RunRepo};
    use openseat_types::id::{RunId, VersionId};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let (space_id, version_id): (String, String) =
        sqlx::query_as("SELECT space_id, id FROM versions ORDER BY id LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    let run = RunId::new();
    sqlx::query(
        "INSERT INTO runs (id, created_at, updated_at, revision, space_id, version_id,
            version_number, trigger, attempt, state, node_id)
         VALUES (?, 1, 1, 1, ?, ?, 1, 'api', 1, 'succeeded', 'node')",
    )
    .bind(run.to_string())
    .bind(&space_id)
    .bind(&version_id)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let version = store
        .version(version_id.parse::<VersionId>().unwrap())
        .await
        .unwrap()
        .expect("the version");
    assert!(version.params.is_empty());
    let kept = store.run(run).await.unwrap().expect("the run");
    assert_eq!(kept.version_id.to_string(), version_id);
}

#[tokio::test]
async fn a_database_of_stage_3b_keeps_its_sessions_through_the_fourteenth_migration() {
    use openseat_store::repo::{SamlRepo, SessionRepo};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
        .chain(UNDO_15)
        .chain(UNDO_14)
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let session = store
        .session_by_hash("value-1")
        .await
        .unwrap()
        .expect("the session of stage 1");
    assert_eq!(session.not_after, None);
    assert_eq!(store.saml_request("any").await.unwrap(), None);
    assert_eq!(store.delete_expired_saml_rows(NOW).await.unwrap(), 0);
}

#[tokio::test]
async fn a_database_before_the_sixteenth_migration_keeps_its_output_schedule_and_mail() {
    use openseat_store::repo::{MailRepo, RunRepo, ScheduleRepo, SpaceRepo};
    use openseat_types::id::RunId;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    {
        let store = SqliteStore::open(&path, NOW).await.unwrap();
        store.close().await;
    }
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
        .chain(UNDO_16)
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    // A published output, a schedule and mail settings, as the fifteenth
    // migration left them.
    let (space_id, version_id): (String, String) = sqlx::query_as(
        "SELECT versions.space_id, versions.id FROM versions
         JOIN spaces ON spaces.active_version_id = versions.id
         WHERE spaces.name = 'sales'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let run = RunId::new();
    for sql in [
        "INSERT INTO runs (id, created_at, updated_at, revision, space_id, version_id,
            version_number, trigger, attempt, state, node_id, params, params_given)
         VALUES (?1, 1, 2, 2, ?2, ?3, 1, 'api', 1, 'succeeded', 'node', '{\"year\":2026}', 0)",
        "INSERT INTO outputs (id, created_at, space_id, run_id, version_id, version_number,
            size, file_count, index_file)
         VALUES (?1, 3, ?2, ?1, ?3, 1, 10, 1, 'index.html')",
        "UPDATE spaces SET current_output_id = ?1 WHERE id = ?2 AND ?3 IS NOT NULL",
        "INSERT INTO schedules (space_id, created_at, updated_at, revision, key, mark, paused,
            last_fired_at, last_run_id, next_at)
         VALUES (?2, 4, 5, 3, 'old key', 70, 1, 60, ?1, 80 + 0 * length(?3))",
        "INSERT INTO space_mail (space_id, created_at, updated_at, revision, on_success,
            on_failure, set_by)
         VALUES (?2, 6, 7, 2, '[\"owner\"]', '[\"collaborators\"]', CASE WHEN ?1 = ?3 THEN ?1 END)",
    ] {
        sqlx::query(sql)
            .bind(run.to_string())
            .bind(&space_id)
            .bind(&version_id)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;

    let store = SqliteStore::open(&path, NOW).await.unwrap();
    assert_eq!(SqliteStore::schema_version(), 43);
    let sales = store.space_by_name("sales").await.unwrap().unwrap();
    let kept = store.run(run).await.unwrap().expect("the run");
    assert_eq!(kept.variant, "");
    assert_eq!(kept.revision, 2);
    let output = store
        .current_output(sales.id, "")
        .await
        .unwrap()
        .expect("the default's output");
    assert_eq!(output.run_id, run);
    assert_eq!((output.variant.as_str(), output.size), ("", 10));
    assert_eq!(store.current_output(sales.id, "apac").await.unwrap(), None);
    let schedule = store
        .schedule(sales.id)
        .await
        .unwrap()
        .expect("the schedule");
    assert_eq!(
        (schedule.created_at, schedule.updated_at, schedule.revision),
        (4, 5, 3)
    );
    assert_eq!((schedule.mark, schedule.paused), (70, true));
    assert_eq!(schedule.last_fired_at, Some(60));
    assert_eq!(schedule.last_run_id, Some(run));
    assert_eq!(schedule.next_at, Some(80));
    let mail = store
        .mail_settings(sales.id)
        .await
        .unwrap()
        .expect("the mail settings");
    assert_eq!(mail.revision, 2);
    assert_eq!(mail.on_success, ["owner"]);
    assert_eq!(mail.on_failure, ["collaborators"]);
    // The rebuilt tables are written as before.
    let mut next = sales.clone();
    next.settings.job.schedule = Some("0 8 * * *".to_owned());
    next.updated_at = NOW + 1;
    store.update_space(&next).await.unwrap();
    let moved = store.schedule(sales.id).await.unwrap().unwrap();
    assert_ne!(moved.key, "old key");
    assert!(moved.paused);
}

#[tokio::test]
async fn sqlite_stores_a_text_with_nul_as_it_is() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    let mut user = conformance_user();
    user.name = "nul\u{0}name".to_owned();
    user.email = Some("\u{0}".to_owned());
    store.insert_user(&user).await.unwrap();
    assert_eq!(store.user(user.id).await.unwrap().as_ref(), Some(&user));
    assert_eq!(
        store.user_by_name("nul\u{0}name").await.unwrap(),
        Some(user)
    );
    assert_eq!(store.user_by_name("nul").await.unwrap(), None);
}

#[tokio::test]
async fn the_schema_is_described_and_compared() {
    use openseat_store::conformance::schema::{Kind, differences};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let schema = store.schema().await.unwrap();
    // The tables of the twenty-one migrations and their record. A
    // migration that adds or drops a table changes this number: set it to
    // the new count, and describe the new table below if it holds a flag.
    // (`container_uids` and `images`, of the eighteenth, `remains`, of
    // the nineteenth, `nodes`, `node_beats` and `space_placement`, of
    // the twenty-first, and `placement_entries` and `bound_instances`, of
    // the twenty-third, `environment_claims`, `environment_builds`, `old_trees` and
    // `cache_claims`, of the twenty-fourth, `dashboard_codes` and
    // `dashboard_tokens`, of the twenty-sixth, `reviews`, of the twenty-seventh, and
    // `review_proofs`, of the twenty-eighth, and `space_hooks`, `space_notify` and
    // `notify_outbox`, of the thirty-first, and `hub_lock`, of the
    // thirty-eighth, hold none. `roles`, of the thirty-ninth, holds two, which
    // `FLAG_COLUMNS` lists, as the one of `galaxy_members`, `galaxy_volumes`
    // and `volume_mounts` each, of the fortieth, whose `galaxies` and
    // `space_offers` hold none. `volume_former_users`, of the forty-first,
    // holds one, and `space_generated_values`, of the forty-second, and
    // `cargo_cache_generations`, of the forty-third, none.)
    assert_eq!(
        schema.tables.len(),
        84,
        "the number of tables changed; update it here after a migration: {:?}",
        schema.tables.keys()
    );
    let users = &schema.tables["users"];
    assert_eq!(users.primary_key, ["id"]);
    // An image row is its backend's (C125(6)); an id is one space's.
    assert_eq!(schema.tables["images"].primary_key, ["backend", "image_id"]);
    assert_eq!(schema.tables["container_uids"].primary_key, ["uid"]);
    let name = users.columns.iter().find(|c| c.name == "name").unwrap();
    assert_eq!((&name.kind, name.not_null), (&Kind::Text, true));
    let counts = &schema.tables["mail_counts"];
    assert!(
        counts
            .unique
            .contains(&vec!["space_id".to_owned(), "hour".to_owned()])
            || counts
                .indexes
                .values()
                .any(|i| i.unique && i.columns == ["space_id", "hour"]),
        "{counts:?}"
    );
    // References with their actions, conditions of partial indexes, and
    // CHECK constraints, those added by a later ALTER TABLE included.
    let members = &schema.tables["group_members"];
    assert!(
        members.foreign_keys.iter().any(|r| r.columns == ["user_id"]
            && r.table == "users"
            && r.to == ["id"]
            && r.on_delete == "NO ACTION"),
        "{members:?}"
    );
    let primary = &schema.tables["addresses"].indexes["addresses_one_primary"];
    assert_eq!(primary.predicate.as_deref(), Some("is_primary = 1"));
    assert!(primary.unique);
    // A flag's own CHECK is part of its kind; other CHECKs are read.
    assert_eq!(schema.tables["saml_requests"].checks, Vec::<String>::new());
    assert_eq!(schema.tables["device_codes"].checks, Vec::<String>::new());
    assert_eq!(schema.tables["external_ids"].checks, ["only = 1"]);
    assert_eq!(
        schema.tables["content_sessions"].checks,
        ["(space_id IS NULL) = (address_id IS NULL)"]
    );
    // Defaults, as SQLite writes them.
    let default = |table: &str, column: &str| {
        schema.tables[table]
            .columns
            .iter()
            .find(|c| c.name == column)
            .unwrap()
            .default
            .clone()
    };
    assert_eq!(default("tokens", "form").as_deref(), Some("'hub'"));
    assert_eq!(default("users", "mail_off").as_deref(), Some("0"));
    assert_eq!(default("users", "name"), None);
    assert!(differences(&schema, &schema).is_empty());

    // An index more is found.
    let pool = one_connection(&path).await.unwrap();
    sqlx::query("CREATE INDEX users_by_email ON users (email)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let changed = store.schema().await.unwrap();
    let found: Vec<String> = differences(&schema, &changed)
        .into_iter()
        .map(|d| d.0)
        .collect();
    assert_eq!(found, ["index users_by_email of users: only on the right"]);
}

/// Every flag column of the migrations, and no other column, is read as a
/// flag: those of the store's list. Each is an `INTEGER NOT NULL` on
/// SQLite, and every column whose CHECK says it holds 0 or 1 is on the
/// list.
#[tokio::test]
async fn the_flags_of_the_schema_are_those_of_the_list() {
    use openseat_store::conformance::schema::Kind;
    use openseat_store::model::FLAG_COLUMNS;
    use std::collections::BTreeSet;
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    let schema = store.schema().await.unwrap();
    let read: BTreeSet<(String, String)> = schema
        .tables
        .iter()
        .flat_map(|(table, t)| {
            t.columns
                .iter()
                .filter(|c| c.kind == Kind::Flag)
                .map(move |c| (table.clone(), c.name.clone()))
        })
        .collect();
    let listed: BTreeSet<(String, String)> = FLAG_COLUMNS
        .iter()
        .map(|(t, c)| ((*t).to_owned(), (*c).to_owned()))
        .collect();
    assert_eq!(read, listed);
    assert_eq!(
        listed.len(),
        FLAG_COLUMNS.len(),
        "no column is listed twice"
    );
    // The fourteen of the plan, the two flags of a rebuild (stage 4), and
    // whether a run has a deadline (stage 5, piece 5.2d1), and the two
    // flags of a role (AC2), and the five of galaxies: whether a rule
    // is bound, a member is a direct owner, a volume has shared writers, a
    // mount may only read and a former one could write.
    assert_eq!(listed.len(), 24);

    // On SQLite each is an integer that may not be null.
    let pool = one_connection(&dir.path().join("hub.db")).await.unwrap();
    for (table, column) in FLAG_COLUMNS {
        let (declared, not_null): (String, i64) =
            sqlx::query_as("SELECT type, \"notnull\" FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            (declared.as_str(), not_null),
            ("INTEGER", 1),
            "{table}.{column}"
        );
    }
    // A CHECK that a column holds 0 or 1 is on a listed column.
    let sqls: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_schema WHERE type = 'table' AND sql IS NOT NULL",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut found = 0;
    for (table, sql) in sqls {
        let Some(described) = schema.tables.get(&table) else {
            continue;
        };
        for column in &described.columns {
            if sql.contains(&format!("CHECK ({} IN (0, 1))", column.name)) {
                found += 1;
                assert!(
                    listed.contains(&(table.clone(), column.name.clone())),
                    "{table}.{}",
                    column.name
                );
            }
        }
    }
    assert_eq!(found, 2, "the two flags with a CHECK of their own");
    pool.close().await;
}

/// One writer, one step at a time: a version deleted first is refused
/// when it is made active after. SQLite let it be, until stage 5.
#[tokio::test]
async fn a_version_deleted_first_is_not_made_active_after() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    conformance::crud::a_deleted_version_is_never_made_active(&store).await;
}

/// One writer, one step at a time: an activation with a space read
/// before a change of settings is refused and writes nothing.
#[tokio::test]
async fn a_stale_activation_is_refused() {
    let dir = TempDir::new().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    conformance::runs::a_stale_activation_writes_nothing(&store).await;
}

/// The activation checks how many rows its compare-and-set changed. With
/// one writer the revision read before it already refuses a stale space,
/// so a trigger that ignores the update stands for a second writer coming
/// between the two: the check alone refuses it, and nothing is written.
#[tokio::test]
async fn an_activation_that_changes_no_row_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    conformance::runs::an_activation_that_changes_no_row_writes_nothing(
        &store,
        async |next: &openseat_store::model::Space| {
            // The activation's time marks its update, and no other.
            assert_eq!(next.updated_at, 1_800_000_000_003);
            let pool = one_connection(&path).await.unwrap();
            sqlx::query(
                "CREATE TRIGGER hold_the_activation BEFORE UPDATE ON spaces
                 WHEN NEW.updated_at = 1800000000003 BEGIN SELECT RAISE(IGNORE); END",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        },
    )
    .await;
}

/// [5.2d1, C102] The take of a run reads the holder of its space.
#[tokio::test]
async fn a_held_space_s_run_is_taken_by_its_holder() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    conformance::runs::a_held_space_s_run_is_taken_by_its_holder(
        &store,
        async |space: openseat_types::id::SpaceId, holder: &str| {
            let pool = one_connection(&path).await.unwrap();
            sqlx::query(
                "INSERT INTO space_placement (space_id, revision, wanted, minimum, holder)
                 VALUES (?, 1, 0, 0, ?)",
            )
            .bind(space.to_string())
            .bind(holder)
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        },
    )
    .await;
    let pool = one_connection(&path).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM space_placement")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the placement row went with its space");
    pool.close().await;
}

/// The race cases fail on a method that reads, decides and writes without
/// a guard. These methods are written here only, over several connections
/// to one SQLite file, as a second database's would run.
mod naive {
    use super::*;
    use openseat_store::model::{
        EndWrites, EndedRun, ForeignBundle, MailCount, Millis, OutboxRow, Run, SpaceMail, User,
    };
    use openseat_store::repo::{ForeignBundleRepo, MailRepo, SpaceRepo, StoreResult};
    use openseat_types::ErrorCode;
    use openseat_types::api::runs::RunState;
    use openseat_types::id::{DeploymentId, ForeignBundleId, MailId, RunId, UserId};
    use sqlx::Row;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
    use std::future::Future;
    use std::time::Duration;

    /// The real store, and naive methods beside it on connections of their
    /// own.
    #[derive(Clone)]
    struct Naive {
        real: SqliteStore,
        pool: SqlitePool,
    }

    fn failed(e: sqlx::Error) -> StoreError {
        StoreError::Unavailable(e.to_string())
    }

    async fn open(dir: &TempDir) -> (Naive, SpaceId, Vec<UserId>) {
        let path = dir.path().join("hub.db");
        let real = SqliteStore::open(&path, NOW).await.unwrap();
        let owner = conformance_user();
        real.insert_user(&owner).await.unwrap();
        let mut uploaders = Vec::new();
        for n in 0..16 {
            let mut one = conformance_user();
            one.id = UserId::new();
            one.name = format!("uploader-{n}");
            real.insert_user(&one).await.unwrap();
            uploaders.push(one.id);
        }
        let space = openseat_store::model::Space {
            id: SpaceId::new(),
            created_at: NOW,
            updated_at: NOW,
            revision: 1,
            name: "sales".parse().unwrap(),
            content_type: "fastapi".to_owned(),
            kind: openseat_store::model::SpaceKind::Service,
            title: None,
            external: None,
            owner: openseat_store::model::Owner::User(owner.id),
            visibility: openseat_types::project::Visibility::Private,
            settings: Default::default(),
            active_version_id: None,
            secrets_revision: 0,
            node_id: "node-1".to_owned(),
            backend: None,
        };
        real.insert_space(&space).await.unwrap();
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .unwrap();
        (Naive { real, pool }, space.id, uploaders)
    }

    /// Runs a race and returns its panic's message; fails if it passed.
    async fn message_of_failure(race: impl Future<Output = ()> + Send + 'static) -> String {
        let Err(e) = tokio::spawn(race).await else {
            panic!("the race passed on a naive method");
        };
        let panic = e.into_panic();
        panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_mail_count_read_and_then_written_loses_counts() {
        let dir = TempDir::new().unwrap();
        let (naive, space, _) = open(&dir).await;
        let message = message_of_failure(async move {
            conformance::mail::hourly_counts_raced(&naive, space).await;
        })
        .await;
        // The Hub's count fails first: its key has no space, and the
        // unique rule of SQLite, as of most databases, does not hold for it.
        assert!(
            message.contains("of None is told another count")
                || message.contains("the total of None")
                || message.contains("one row for the Hub"),
            "the race failed for another reason: {message}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_count_then_insert_without_a_guard_passes_the_limit() {
        let dir = TempDir::new().unwrap();
        let (naive, space, uploaders) = open(&dir).await;
        let message = message_of_failure(async move {
            conformance::concurrency::foreign_bundles_raced(&naive, space, &uploaders).await;
        })
        .await;
        assert!(
            message.contains("more or fewer than its limit"),
            "the race failed for another reason: {message}"
        );
    }

    /// Reads the count, then writes it plus the addition: two statements
    /// with nothing between them.
    impl MailRepo for Naive {
        async fn add_mail_count(
            &self,
            space: Option<SpaceId>,
            hour: Millis,
            add: MailCount,
        ) -> StoreResult<MailCount> {
            let before = self.mail_count(space, hour).await?;
            let stored: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM mail_counts WHERE space_id IS ? AND hour = ?")
                    .bind(space.map(|s| s.to_string()))
                    .bind(hour)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(failed)?;
            let text = if stored.is_some() {
                "UPDATE mail_counts SET sent = ?3, dropped = ?4, exempt = ?5, follow = ?6
                 WHERE space_id IS ?1 AND hour = ?2"
            } else {
                "INSERT INTO mail_counts (space_id, hour, sent, dropped, exempt, follow)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            };
            sqlx::query(text)
                .bind(space.map(|s| s.to_string()))
                .bind(hour)
                .bind(before.sent + add.sent)
                .bind(before.dropped + add.dropped)
                .bind(before.exempt + add.exempt)
                .bind(before.follow + add.follow)
                .execute(&self.pool)
                .await
                .map_err(failed)?;
            Ok(before)
        }

        async fn mail_count(&self, space: Option<SpaceId>, hour: Millis) -> StoreResult<MailCount> {
            let row = sqlx::query(
                "SELECT sent, dropped, exempt, follow FROM mail_counts
                 WHERE space_id IS ? AND hour = ?",
            )
            .bind(space.map(|s| s.to_string()))
            .bind(hour)
            .fetch_optional(&self.pool)
            .await
            .map_err(failed)?;
            Ok(row.map_or_else(MailCount::default, |r| MailCount {
                sent: r.get(0),
                dropped: r.get(1),
                exempt: r.get(2),
                follow: r.get(3),
            }))
        }

        async fn delete_mail_counts_before(&self, hour: Millis) -> StoreResult<u64> {
            self.real.delete_mail_counts_before(hour).await
        }

        async fn variant_mail_settings(
            &self,
            space: SpaceId,
            variant: &str,
        ) -> StoreResult<Option<SpaceMail>> {
            self.real.variant_mail_settings(space, variant).await
        }

        async fn put_mail_settings(
            &self,
            settings: &SpaceMail,
            expected: i64,
        ) -> StoreResult<Option<SpaceMail>> {
            self.real.put_mail_settings(settings, expected).await
        }

        async fn end_run(
            &self,
            run: &Run,
            expected: RunState,
            writes: &EndWrites,
        ) -> StoreResult<EndedRun> {
            self.real.end_run(run, expected, writes).await
        }

        async fn end_run_as(
            &self,
            run: &Run,
            writes: &EndWrites,
            node: &openseat_store::model::NodeId,
            event: Option<&openseat_types::event::Event>,
        ) -> StoreResult<openseat_store::model::Ended> {
            self.real.end_run_as(run, writes, node, event).await
        }

        async fn enqueue_follow_mail(
            &self,
            space: SpaceId,
            owner: UserId,
            commit: &str,
            reason: ErrorCode,
            deployment: Option<DeploymentId>,
            now: Millis,
        ) -> StoreResult<()> {
            self.real
                .enqueue_follow_mail(space, owner, commit, reason, deployment, now)
                .await
        }

        async fn due_mail(&self, now: Millis, limit: u32) -> StoreResult<Vec<OutboxRow>> {
            self.real.due_mail(now, limit).await
        }

        async fn mail_of_run(&self, run: RunId) -> StoreResult<Vec<OutboxRow>> {
            self.real.mail_of_run(run).await
        }

        async fn mark_mail_done(
            &self,
            run: RunId,
            done: &[String],
            given_up: i64,
        ) -> StoreResult<()> {
            self.real.mark_mail_done(run, done, given_up).await
        }

        async fn delete_mail(&self, ids: &[MailId]) -> StoreResult<()> {
            self.real.delete_mail(ids).await
        }

        async fn postpone_mail(
            &self,
            ids: &[MailId],
            attempts: i64,
            next_attempt_at: Millis,
            done: &[String],
            given_up: i64,
        ) -> StoreResult<()> {
            self.real
                .postpone_mail(ids, attempts, next_attempt_at, done, given_up)
                .await
        }

        async fn set_mail_off(&self, user: UserId, off: bool, now: Millis) -> StoreResult<User> {
            self.real.set_mail_off(user, off, now).await
        }
    }

    /// Counts what the space holds, then inserts: two statements with
    /// nothing between them.
    impl ForeignBundleRepo for Naive {
        async fn put_foreign_bundle(
            &self,
            bundle: &ForeignBundle,
            _keep: &[ForeignBundleId],
            max: usize,
        ) -> StoreResult<Vec<ForeignBundle>> {
            let held: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM foreign_bundles WHERE space_id = ?")
                    .bind(bundle.space_id.to_string())
                    .fetch_one(&self.pool)
                    .await
                    .map_err(failed)?;
            if held as usize >= max {
                return Err(StoreError::InProgress);
            }
            sqlx::query(
                "INSERT INTO foreign_bundles (id, created_at, space_id, format, size,
                    uploaded_by, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(bundle.id.to_string())
            .bind(bundle.created_at)
            .bind(bundle.space_id.to_string())
            .bind(&bundle.format)
            .bind(bundle.size)
            .bind(bundle.uploaded_by.to_string())
            .bind(bundle.expires_at)
            .execute(&self.pool)
            .await
            .map_err(failed)?;
            Ok(Vec::new())
        }

        async fn foreign_bundle(&self, id: ForeignBundleId) -> StoreResult<Option<ForeignBundle>> {
            self.real.foreign_bundle(id).await
        }

        async fn held_foreign_bundles(&self, space: SpaceId) -> StoreResult<Vec<ForeignBundle>> {
            self.real.held_foreign_bundles(space).await
        }

        async fn list_foreign_bundles(&self) -> StoreResult<Vec<ForeignBundle>> {
            self.real.list_foreign_bundles().await
        }

        async fn delete_foreign_bundle(&self, id: ForeignBundleId) -> StoreResult<bool> {
            self.real.delete_foreign_bundle(id).await
        }
    }
}

/// The schema of a database, as names and columns: the text SQLite keeps
/// of a table changes in form when a column is dropped, its meaning not.
async fn schema(pool: &sqlx::SqlitePool) -> Vec<String> {
    let objects: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT type, name, tbl_name, sql FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut out = Vec::new();
    for (kind, name, table, sql) in objects {
        if kind == "table" {
            let columns: Vec<(String, String, i64, Option<String>, i64)> = sqlx::query_as(
                "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info(?)",
            )
            .bind(&name)
            .fetch_all(pool)
            .await
            .unwrap();
            out.push(format!("table {name} {columns:?}"));
            let keys: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "SELECT \"table\", \"from\", \"to\" FROM pragma_foreign_key_list(?)",
            )
            .bind(&name)
            .fetch_all(pool)
            .await
            .unwrap();
            out.push(format!("keys {name} {keys:?}"));
        } else {
            out.push(format!("{kind} {name} on {table}: {sql:?}"));
        }
    }
    out
}

/// A database with migrations 1 to 16 applied as their files say.
async fn database_at_16(path: &std::path::Path) -> sqlx::SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .foreign_keys(false),
        )
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE schema_migrations (
            number INTEGER PRIMARY KEY NOT NULL,
            applied_at INTEGER NOT NULL
        ) STRICT",
    )
    .execute(&pool)
    .await
    .unwrap();
    for sql in [
        include_str!("../migrations/sqlite/0001_initial.sql"),
        include_str!("../migrations/sqlite/0002_stage_2a.sql"),
        include_str!("../migrations/sqlite/0003_jobs.sql"),
        include_str!("../migrations/sqlite/0004_addresses.sql"),
        include_str!("../migrations/sqlite/0005_device_prefix.sql"),
        include_str!("../migrations/sqlite/0006_custom_domains.sql"),
        include_str!("../migrations/sqlite/0007_integrations.sql"),
        include_str!("../migrations/sqlite/0008_hub_socket.sql"),
        include_str!("../migrations/sqlite/0009_scheduler.sql"),
        include_str!("../migrations/sqlite/0010_mail.sql"),
        include_str!("../migrations/sqlite/0011_follow.sql"),
        include_str!("../migrations/sqlite/0012_foreign_bundles.sql"),
        include_str!("../migrations/sqlite/0013_connect_tokens.sql"),
        include_str!("../migrations/sqlite/0014_saml.sql"),
        include_str!("../migrations/sqlite/0015_params.sql"),
        include_str!("../migrations/sqlite/0016_variants.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    }
    pool
}

async fn database_at_17(path: &std::path::Path) -> sqlx::SqlitePool {
    let pool = database_at_16(path).await;
    sqlx::raw_sql(include_str!("../migrations/sqlite/0017_backends.sql"))
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn database_at_18(path: &std::path::Path) -> sqlx::SqlitePool {
    let pool = database_at_17(path).await;
    sqlx::raw_sql(include_str!("../migrations/sqlite/0018_podman.sql"))
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn database_at_19(path: &std::path::Path) -> sqlx::SqlitePool {
    let pool = database_at_18(path).await;
    sqlx::raw_sql(include_str!("../migrations/sqlite/0019_remains.sql"))
        .execute(&pool)
        .await
        .unwrap();
    pool
}

#[tokio::test]
async fn the_twentieth_migration_undone_gives_the_schema_of_19_back() {
    let dir = TempDir::new().unwrap();
    let at_19 = database_at_19(&dir.path().join("19.db")).await;
    let want = schema(&at_19).await;
    at_19.close().await;
    assert!(!want.iter().any(|line| line.contains("installation")));

    let path = dir.path().join("hub.db");
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    let pool = one_connection(&path).await.unwrap();
    assert!(
        schema(&pool)
            .await
            .iter()
            .any(|l| l.contains("installation"))
    );
    for sql in UNDO_20 {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    assert_eq!(schema(&pool).await, want);
    pool.close().await;
    // And forward again.
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
}

#[tokio::test]
async fn the_nineteenth_migration_undone_gives_the_schema_of_18_back() {
    let dir = TempDir::new().unwrap();
    let at_18 = database_at_18(&dir.path().join("18.db")).await;
    let want = schema(&at_18).await;
    at_18.close().await;
    assert!(!want.iter().any(|line| line.contains("remains")));

    let path = dir.path().join("hub.db");
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    let pool = one_connection(&path).await.unwrap();
    assert!(schema(&pool).await.iter().any(|l| l.contains("remains")));
    for sql in UNDO_20.into_iter().chain(UNDO_19) {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    assert_eq!(schema(&pool).await, want);
    pool.close().await;
    // And forward again.
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
}

#[tokio::test]
async fn the_eighteenth_migration_undone_gives_the_schema_of_17_back() {
    let dir = TempDir::new().unwrap();
    let at_17 = database_at_17(&dir.path().join("17.db")).await;
    let want = schema(&at_17).await;
    at_17.close().await;
    assert!(!want.iter().any(|line| line.contains("container_uid")));

    let path = dir.path().join("hub.db");
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    let pool = one_connection(&path).await.unwrap();
    assert!(schema(&pool).await.iter().any(|l| l.contains("images")));
    for sql in UNDO_20.into_iter().chain(UNDO_19).chain(UNDO_18) {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    assert_eq!(schema(&pool).await, want);
    pool.close().await;
    // And forward again.
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
}

#[tokio::test]
async fn the_seventeenth_migration_undone_gives_the_schema_of_16_back() {
    let dir = TempDir::new().unwrap();
    let at_16 = database_at_16(&dir.path().join("16.db")).await;
    let want = schema(&at_16).await;
    at_16.close().await;
    assert!(!want.iter().any(|line| line.contains("backend")));

    let path = dir.path().join("hub.db");
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    let pool = one_connection(&path).await.unwrap();
    assert!(
        schema(&pool)
            .await
            .iter()
            .any(|l| l.contains("rebuild_spaces"))
    );
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    assert_eq!(schema(&pool).await, want);
    pool.close().await;
    // And forward again.
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
}

#[tokio::test]
async fn a_database_of_stage_3d_takes_backends_and_changes_nothing_until_assigned() {
    use openseat_store::repo::{BackendRepo, IntegrationRepo, SpaceRepo};
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    stage_1_database(&path).await;
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
    let pool = one_connection(&path).await.unwrap();
    for sql in UNDO_20
        .into_iter()
        .chain(UNDO_19)
        .chain(UNDO_18)
        .chain(UNDO_17)
    {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    // As stage 3d leaves it: a deployed space with its version, a space
    // with nothing deployed, an environment of the version, and the
    // owner's approval.
    sqlx::raw_sql(
        "INSERT INTO environments (id, created_at, updated_at, revision, key, kind,
             private_space_id, state, size, last_used_at)
         VALUES ('018f0000-0000-7000-8000-0000000000b0', 80, 81, 2, 'key-sales', 'python_uv',
             NULL, 'ready', 100, 81);
         UPDATE versions SET environment_id = '018f0000-0000-7000-8000-0000000000b0'
         WHERE id = '018f0000-0000-7000-8000-000000000070';
         INSERT INTO space_hub (space_id, updated_at, revision, self_access,
             approved_version_id, approved_settings, approved_secrets_revision, approved_by,
             approved_version_at, approved_settings_at, approved_secrets_at)
         VALUES ('018f0000-0000-7000-8000-000000000050', 90, 3, 1,
             '018f0000-0000-7000-8000-000000000070', 'digest', 0,
             '018f0000-0000-7000-8000-000000000001', 90, 90, 90);",
    )
    .execute(&pool)
    .await
    .unwrap();
    const ROWS: &str = "SELECT 'space ' || id || ' ' || revision || ' ' || updated_at FROM spaces
        UNION ALL SELECT 'version ' || id || ' ' || number || ' ' || environment_id FROM versions
        UNION ALL SELECT 'environment ' || id || ' ' || revision || ' ' || updated_at
            FROM environments
        UNION ALL SELECT 'approval ' || space_id || ' ' || revision || ' ' || updated_at
            || ' ' || approved_version_id || ' ' || approved_by FROM space_hub
        ORDER BY 1";
    let before: Vec<String> = sqlx::query_scalar(ROWS).fetch_all(&pool).await.unwrap();
    pool.close().await;

    // The migration runs; no row has a backend, and no row changed.
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let sales = store.space_by_name("sales").await.unwrap().unwrap();
    let empty = store.space_by_name("empty").await.unwrap().unwrap();
    assert_eq!((sales.backend.clone(), empty.backend.clone()), (None, None));
    assert_eq!(sales.revision, 4);
    let version = sales.active_version_id.unwrap();
    assert_eq!(store.version_backend(version).await.unwrap(), None);
    assert_eq!(store.environment_backend("key-sales").await.unwrap(), None);
    assert_eq!(
        store.space_hub(sales.id).await.unwrap().approved.backend,
        None
    );
    assert!(store.backends().await.unwrap().is_empty());
    assert_eq!(store.unassigned().await.unwrap(), 1);

    // Without `[[backends]]` the Hub has one backend, `default`, and every
    // row lands on it; the space never deployed stays on none.
    let clashes = store
        .sync_backends(&[("default".to_owned(), "systemd".to_owned())], NOW)
        .await
        .unwrap();
    assert!(clashes.is_empty());
    assert_eq!(store.assign_unassigned("default", NOW).await.unwrap(), 1);
    let sales = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(sales.backend.as_deref(), Some("default"));
    assert_eq!(store.space_backend(empty.id).await.unwrap(), None);
    assert_eq!(
        store.version_backend(version).await.unwrap().as_deref(),
        Some("default")
    );
    assert_eq!(
        store
            .environment_backend("key-sales")
            .await
            .unwrap()
            .as_deref(),
        Some("default")
    );
    let hub = store.space_hub(sales.id).await.unwrap();
    assert_eq!(hub.approved.backend.as_deref(), Some("default"));
    assert!(hub.self_access);
    assert_eq!(store.unassigned().await.unwrap(), 0);
    store.close().await;

    // The assignment changed no revision and no other value.
    let pool = one_connection(&path).await.unwrap();
    let after: Vec<String> = sqlx::query_scalar(ROWS).fetch_all(&pool).await.unwrap();
    assert_eq!(after, before);
    pool.close().await;
}

/// [6.3-A, C37, L2] Migration 37 backfills what each open row made before
/// it takes, from the pod its row records: the sum of its containers'
/// memory limits. After it, a counted insert counts those rows' memory
/// as it counts a newer row's; a closed row and a row whose record is no
/// JSON count none.
#[tokio::test]
async fn the_open_rows_before_migration_37_count_their_pods_memory() {
    use openseat_store::model::{Inserted, RemoteState, Room};
    use openseat_store::repo::RemoteRepo;
    fn sent_with(limits: &[&str]) -> String {
        let containers: Vec<serde_json::Value> = limits
            .iter()
            .map(|m| serde_json::json!({ "name": "c", "resources": { "limits": { "memory": m } } }))
            .collect();
        serde_json::json!({ "pod": { "kind": "Pod", "spec": { "containers": containers } } })
            .to_string()
    }

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let gib = 1u64 << 30;
    let pod = gib + (64u64 << 20);
    for (state, text) in [
        (RemoteState::Ready, sent_with(&[&gib.to_string(), "64Mi"])),
        (RemoteState::Creating, sent_with(&["1Gi", "65536Ki"])),
        (RemoteState::Closed, sent_with(&["1Gi", "64Mi"])),
        (RemoteState::Ready, "not json".to_owned()),
    ] {
        let mut row = conformance::remote::instance("member-a", 1);
        row.state = state;
        row.sent_pod = Some(text);
        assert!(store.insert_remote_instance(&row).await.unwrap());
    }
    store.close().await;
    drop(store);
    // The database as the release before left it.
    let pool = one_connection(&path).await.unwrap();
    for statement in [
        openseat_store::testing_galaxies::UNDO_ON_SQLITE,
        "DROP TABLE roles",
        "DROP TABLE access_revision",
        "ALTER TABLE groups DROP COLUMN server_role",
        "DELETE FROM schema_migrations WHERE number = 39",
        "DROP TABLE hub_lock",
        "DELETE FROM schema_migrations WHERE number = 38",
        "DROP INDEX remote_instances_member",
        "DROP TABLE remote_room",
        "DROP TABLE remote_capacity",
        "DELETE FROM schema_migrations WHERE number = 37",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let room = |memory| Room {
        max_instances: 100,
        max_memory: Some(2 * pod + 100),
        memory,
    };
    let mut row = conformance::remote::instance("member-b", 1);
    assert_eq!(
        store
            .insert_counted_remote_instance(&row, &room(100))
            .await
            .unwrap(),
        Inserted::Stored
    );
    row.id = openseat_types::id::InstanceId::new();
    assert_eq!(
        store
            .insert_counted_remote_instance(&row, &room(1))
            .await
            .unwrap(),
        Inserted::Full,
        "the rows made before the migration count no memory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_key_this_release_does_not_know_reads_as_no_access_and_is_kept() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("hub.db");
    role_keys::run(|| {
        let path = path.clone();
        async move { openseat_store::HubStore::from(SqliteStore::open(&path, NOW).await.unwrap()) }
    })
    .await;
}

/// A store of this release, as the cases of the roles open it.
async fn hub_store(dir: &TempDir) -> openseat_store::HubStore {
    openseat_store::HubStore::from(
        SqliteStore::open(&dir.path().join("hub.db"), NOW)
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn a_role_this_release_cannot_fully_read_keeps_what_it_knows() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::roles::a_role_this_release_cannot_fully_read_keeps_what_it_knows(&store).await;
}

#[tokio::test]
async fn an_update_keeps_the_permissions_this_release_does_not_know() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::roles::an_update_keeps_the_permissions_this_release_does_not_know(&store).await;
}

#[tokio::test]
async fn other_text_still_reads_as_unknown_and_is_kept() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::roles::other_text_still_reads_as_unknown_and_is_kept(&store).await;
}

#[tokio::test]
async fn the_groups_that_hold_a_server_role_are_listed() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::roles::the_groups_that_hold_a_server_role_are_listed(&store).await;
}

#[tokio::test]
async fn a_role_in_use_is_moved_to_its_replacement_in_one_step() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::roles::a_role_in_use_is_moved_to_its_replacement_in_one_step(&store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_kind_this_release_does_not_know_is_read_listed_and_kept() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::crud::an_environment_kind_this_release_does_not_know_is_read_listed_and_kept(
        &store,
    )
    .await;
}

#[tokio::test]
async fn the_newer_schema_is_read_and_never_corrupt() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_newer_schema_is_read_and_never_corrupt(&store)).await;
}

#[tokio::test]
async fn an_owner_of_both_kinds_or_none_is_unknown() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::an_owner_of_both_kinds_or_none_is_unknown(&store)).await;
}

#[tokio::test]
async fn an_older_build_deletes_a_space_with_a_value() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::generated::an_older_build_deletes_a_space_with_a_value(&store).await;
}

#[tokio::test]
async fn an_older_build_deletes_a_space_with_a_generation() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    conformance::cargo_caches::an_older_build_deletes_a_space_with_a_generation(&store).await;
}

#[tokio::test]
async fn a_database_without_galaxies_reads_as_before() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_database_without_galaxies_reads_as_before(&store)).await;
}

#[tokio::test]
async fn a_handle_open_before_the_change_reads_after_it() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_handle_open_before_the_change_reads_after_it(&store)).await;
}

#[tokio::test]
async fn no_write_changes_a_space_of_an_unknown_owner() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::no_write_changes_a_space_of_an_unknown_owner(&store)).await;
}

#[tokio::test]
async fn hub_wide_deletes_reach_a_galaxys_space() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::hub_wide_deletes_reach_a_galaxys_space(&store)).await;
}

#[tokio::test]
async fn a_bond_or_a_control_revision_out_of_place_is_refused() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_bond_or_a_control_revision_out_of_place_is_refused(&store))
        .await;
}

#[tokio::test]
async fn the_clean_up_leaves_a_space_of_an_unknown_owner() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_clean_up_leaves_a_space_of_an_unknown_owner(&store)).await;
}

#[tokio::test]
async fn the_upgrade_gives_a_galaxys_space_no_backend() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_upgrade_gives_a_galaxys_space_no_backend(&store)).await;
}

#[tokio::test]
async fn a_role_a_galaxy_names_is_in_use_and_a_replaced_one_keeps_the_bond() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(
        conformance::galaxies::a_role_a_galaxy_names_is_in_use_and_a_replaced_one_keeps_the_bond(
            &store,
        ),
    )
    .await;
}

#[tokio::test]
async fn a_notification_recorded_for_an_unknown_owner_is_not_written() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(
        conformance::galaxies::a_notification_recorded_for_an_unknown_owner_is_not_written(&store),
    )
    .await;
}

#[tokio::test]
async fn the_upgrade_changes_no_space() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_upgrade_changes_no_space(
        store,
        async || hub_store(&dir).await,
    ))
    .await;
}

/// The test support that takes migration 40 out leaves the schema that the
/// files of migrations 1 to 39 make.
#[tokio::test]
async fn the_fortieth_migration_undone_gives_the_schema_of_39_back() {
    let dir = TempDir::new().unwrap();
    let at_39 = database_at_19(&dir.path().join("39.db")).await;
    let mut files: Vec<_> = std::fs::read_dir(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/sqlite"),
    )
    .unwrap()
    .map(|entry| entry.unwrap().path())
    .filter(|path| {
        let name = path.file_name().unwrap().to_str().unwrap();
        ("0020".."0040").contains(&&name[..4])
    })
    .collect();
    files.sort();
    assert_eq!(files.len(), 20);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(text))
            .execute(&at_39)
            .await
            .unwrap();
    }
    let want = schema(&at_39).await;
    at_39.close().await;
    assert!(!want.iter().any(|line| line.contains("galax")));

    let store = hub_store(&dir).await;
    store.close().await;
    drop(store);
    let pool = one_connection(&dir.path().join("hub.db")).await.unwrap();
    assert!(schema(&pool).await.iter().any(|l| l.contains("galax")));
    sqlx::raw_sql(openseat_store::testing_galaxies::UNDO_ON_SQLITE)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(schema(&pool).await, want);
    pool.close().await;
    // And forward again.
    hub_store(&dir).await.close().await;
}

#[tokio::test]
async fn a_space_has_exactly_one_owner() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_space_has_exactly_one_owner(&store)).await;
}

#[tokio::test]
async fn the_seeded_galaxy_roles_are_the_catalogues() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_seeded_galaxy_roles_are_the_catalogues(&store)).await;
}

#[tokio::test]
async fn a_name_of_a_connect_item_is_free_in_another_galaxy() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_name_of_a_connect_item_is_free_in_another_galaxy(&store))
        .await;
}

#[tokio::test]
async fn a_galaxy_is_made_with_its_first_owner() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_galaxy_is_made_with_its_first_owner(&store)).await;
}

#[tokio::test]
async fn a_galaxy_is_changed_and_deleted_at_the_revision_read() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_galaxy_is_changed_and_deleted_at_the_revision_read(&store))
        .await;
}

#[tokio::test]
async fn the_prefix_of_a_galaxys_addresses_is_kept_free() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_prefix_of_a_galaxys_addresses_is_kept_free(&store)).await;
}

#[tokio::test]
async fn the_last_direct_owner_stays() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_last_direct_owner_stays(&store)).await;
}

#[tokio::test]
async fn members_go_with_their_account_or_group() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::members_go_with_their_account_or_group(&store)).await;
}

#[tokio::test]
async fn a_change_of_control_moves_the_control_revision() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_change_of_control_moves_the_control_revision(&store)).await;
}

#[tokio::test]
async fn a_member_is_a_principal_and_a_role_that_exist() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_member_is_a_principal_and_a_role_that_exist(&store)).await;
}

#[tokio::test]
async fn a_galaxy_role_has_the_shape_of_the_design() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_galaxy_role_has_the_shape_of_the_design(&store)).await;
}

#[tokio::test]
async fn a_galaxy_role_in_use_is_not_deleted() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_galaxy_role_in_use_is_not_deleted(
        &store,
    ))
    .await;
}

#[tokio::test]
async fn the_row_of_an_account_that_is_gone_is_nobody() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::the_row_of_an_account_that_is_gone_is_nobody(&store)).await;
}

#[tokio::test]
async fn a_member_changes_at_the_revision_read() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_member_changes_at_the_revision_read(&store)).await;
}

#[tokio::test]
async fn a_space_is_made_in_a_galaxy() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_space_is_made_in_a_galaxy(&store)).await;
}

#[tokio::test]
async fn a_space_moves_in_and_out() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_space_moves_in_and_out(&store)).await;
}

#[tokio::test]
async fn a_move_that_cannot_be_is_refused() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_move_that_cannot_be_is_refused(
        &store,
    ))
    .await;
}

#[tokio::test]
async fn an_owner_attachment_stops_a_move_in() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::an_owner_attachment_stops_a_move_in(
        &store,
    ))
    .await;
}

#[tokio::test]
async fn an_attachment_is_of_the_owner_that_was_read() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::an_attachment_is_of_the_owner_that_was_read(&store)).await;
}

#[tokio::test]
async fn a_galaxys_space_has_no_owners_act() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_galaxys_space_has_no_owners_act(
        &store,
    ))
    .await;
}

#[tokio::test]
async fn a_deployment_under_way_stops_a_move() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_deployment_under_way_stops_a_move(
        &store,
    ))
    .await;
}

#[tokio::test]
async fn a_change_or_a_backends_move_under_way_stops_a_move() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_change_or_a_backends_move_under_way_stops_a_move(&store))
        .await;
}

#[tokio::test]
async fn an_offer_ends() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::an_offer_ends(&store)).await;
}

#[tokio::test]
async fn self_access_ends_with_a_move() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::self_access_ends_with_a_move(&store)).await;
}

#[tokio::test]
async fn an_offer_ends_with_its_maker() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::an_offer_ends_with_its_maker(&store)).await;
}

#[tokio::test]
async fn offers_and_mounts_go_with_their_account_or_space() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::offers_and_mounts_go_with_their_account_or_space(&store)).await;
}

#[tokio::test]
async fn max_spaces_holds() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::max_spaces_holds(&store)).await;
}

#[tokio::test]
async fn a_bound_rule_is_kept_by_a_write_of_the_access_list() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_bound_rule_is_kept_by_a_write_of_the_access_list(&store))
        .await;
}

#[tokio::test]
async fn a_grant_for_a_galaxys_space_has_its_control_revision() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::galaxies::a_grant_for_a_galaxys_space_has_its_control_revision(&store))
        .await;
}

#[tokio::test]
async fn a_volume_of_a_newer_release_is_left() {
    let dir = TempDir::new().unwrap();
    let store = hub_store(&dir).await;
    Box::pin(conformance::volumes::a_volume_of_a_newer_release_is_left(
        &store,
    ))
    .await;
}
