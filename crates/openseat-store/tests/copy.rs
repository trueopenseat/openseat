//! The copy between databases (stage 5, pieces 5.1-D1 and 5.1-D2): the
//! compiled-in list of tables against the schema the migrations make,
//! copies to Postgres of every database the conformance suite writes on
//! SQLite, and the copy back of each into a new SQLite file.
//!
//! The Postgres tests use the server `OPENSEAT_TEST_POSTGRES` names; they
//! say they are skipped without one, and fail where
//! `OPENSEAT_REQUIRE_POSTGRES=1`.

use openseat_store::copy::{self, CopyError, NOT_COPIED, TABLES};
use openseat_store::sqlite::SqliteStore;
use std::path::Path;

const NOW: i64 = 1_800_000_000_000;

/// The list is the schema of SQLite: a migration that adds a table or a
/// column, or changes a column's kind or an index, fails here until the
/// list knows it. Nothing is listed by hand here: the schema is read from
/// the catalogue of a database the migrations made.
#[tokio::test]
async fn the_list_is_the_schema_the_sqlite_migrations_make() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("hub.db"), NOW)
        .await
        .unwrap();
    let schema = store.schema().await.unwrap();
    store.close().await;
    assert_eq!(copy::differences(&schema), Vec::<String>::new());
    for name in NOT_COPIED {
        assert!(schema.tables.contains_key(name), "{name}");
    }
    assert_eq!(schema.tables.len(), TABLES.len() + NOT_COPIED.len());
}

/// The comparison finds a table, a column, a kind and an index that the
/// list does not know.
#[tokio::test]
async fn a_table_or_column_the_list_does_not_know_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    store.close().await;
    drop(store);
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE later (id TEXT PRIMARY KEY NOT NULL) STRICT")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE users ADD COLUMN later TEXT")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE INDEX users_email ON users (email)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    let found = copy::differences(&store.schema().await.unwrap()).join("\n");
    store.close().await;
    assert!(
        found.contains("table `later`: the copy of this release does not know it"),
        "{found}"
    );
    assert!(found.contains("table `users`: columns"), "{found}");
    // The column that was refused is not looked at further; an index on a
    // known column is.
    let store = {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        sqlx::query("ALTER TABLE users DROP COLUMN later")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        SqliteStore::open(&path, NOW).await.unwrap()
    };
    let found = copy::differences(&store.schema().await.unwrap()).join("\n");
    store.close().await;
    assert!(found.contains("table `users`: indexed columns"), "{found}");
    // And a copy refuses such a source before it reads a row.
    match SqliteStore::export(&path).await {
        Err(CopyError::Refused(why)) => {
            assert!(why.contains("not those this release copies"), "{why}")
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
}

/// A source a Hub holds is refused, and the source's files are the same
/// after an export as before it.
#[tokio::test]
async fn an_export_needs_the_hub_s_lock_and_changes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let store = SqliteStore::open(&path, NOW).await.unwrap();
    match SqliteStore::export(&path).await {
        Err(CopyError::InUse(why)) => assert!(why.contains("a Hub has the database"), "{why}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    let before = openseat_store::sqlite::copy::file_hashes(&path).unwrap();
    // While the Hub has it open the write-ahead log is there.
    assert!(before.wal.is_some());
    store.close().await;
    drop(store);
    let before = openseat_store::sqlite::copy::file_hashes(&path).unwrap();
    let mut export = SqliteStore::export(&path).await.unwrap();
    assert_eq!(export.schema_version(), SqliteStore::schema_version());
    assert_eq!(export.hashes_before(), &before);
    // A second copy at once is refused: the first holds the lock.
    assert!(matches!(
        SqliteStore::export(&path).await,
        Err(CopyError::InUse(_))
    ));
    for table in TABLES {
        copy::Source::digest(&mut export, table).await.unwrap();
    }
    assert!(export.finish().await.unwrap(), "the files changed");
    assert_eq!(
        openseat_store::sqlite::copy::file_hashes(&path).unwrap(),
        before
    );
    // A Hub opens it again.
    SqliteStore::open(&path, NOW).await.unwrap().close().await;
}

/// Every table's digest. Of the former users of volumes only the count: a
/// copy gives them its own time.
async fn digests(path: &Path) -> Vec<copy::Digest> {
    let mut export = SqliteStore::export(path).await.unwrap();
    let mut found = Vec::new();
    for table in TABLES {
        let mut digest = copy::Source::digest(&mut export, table).await.unwrap();
        if table.name == "volume_former_users" {
            digest.sha256 = [0; 32];
        }
        found.push(digest);
    }
    assert!(export.finish().await.unwrap());
    found
}

/// C51: the copy back's target is a new file. Its place is held by the
/// lock a Hub takes; it is made beside its place, filled and committed
/// there, and renamed into place whole; nothing is at the place before.
/// A file or a side file at the place is in the way. Here the source is
/// another SQLite database, so that the target is tried without a server.
#[tokio::test]
async fn a_copy_back_makes_a_new_file_and_puts_it_in_place_whole() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let store = SqliteStore::open(&source, NOW).await.unwrap();
    openseat_store::repo::UserRepo::insert_user(
        &store,
        &openseat_store::conformance::user("someone"),
    )
    .await
    .unwrap();
    let id = store.installation_id().await.unwrap();
    store.close().await;
    drop(store);

    let place = dir.path().join("hub.db");
    // A Hub on the place refuses the copy.
    let hub = SqliteStore::open(&place, NOW).await.unwrap();
    assert!(matches!(
        SqliteStore::lock_target(&place),
        Err(CopyError::InUse(_))
    ));
    hub.close().await;
    drop(hub);
    let target = SqliteStore::lock_target(&place).unwrap();
    assert!(
        target.in_the_way().contains(&place),
        "{:?}",
        target.in_the_way()
    );
    // And the Hub cannot open the place while the copy holds it.
    assert!(SqliteStore::open(&place, NOW).await.is_err());
    target.release();
    for file in [
        place.clone(),
        dir.path().join("hub.db-wal"),
        dir.path().join("hub.db-shm"),
    ] {
        let _ = std::fs::remove_file(file);
    }
    std::fs::write(dir.path().join("hub.db-wal"), b"left over").unwrap();
    let target = SqliteStore::lock_target(&place).unwrap();
    assert_eq!(target.in_the_way(), vec![dir.path().join("hub.db-wal")]);
    std::fs::remove_file(dir.path().join("hub.db-wal")).unwrap();
    assert!(target.in_the_way().is_empty());

    // An import abandoned leaves nothing.
    let import = target.begin_import(NOW).await.unwrap();
    import.abandon().await;
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("hub.db") && name != "hub.db.lock")
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // An import committed is not in place until it is published.
    let mut export = SqliteStore::export(&source).await.unwrap();
    let mut import = target.begin_import(NOW).await.unwrap();
    let copied = copy::copy(&mut export, &mut import).await.unwrap();
    assert!(export.finish().await.unwrap());
    import.commit().await.unwrap();
    assert!(!place.exists());
    target.publish(import).await.unwrap();
    assert!(place.is_file());
    let side: Vec<_> = target.in_the_way();
    assert_eq!(side, vec![place.clone()], "only the database, whole");
    target.release();
    assert_eq!(digests(&place).await, digests(&source).await);
    assert!(
        copied
            .tables
            .iter()
            .any(|(name, d)| *name == "users" && d.rows == 1)
    );
    let store = SqliteStore::open(&place, NOW).await.unwrap();
    assert_eq!(store.installation_id().await.unwrap(), id);
    store.close().await;
}

#[cfg(feature = "postgres")]
mod on_postgres {
    use super::*;
    use openseat_store::LeaseTiming;
    use openseat_store::postgres::PgStore;
    use openseat_store::testing_postgres::{self, TestDatabase};
    use std::sync::Arc;
    use std::time::Duration;

    const TIMING: LeaseTiming = LeaseTiming {
        ttl: Duration::from_secs(30),
        writes_for: Duration::from_secs(20),
        answer_within: Duration::from_secs(5),
    };

    async fn server(test: &str) -> Option<&'static testing_postgres::TestServer> {
        let server = testing_postgres::server_or_skip(test);
        if server.is_none() {
            assert!(
                !testing_postgres::required(),
                "OPENSEAT_REQUIRE_POSTGRES=1 and no server"
            );
        }
        server
    }

    /// The tables of `made`'s schema, read from the catalogue.
    const TABLES_OF_SCHEMA: &str =
        "SELECT tablename::text FROM pg_tables WHERE schemaname = current_schema() ORDER BY 1";
    /// The rows of one table, named by a bound value and quoted by the
    /// server.
    const ROWS_OF: &str = "SELECT (xpath('/row/n/text()', query_to_xml(format('SELECT count(*) AS n \
        FROM %I', $1::text), false, true, '')))[1]::text::bigint";

    /// Nothing is lost, read apart from the copy's own loop: every table
    /// of the target's catalogue but the two not copied has as many rows
    /// as the source's table of that name, read again from the source.
    async fn every_table_has_the_source_s_rows(source: &Path, made: &TestDatabase) {
        let mut admin = made.admin().await;
        let tables: Vec<String> = sqlx::query_scalar(TABLES_OF_SCHEMA)
            .fetch_all(&mut admin)
            .await
            .unwrap();
        let mut export = SqliteStore::export(source).await.unwrap();
        let mut checked = 0;
        for name in tables.iter().filter(|t| !NOT_COPIED.contains(&t.as_str())) {
            let spec = copy::table(name).unwrap_or_else(|| panic!("`{name}` is not listed"));
            let read = copy::Source::digest(&mut export, spec).await.unwrap();
            let written: i64 = sqlx::query_scalar(ROWS_OF)
                .bind(name)
                .fetch_one(&mut admin)
                .await
                .unwrap();
            assert_eq!(read.rows, u64::try_from(written).unwrap(), "table `{name}`");
            checked += 1;
        }
        assert_eq!(checked, TABLES.len());
        assert!(export.finish().await.unwrap());
    }

    /// Copies the SQLite database at `source` into `target`, as `db copy`
    /// does, holding the target's `hub` lease.
    async fn copy_into(source: &Path, target: &PgStore) -> Result<copy::Copied, CopyError> {
        let mut export = SqliteStore::export(source).await?;
        let copied = async {
            let lease = target.hold_hub("db-copy test", TIMING).await?;
            let copied = async {
                let mut import = target.begin_import().await?;
                match copy::copy(&mut export, &mut import).await {
                    Ok(copied) => {
                        import.commit().await?;
                        Ok(copied)
                    }
                    Err(e) => {
                        import.rollback().await;
                        Err(e)
                    }
                }
            }
            .await;
            lease.release().await?;
            copied
        }
        .await;
        assert!(export.finish().await.unwrap(), "the source's files changed");
        copied
    }

    /// Removes the SQLite database at `path` and its side files, once a
    /// test of many is done with it.
    fn remove(path: &Path) {
        for end in ["", "-wal", "-shm", ".lock"] {
            let mut file = path.as_os_str().to_owned();
            file.push(end);
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{file:?}: {e}"),
                _ => {}
            }
        }
    }

    async fn fresh(server: &'static testing_postgres::TestServer) -> (TestDatabase, PgStore) {
        let made = server.fresh().await;
        let store = PgStore::open(&made.settings(), NOW).await.unwrap();
        (made, store)
    }

    #[tokio::test]
    async fn the_list_is_the_schema_the_postgres_migrations_make() {
        let Some(server) = server("the_list_is_the_schema_the_postgres_migrations_make").await
        else {
            return;
        };
        let (_made, store) = fresh(server).await;
        let schema = store.schema().await.unwrap();
        store.close().await;
        assert_eq!(copy::differences(&schema), Vec::<String>::new());
        assert_eq!(schema.tables.len(), TABLES.len() + NOT_COPIED.len());
    }

    /// E-6 with the store's own code: every database the conformance suite
    /// leaves on SQLite is copied with equal counts and digests, or, for
    /// the values of C39 that SQLite keeps, refused naming the table, the
    /// column and the row, with nothing committed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_database_of_the_conformance_suite_is_copied_or_refused_for_c39() {
        let Some(server) =
            server("every_database_of_the_conformance_suite_is_copied_or_refused_for_c39").await
        else {
            return;
        };
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let expect = openseat_store::conformance::Expectations {
            nul_in_text: openseat_store::conformance::Outcome::Kept,
            long_indexed_text: openseat_store::conformance::Outcome::Kept,
            several_members: false,
        };
        openseat_store::conformance::run(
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
        // Let the stores of the last cases go.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let databases = counter.load(std::sync::atomic::Ordering::Relaxed);
        let (mut copied, mut refused, mut rows) = (0, Vec::new(), 0);
        for n in 0..databases {
            let source = dir.path().join(format!("{n}.db"));
            let (made, target) = fresh(server).await;
            let id = SqliteStore::export(&source)
                .await
                .unwrap()
                .installation_id()
                .to_owned();
            match copy_into(&source, &target).await {
                Ok(done) => {
                    copied += 1;
                    rows += done.tables.iter().map(|(_, d)| d.rows).sum::<u64>();
                    assert_eq!(target.installation_id().await.unwrap(), id);
                    every_table_has_the_source_s_rows(&source, &made).await;
                }
                Err(CopyError::Refused(why)) => {
                    assert!(
                        why.contains("U+0000") || why.contains("longer than 1024 bytes"),
                        "database {n}: {why}"
                    );
                    assert!(why.contains("table `") && why.contains("column `"), "{why}");
                    // Nothing was committed: the counters are at their
                    // first value and no user is there.
                    let peek = target.peek_installation().await.unwrap();
                    assert_ne!(peek.id.as_deref(), Some(id.as_str()));
                    refused.push(why);
                }
                Err(other) => panic!("database {n}: {other}"),
            }
            target.close().await;
            // One at a time on the server: hundreds left behind fill the
            // shared memory a container gives it.
            made.drop_all().await;
            remove(&source);
        }
        assert!(
            refused.iter().any(|w| w.contains("U+0000"))
                && refused.iter().any(|w| w.contains("longer than 1024 bytes")),
            "{refused:#?}"
        );
        assert!(copied + refused.len() == databases as usize);
        assert!(copied > 60, "{copied} of {databases} copied");
        assert!(rows > 500, "{rows} rows");
    }

    /// Copies the schema of `source` back into a new SQLite file at
    /// `place`, as `db copy` does, holding the source's `hub` lease.
    async fn copy_back(source: &PgStore, place: &Path) -> Result<copy::Copied, CopyError> {
        let target = SqliteStore::lock_target(place)?;
        let lease = source.hold_hub("db-copy test", TIMING).await?;
        let copied = async {
            let mut export = source.begin_export().await?;
            let mut import = target.begin_import(NOW).await?;
            let copied = copy::copy(&mut export, &mut import).await;
            export.finish().await;
            match copied {
                Ok(copied) => {
                    import.commit().await?;
                    target.publish(import).await?;
                    Ok(copied)
                }
                Err(e) => {
                    import.abandon().await;
                    Err(e)
                }
            }
        }
        .await;
        lease.release().await?;
        target.release();
        copied
    }

    const K2: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";

    /// What a database says of the roles: the rows of `roles` by kind and
    /// key, the access revision, and the server role of the group
    /// `support`.
    type Roles = (
        Vec<(String, String, String, String, bool, bool, i64)>,
        i64,
        Option<String>,
    );

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_copy_carries_the_roles_over_the_rows_the_target_seeded() {
        use openseat_store::conformance::group;
        use openseat_store::repo::GroupRepo;
        use sqlx::Connection;
        let Some(server) = server("a_copy_carries_the_roles_over_the_rows_the_target_seeded").await
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let store = SqliteStore::open(&source, NOW).await.unwrap();
        let support = group("support");
        store.insert_group(&support).await.unwrap();
        store.close().await;
        drop(store);
        let url = format!("sqlite://{}", source.display());
        let mut raw = sqlx::SqliteConnection::connect(&url).await.unwrap();
        sqlx::query(
            "INSERT INTO roles (kind, key, name, description, permissions, reach, every_space,
                locked, seeded, revision, created_at, updated_at)
             VALUES ('space', ?, 'log-reader', '', 'space.logs.read space.open', NULL, NULL,
                0, 0, 3, 1, 2)",
        )
        .bind(K2)
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query("UPDATE groups SET server_role = 'publisher'")
            .execute(&mut raw)
            .await
            .unwrap();
        sqlx::query("UPDATE access_revision SET value = 7")
            .execute(&mut raw)
            .await
            .unwrap();
        let sqlite_roles = |mut conn: sqlx::SqliteConnection| async move {
            let roles = sqlx::query_as(
                "SELECT kind, key, name, permissions, locked, seeded, revision
                 FROM roles ORDER BY kind, key",
            )
            .fetch_all(&mut conn)
            .await
            .unwrap();
            let revision = sqlx::query_scalar("SELECT value FROM access_revision")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            let held = sqlx::query_scalar("SELECT server_role FROM groups WHERE name = 'support'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            let all: Roles = (roles, revision, held);
            all
        };
        let want = sqlite_roles(raw).await;
        assert_eq!(want.0.len(), 11);
        assert_eq!(want.1, 7);

        // To the target, which seeded its own ten roles and its revision.
        let (made, target) = fresh(server).await;
        copy_into(&source, &target).await.unwrap();
        every_table_has_the_source_s_rows(&source, &made).await;
        let mut admin = made.admin().await;
        let roles = sqlx::query_as(
            "SELECT kind, key, name, permissions, locked, seeded, revision
             FROM roles ORDER BY kind, key",
        )
        .fetch_all(&mut admin)
        .await
        .unwrap();
        let revision = sqlx::query_scalar("SELECT value FROM access_revision")
            .fetch_one(&mut admin)
            .await
            .unwrap();
        let held = sqlx::query_scalar("SELECT server_role FROM groups WHERE name = 'support'")
            .fetch_one(&mut admin)
            .await
            .unwrap();
        let got: Roles = (roles, revision, held);
        assert_eq!(got, want);

        // And back to a new SQLite file.
        let place = dir.path().join("back.db");
        copy_back(&target, &place).await.unwrap();
        target.close().await;
        assert_eq!(digests(&place).await, digests(&source).await);
        let back = sqlx::SqliteConnection::connect(&format!("sqlite://{}", place.display()))
            .await
            .unwrap();
        assert_eq!(sqlite_roles(back).await, want);
    }

    /// A galaxy, its members (a user and a group), its volume, the mount of
    /// it, an offer, and a space, a rule, a grant, a notification and a role
    /// with something in every column that migration 40 added.
    async fn with_galaxies(path: &Path) -> openseat_types::id::GalaxyId {
        use openseat_store::HubStore;
        use openseat_store::conformance::integrations::{grant_of, integration};
        use openseat_store::conformance::{group, notify, space, user};
        use openseat_store::model::{AccessRule, Grant, NotifyWait, Owner, Principal, SpaceRole};
        use openseat_store::repo::*;
        use openseat_store::testing_galaxies::{self, OwnerKindAt};
        use openseat_types::id::{GalaxyId, GalaxyMemberId, VolumeId};
        use sqlx::Connection;
        let store = HubStore::from(SqliteStore::open(path, NOW).await.unwrap());
        let (ada, bob) = (user("ada"), user("bob"));
        store.insert_user(&ada).await.unwrap();
        store.insert_user(&bob).await.unwrap();
        let team = group("team");
        store.insert_group(&team).await.unwrap();
        let (ingest, sales) = (space("ingest", &ada), space("sales", &ada));
        for made in [&ingest, &sales] {
            store.insert_space(made).await.unwrap();
        }
        let rule = AccessRule {
            created_at: 5,
            space_id: ingest.id,
            principal: Principal::User(bob.id),
            role: SpaceRole::Viewer,
            galaxy_bound: false,
        };
        store.put_access_rule(&rule).await.unwrap();
        store
            .put_notify(&notify::notify_of(&ingest, &ada), 0, NotifyWait::Keep)
            .await
            .unwrap();
        let service = integration("github");
        store.insert_integration(&service).await.unwrap();
        let analytics = GalaxyId::new();
        testing_galaxies::insert_galaxy(&store, analytics, "analytics")
            .await
            .unwrap();
        testing_galaxies::give_to_galaxy(&store, ingest.id, analytics)
            .await
            .unwrap();
        testing_galaxies::bind_rule(&store, ingest.id, rule.principal)
            .await
            .unwrap();
        testing_galaxies::write_owner_kind(&store, OwnerKindAt::Notify(ingest.id), "galaxy")
            .await
            .unwrap();
        let grant = Grant {
            owner: Owner::Galaxy(analytics),
            control_revision: Some(4),
            ..grant_of(&bob, &ingest, &service)
        };
        testing_galaxies::insert_grant(&store, &grant)
            .await
            .unwrap();
        store.close().await;
        drop(store);
        let url = format!("sqlite://{}", path.display());
        let mut raw = sqlx::SqliteConnection::connect(&url).await.unwrap();
        for (kind, id, role, direct) in [
            ("user", ada.id.to_string(), "owner", 1),
            ("group", team.id.to_string(), "member", 0),
        ] {
            sqlx::query(
                "INSERT INTO galaxy_members (id, created_at, updated_at, revision, galaxy_id,
                    principal_kind, principal_id, role, direct_owner)
                 VALUES (?, 1, 2, 3, ?, ?, ?, ?, ?)",
            )
            .bind(GalaxyMemberId::new().to_string())
            .bind(analytics.to_string())
            .bind(kind)
            .bind(id)
            .bind(role)
            .bind(direct)
            .execute(&mut raw)
            .await
            .unwrap();
        }
        let volume = VolumeId::new().to_string();
        sqlx::query(
            "INSERT INTO galaxy_volumes (id, created_at, updated_at, revision, galaxy_id, name,
                kind, backend, quota_bytes, method, shared_writers, state, group_id, project_id,
                used_bytes, unshared_files, measured_at, delete_after)
             VALUES (?, 1, 2, 3, ?, 'data', 'podman', 'containers', 1024, 'hard', 1, 'ready',
                70001, 7, 512, 2, 9, 10)",
        )
        .bind(&volume)
        .bind(analytics.to_string())
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO volume_mounts (volume_id, space_id, created_at, updated_at, revision,
                path, read_only)
             VALUES (?, ?, 1, 2, 3, '/data', 1)",
        )
        .bind(&volume)
        .bind(ingest.id.to_string())
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO volume_former_users (volume_id, space_id, wrote, wanted, ended_at, why)
             VALUES (?, ?, 1, 4, 5, 'left')",
        )
        .bind(&volume)
        .bind(sales.id.to_string())
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO space_offers (space_id, created_at, updated_at, revision, to_user,
                by_user, expires_at)
             VALUES (?, 1, 2, 3, ?, ?, 99)",
        )
        .bind(sales.id.to_string())
        .bind(bob.id.to_string())
        .bind(ada.id.to_string())
        .execute(&mut raw)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO roles (kind, key, name, permissions, space_role, locked, seeded,
                revision, created_at, updated_at)
             VALUES ('galaxy', ?, 'reader', 'galaxy.open', 'viewer', 0, 0, 1, 1, 1)",
        )
        .bind(K2)
        .execute(&mut raw)
        .await
        .unwrap();
        raw.close().await.unwrap();
        analytics
    }

    /// The generations of the spaces' Cargo caches go to PostgreSQL and back,
    /// and the next one is counted from there: a copy never makes an emptied
    /// cache current again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_copy_of_a_database_takes_the_generations() {
        use openseat_store::conformance::{space, user};
        use openseat_store::repo::{CargoCacheRepo, SpaceRepo, UserRepo};
        let Some(server) = server("the_copy_of_a_database_takes_the_generations").await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let store = SqliteStore::open(&source, NOW).await.unwrap();
        let ada = user("ada");
        store.insert_user(&ada).await.unwrap();
        let (sales, api) = (space("sales", &ada), space("api-1", &ada));
        for made in [&sales, &api] {
            store.insert_space(made).await.unwrap();
        }
        for want in [1, 2, 3] {
            assert_eq!(store.next_cargo_cache_generation(sales.id).await, Ok(want));
        }
        store.close().await;
        drop(store);

        let (made, target) = fresh(server).await;
        copy_into(&source, &target).await.unwrap();
        target.close().await;
        // The copy's own handle gave its lease back, and writes no more: the
        // Hub that starts on the copy is another.
        let target = PgStore::open(&made.settings(), NOW).await.unwrap();
        assert_eq!(target.cargo_cache_generation(sales.id).await, Ok(3));
        assert_eq!(target.cargo_cache_generation(api.id).await, Ok(0));
        assert_eq!(target.next_cargo_cache_generation(sales.id).await, Ok(4));

        let place = dir.path().join("back.db");
        copy_back(&target, &place).await.unwrap();
        target.close().await;
        let back = SqliteStore::open(&place, NOW).await.unwrap();
        assert_eq!(back.cargo_cache_generation(sales.id).await, Ok(4));
        assert_eq!(back.cargo_cache_generation(api.id).await, Ok(0));
        assert_eq!(back.next_cargo_cache_generation(sales.id).await, Ok(5));
        back.close().await;
    }

    /// The six tables of galaxies and the columns that migration 40 added
    /// go to PostgreSQL and come back with every value (§11).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_copy_takes_galaxies_along() {
        use openseat_store::model::Owner;
        use openseat_store::repo::{SpaceRepo, VolumeRepo};
        let Some(server) = server("a_copy_takes_galaxies_along").await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.db");
        let analytics = with_galaxies(&source).await;

        let (made, target) = fresh(server).await;
        let clock = || {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            i64::try_from(now.unwrap().as_millis()).unwrap()
        };
        let copying = clock();
        let copied = copy_into(&source, &target).await.unwrap();
        every_table_has_the_source_s_rows(&source, &made).await;
        let rows: Vec<(&str, u64)> = copied
            .tables
            .iter()
            .map(|(name, digest)| (*name, digest.rows))
            .filter(|(name, _)| {
                name.starts_with("galax") || name.starts_with("volume_") || *name == "space_offers"
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("galaxies", 1),
                ("galaxy_members", 2),
                ("galaxy_volumes", 1),
                ("space_offers", 1),
                ("volume_former_users", 1),
                ("volume_mounts", 1),
            ]
        );
        // The new columns of the tables of before, read on the target.
        let mut admin = made.admin().await;
        type Row = (Option<String>, bool, String, Option<i64>, String);
        let found: Vec<Row> = sqlx::query_as(
            "SELECT s.galaxy_id, a.galaxy_bound, g.owner_kind, g.control_revision, n.owner_kind
             FROM spaces s JOIN access_rules a ON a.space_id = s.id
                JOIN grants g ON g.space_id = s.id JOIN space_notify n ON n.space_id = s.id",
        )
        .fetch_all(&mut admin)
        .await
        .unwrap();
        let galaxy = "galaxy".to_owned();
        assert_eq!(
            found,
            [(
                Some(analytics.to_string()),
                true,
                galaxy.clone(),
                Some(4),
                galaxy
            )]
        );
        let given: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT name, space_role FROM roles WHERE kind = 'galaxy' ORDER BY 1")
                .fetch_all(&mut admin)
                .await
                .unwrap();
        let given: Vec<(&str, Option<&str>)> = given
            .iter()
            .map(|(name, role)| (name.as_str(), role.as_deref()))
            .collect();
        assert_eq!(
            given,
            [
                ("admin", Some("owner")),
                ("member", Some("viewer")),
                ("owner", Some("owner")),
                ("publisher", Some("viewer")),
                ("reader", Some("viewer")),
            ]
        );
        // Each flag is the flag it was.
        let flags: (bool, bool, bool, bool) = sqlx::query_as(
            "SELECT (SELECT direct_owner FROM galaxy_members WHERE principal_kind = 'user'),
                (SELECT shared_writers FROM galaxy_volumes), (SELECT read_only FROM volume_mounts),
                (SELECT wrote FROM volume_former_users)",
        )
        .fetch_one(&mut admin)
        .await
        .unwrap();
        assert_eq!(flags, (true, true, true, true));

        // The numbers start again on the target and the places stay behind:
        // who had a volume counts by the time of the copy alone.
        let from_the_copy = |rows: Vec<openseat_store::model::FormerUser>, begun| {
            let [row] = &rows[..] else { panic!("{rows:?}") };
            assert_eq!(row.wanted, i64::MAX);
            assert!(row.ended_at >= begun, "{row:?}");
        };
        from_the_copy(target.former_users(None).await.unwrap(), copying);

        // And back to a new SQLite file.
        let place = dir.path().join("back.db");
        sqlx::query("UPDATE volume_former_users SET wanted = 4, ended_at = 5")
            .execute(&mut admin)
            .await
            .unwrap();
        let copying = clock();
        copy_back(&target, &place).await.unwrap();
        target.close().await;
        assert_eq!(digests(&place).await, digests(&source).await);
        let back = SqliteStore::open(&place, NOW).await.unwrap();
        let owner = back.space_by_name("ingest").await.unwrap().unwrap().owner;
        assert_eq!(owner, Owner::Galaxy(analytics));
        from_the_copy(back.former_users(None).await.unwrap(), copying);
        back.close().await;
    }

    /// C51, the store's part of the [5.1-D2] line: every database of the
    /// conformance suite that goes to Postgres comes back into a new SQLite
    /// file with every table's count and digest equal to the first SQLite
    /// database's. The export reads nothing without the source's lease.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn every_copied_database_comes_back_to_a_new_sqlite_file_unchanged() {
        let Some(server) =
            server("every_copied_database_comes_back_to_a_new_sqlite_file_unchanged").await
        else {
            return;
        };
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let expect = openseat_store::conformance::Expectations {
            nul_in_text: openseat_store::conformance::Outcome::Kept,
            long_indexed_text: openseat_store::conformance::Outcome::Kept,
            several_members: false,
        };
        openseat_store::conformance::run(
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
        tokio::time::sleep(Duration::from_millis(500)).await;
        let databases = counter.load(std::sync::atomic::Ordering::Relaxed);
        let mut back = 0;
        for n in 0..databases {
            let source = dir.path().join(format!("{n}.db"));
            let (made, middle) = fresh(server).await;
            if n == 0 {
                match middle.begin_export().await {
                    Err(CopyError::Refused(why)) => assert!(why.contains("lease"), "{why}"),
                    other => panic!("{:?}", other.map(|_| ())),
                }
            }
            if copy_into(&source, &middle).await.is_err() {
                // Refused for C39: the first test says why.
                middle.close().await;
                made.drop_all().await;
                remove(&source);
                continue;
            }
            let place = dir.path().join(format!("{n}-back.db"));
            let copied = copy_back(&middle, &place).await.unwrap();
            middle.close().await;
            made.drop_all().await;
            assert_eq!(copied.tables.len(), TABLES.len());
            assert_eq!(
                digests(&place).await,
                digests(&source).await,
                "database {n}"
            );
            remove(&place);
            remove(&source);
            back += 1;
        }
        assert!(back > 60, "{back} of {databases} came back");
    }

    /// Stage 5, piece 5.2a1: an import refuses a target with a member
    /// that is not ended, whatever its heartbeat; with every member ended
    /// it begins, and leaves the members' rows as they are.
    #[tokio::test]
    async fn an_import_refuses_a_target_with_a_member_that_is_not_ended() {
        use openseat_store::conformance::members::joined;
        use openseat_store::postgres::MembersRule;
        use openseat_store::repo::{MemberRepo, StoreError};
        let Some(server) =
            server("an_import_refuses_a_target_with_a_member_that_is_not_ended").await
        else {
            return;
        };
        let (made, target) = fresh(server).await;
        let member = joined(&target, "node-a").await;
        // The take itself refuses while the member's heartbeat is fresh.
        match target.hold_hub("db-copy test", TIMING).await {
            Err(StoreError::HeldElsewhere(why)) => assert!(why.contains("`node-a`"), "{why}"),
            other => panic!("{:?}", other.map(|_| ())),
        }
        // A member whose row says it is not ended, under a lease that was
        // taken all the same: the import looks for itself.
        let mut admin = made.admin().await;
        sqlx::query("UPDATE node_beats SET beat_at = 0")
            .execute(&mut admin)
            .await
            .unwrap();
        let lease = target
            .hold_hub_among(
                "db-copy test",
                TIMING,
                MembersRule {
                    node_timeout: Duration::from_secs(30),
                    members_wait: Duration::ZERO,
                },
            )
            .await
            .unwrap();
        let ended = target.member(&member.id).await.unwrap().unwrap();
        assert!(ended.state.is_ended(), "the take ended the stale member");
        sqlx::query("UPDATE nodes SET state = 'active', ended_at = NULL, ended_why = NULL")
            .execute(&mut admin)
            .await
            .unwrap();
        match target.begin_import().await {
            Err(CopyError::Refused(why)) => {
                assert!(why.contains("1 nodes that are not ended"), "{why}")
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
        // Ended again, the import begins; the row stays.
        sqlx::query("UPDATE nodes SET state = 'gone', ended_at = 1, ended_why = 'silent'")
            .execute(&mut admin)
            .await
            .unwrap();
        let import = target.begin_import().await.unwrap();
        import.rollback().await;
        lease.release().await.unwrap();
        assert_eq!(target.members().await.unwrap().len(), 1);
        target.close().await;
    }

    /// Stage 5, piece 5.2c1: where instances are placed is not copied, in
    /// either direction. The entries of members, the rows of users' own
    /// instances and the spaces' placement rows stay behind; the space
    /// they are of is copied.
    #[tokio::test]
    async fn placement_is_left_out_in_both_directions() {
        use openseat_store::conformance::members::joined;
        use openseat_store::model::{ClaimReason, Claimed, PlaceClaim, PlaceLimits};
        use openseat_store::repo::Store;
        use openseat_types::id::{SpaceId, UserId, VersionId};
        let Some(server) = server("placement_is_left_out_in_both_directions").await else {
            return;
        };
        /// A member that claimed a place for a user's own instance and
        /// left with it running.
        async fn placed<S: Store>(store: &S) -> (SpaceId, UserId) {
            let owner = openseat_store::conformance::user("ada");
            store.insert_user(&owner).await.unwrap();
            let space = openseat_store::conformance::space("site", &owner);
            store.insert_space(&space).await.unwrap();
            let member = joined(store, "node-a").await;
            let claim = PlaceClaim {
                short_for_ms: 0,
                node: member.id.clone(),
                space: space.id,
                version: VersionId::new(),
                wanted: 0,
                limits: PlaceLimits {
                    max: 4,
                    min: 1,
                    one: false,
                },
                reason: ClaimReason::Demand,
                user: Some(owner.id),
            };
            assert_eq!(store.claim_place(&claim).await.unwrap(), Claimed::Yes);
            assert!(store.leave_member(&member.id, true).await.unwrap());
            assert_eq!(store.entries_all().await.unwrap().len(), 1);
            assert!(store.placement_of(space.id).await.unwrap().is_some());
            assert!(
                store
                    .bound_instance(space.id, owner.id)
                    .await
                    .unwrap()
                    .is_some()
            );
            (space.id, owner.id)
        }
        async fn nothing_placed<S: Store>(store: &S, space: SpaceId, user: UserId) {
            assert!(store.space(space).await.unwrap().is_some());
            assert_eq!(store.entries_all().await.unwrap(), Vec::new());
            assert_eq!(store.placement_of(space).await.unwrap(), None);
            assert_eq!(store.bound_instance(space, user).await.unwrap(), None);
        }
        let dir = tempfile::tempdir().unwrap();

        // From SQLite to Postgres.
        let source = dir.path().join("hub.db");
        let store = SqliteStore::open(&source, NOW).await.unwrap();
        let (space, user) = placed(&store).await;
        store.close().await;
        drop(store);
        let (_made, target) = fresh(server).await;
        copy_into(&source, &target).await.unwrap();
        nothing_placed(&target, space, user).await;
        target.close().await;

        // From Postgres to SQLite.
        let (_made, source) = fresh(server).await;
        let (space, user) = placed(&source).await;
        let place = dir.path().join("back.db");
        copy_back(&source, &place).await.unwrap();
        source.close().await;
        let back = SqliteStore::open(&place, NOW).await.unwrap();
        nothing_placed(&back, space, user).await;
        back.close().await;
    }

    /// The copy keeps the rule of every write on Postgres (C56, C57): it
    /// begins only under the target's `hub` lease, and commits nothing once
    /// the server gives the lease to another holder.
    #[tokio::test]
    async fn the_copy_commits_only_under_the_target_s_lease() {
        let Some(server) = server("the_copy_commits_only_under_the_target_s_lease").await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("hub.db");
        let store = SqliteStore::open(&source, NOW).await.unwrap();
        openseat_store::repo::UserRepo::insert_user(
            &store,
            &openseat_store::conformance::user("someone"),
        )
        .await
        .unwrap();
        store.close().await;
        drop(store);
        let (made, target) = fresh(server).await;
        // Without the lease nothing begins.
        match target.begin_import().await {
            Err(CopyError::Refused(why)) => assert!(why.contains("lease"), "{why}"),
            other => panic!("{:?}", other.map(|_| ())),
        }
        let mut export = SqliteStore::export(&source).await.unwrap();
        let lease = target.hold_hub("db-copy test", TIMING).await.unwrap();
        let mut import = target.begin_import().await.unwrap();
        copy::copy(&mut export, &mut import).await.unwrap();
        // Another holder takes the lease on the server, as a take after
        // the lease ran out does.
        let mut admin = made.admin().await;
        sqlx::query(
            "UPDATE leases SET holder = 'another', fencing = fencing + 1 WHERE name = 'hub'",
        )
        .execute(&mut admin)
        .await
        .unwrap();
        match import.commit().await {
            Err(CopyError::Store(e)) => assert!(e.to_string().contains("lease"), "{e}"),
            other => panic!("{other:?}"),
        }
        drop(lease);
        assert!(export.finish().await.unwrap());
        let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
            .fetch_one(&mut admin)
            .await
            .unwrap();
        assert_eq!(users, 0, "a copy committed without the lease");
        target.close().await;
    }
}
