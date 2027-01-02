//! Moving an installation from SQLite to PostgreSQL with `openseat-hub db
//! copy` (stage 5, piece 5.1-D1; C30, C48, C50), `backup` on PostgreSQL
//! (C32, C52), and the copy back to SQLite (piece 5.1-D2, C51).
//!
//! These tests need a server: `OPENSEAT_TEST_POSTGRES` names its file, as
//! for `e2e_postgres.rs`. Without one each test writes one line naming the
//! variable and passes. The restore of a backup also needs `pg_dump` and
//! `pg_restore` of the server's version or newer, in the directory
//! `OPENSEAT_PG_BIN` names; without it that test says it is skipped, and
//! fails where `OPENSEAT_REQUIRE_CLIENTS=1`.
//!
//! The Hubs run `openseat-hub serve` on the `process` backend. The source
//! Hub is on SQLite whatever the run's database; its spaces are a static
//! site and a bash job, which need neither uv nor Python's packages.

mod common;

use common::*;
use openseat_store::copy::TABLES;
use openseat_store::testing_postgres::{self as pg, TestDatabase, TestServer};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const ADMIN_PASSWORD: &str = "the administrator's long password";
const PAGE: &str = "<p>a page copied to PostgreSQL</p>";
const SECRET: &str = "a secret set before the copy";

/// The server, or `None` after a line that says the test did not run.
fn server(test: &str) -> Option<&'static TestServer> {
    pg::server_or_skip(test)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// A role and a schema of their own, empty.
fn fresh(server: &'static TestServer) -> TestDatabase {
    runtime().block_on(server.fresh())
}

/// A Hub on SQLite, whatever the run's database, on the `process`
/// backend. Nothing runs yet.
fn sqlite_hub() -> Hub {
    let hub = Hub::new();
    let path = hub.config_path();
    let text = std::fs::read_to_string(&path).unwrap();
    let base = text.split("\n[database]\n").next().unwrap().to_owned();
    std::fs::write(&path, format!("{base}\n[database]\nkind = \"sqlite\"\n")).unwrap();
    hub
}

/// The configuration of the same Hub on `db`: the same data directory,
/// keys and backend. Its path.
fn target_config(hub: &Hub, db: &TestDatabase) -> PathBuf {
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    let base = text.split("\n[database]\n").next().unwrap().to_owned();
    let table = db.database_table(&hub.dir.path().join("pg-password"));
    let path = hub.dir.path().join("hub-pg.toml");
    std::fs::write(&path, format!("{base}{table}")).unwrap();
    path
}

/// Runs the Hub's binary with `args`.
fn hub_command(args: &[&str]) -> Ran {
    let mut command = Command::new(hub_binary());
    common::outside_a_cluster(&mut command);
    command.args(args);
    run(command, None)
}

/// `openseat-hub db copy --config <hub.toml> --to <to>`.
fn db_copy(hub: &Hub, to: &Path) -> Ran {
    hub_command(&[
        "db",
        "copy",
        "--config",
        hub.config_path().to_str().unwrap(),
        "--to",
        to.to_str().unwrap(),
    ])
}

/// From now on `hub.toml` is the configuration on PostgreSQL; the one on
/// SQLite is kept as `hub-sqlite.toml`, its path given.
fn switch_to(hub: &Hub, to: &Path) -> PathBuf {
    let old = hub.dir.path().join("hub-sqlite.toml");
    std::fs::rename(hub.config_path(), &old).unwrap();
    std::fs::copy(to, hub.config_path()).unwrap();
    old
}

/// The administrator, signed in with the CLI; the Hub started.
fn started(hub: &mut Hub) {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
}

fn deploy(hub: &Hub, dir: &Path) {
    let ran = hub.cli("admin", Some(dir), &["deploy"], None);
    assert_eq!(ran.code, 0, "the deployment failed:\n{}", ran.all());
}

/// A static site, `site`, deployed.
fn site(hub: &Hub) -> PathBuf {
    let dir = hub.dir.path().join("projects").join("site");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"site\"\ntype = \"static\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("index.html"), PAGE).unwrap();
    deploy(hub, &dir);
    dir
}

/// A bash job, `job`, that prints its secret, deployed, with the secret
/// set.
fn job(hub: &Hub) -> PathBuf {
    let dir = hub.dir.path().join("projects").join("job");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("main.sh"),
        "#!/bin/bash\necho \"the key is: $API_KEY\"\n",
    )
    .unwrap();
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    deploy(hub, &dir);
    hub.cli(
        "admin",
        None,
        &["secrets", "set", "API_KEY", "--space", "job"],
        Some(SECRET),
    )
    .ok();
    dir
}

/// The page the site serves its administrator; waits for it.
fn serves_the_page(hub: &Hub) {
    let bearer = format!("Bearer {}", hub.token("admin"));
    hub.wait_for("the site's page", Duration::from_secs(60), || {
        let reply = hub.space("site", "GET", "/", &[("Authorization", &bearer)]);
        (reply.status == 200 && reply.text().contains(PAGE)).then_some(())
    });
}

/// How many deployments a space has.
fn deployments(hub: &Hub, space: &str) -> usize {
    let reply = hub.api(
        "GET",
        &format!("/api/v1/spaces/{space}/deployments"),
        Some(&hub.token("admin")),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["items"].as_array().unwrap().len()
}

/// The bytes of the SQLite database's files: the main file and the
/// write-ahead log.
fn sqlite_files(hub: &Hub) -> (Vec<u8>, Option<Vec<u8>>) {
    let main = hub.data_dir().join("hub.db");
    let wal = hub.data_dir().join("hub.db-wal");
    (std::fs::read(main).unwrap(), std::fs::read(wal).ok())
}

/// The number of rows of every copied table of the SQLite database.
fn sqlite_counts(hub: &Hub) -> Vec<(&'static str, i64)> {
    let path = hub.data_dir().join("hub.db");
    runtime().block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let mut counts = Vec::new();
        for table in TABLES {
            let count = format!("SELECT count(*) FROM \"{}\"", table.name);
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count))
                .fetch_one(&pool)
                .await
                .unwrap();
            counts.push((table.name, n));
        }
        openseat_store::sqlite::close_test_pool(&pool).await;
        counts
    })
}

/// The number of rows of every copied table of `db`; `None` for a schema
/// with no tables.
fn pg_counts(db: &TestDatabase) -> Option<Vec<(&'static str, i64)>> {
    runtime().block_on(async {
        let mut conn = db.admin().await;
        let tables: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_tables WHERE schemaname = current_schema()",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        if tables == 0 {
            return None;
        }
        let mut counts = Vec::new();
        for table in TABLES {
            let count = format!("SELECT count(*) FROM \"{}\"", table.name);
            let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count))
                .fetch_one(&mut conn)
                .await
                .unwrap();
            counts.push((table.name, n));
        }
        Some(counts)
    })
}

/// Runs `statement` on the SQLite database, with the Hub stopped.
fn on_sqlite(hub: &Hub, statement: &str) {
    let path = hub.data_dir().join("hub.db");
    runtime().block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .unwrap();
        openseat_store::sqlite::close_test_pool(&pool).await;
    });
}

/// The administrator's id, read from the SQLite database.
fn admin_id(hub: &Hub) -> String {
    let path = hub.data_dir().join("hub.db");
    runtime().block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let id: String = sqlx::query_scalar("SELECT id FROM users WHERE name = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        openseat_store::sqlite::close_test_pool(&pool).await;
        id
    })
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// [5.1-D1] An installation on SQLite, copied: the counts are equal on both
/// sides, the SQLite files are unchanged, `database_moved` bars the old
/// configuration, and the Hub on PostgreSQL serves every space without a
/// deployment, with the secret set before the copy.
#[test]
fn a_copied_installation_serves_on_postgres_and_its_old_database_is_barred() {
    let Some(server) =
        server("a_copied_installation_serves_on_postgres_and_its_old_database_is_barred")
    else {
        return;
    };
    let db = fresh(server);
    let mut hub = sqlite_hub();
    started(&mut hub);
    site(&hub);
    let job = job(&hub);
    serves_the_page(&hub);
    let ran = hub
        .cli("admin", Some(&job), &["run", "--follow"], None)
        .ok();
    assert!(ran.stdout.contains(SECRET), "{}", ran.all());
    hub.stop();

    let to = target_config(&hub, &db);
    let files = sqlite_files(&hub);
    let counts = sqlite_counts(&hub);
    let copied = db_copy(&hub, &to);
    assert_eq!(copied.code, 0, "{}", copied.all());
    assert!(copied.stdout.contains("Copied"), "{}", copied.all());
    assert!(!copied.all().contains(&db.password().to_owned()));
    // Nothing is lost: every table has as many rows on both sides.
    assert_eq!(pg_counts(&db).unwrap(), counts);
    assert!(
        counts
            .iter()
            .any(|(table, n)| *table == "secrets" && *n == 1)
    );
    // The source is as it was.
    assert_eq!(sqlite_files(&hub), files, "the SQLite files changed");
    let marker = hub.data_dir().join("database_moved");
    assert_eq!(mode(&marker), 0o600);
    let text = std::fs::read_to_string(&marker).unwrap();
    assert!(
        text.contains(&db.schema) && text.contains("schema_version"),
        "{text}"
    );

    // The old configuration is refused: a Hub, `backup`, `rotate-keys`,
    // and a second copy; `check` reports it.
    let old = switch_to(&hub, &to);
    let old = old.to_str().unwrap();
    let backup_dir = hub.dir.path().join("old-backup");
    for args in [
        vec!["serve", "--config", old],
        vec!["backup", "--config", old, backup_dir.to_str().unwrap()],
        vec!["rotate-keys", "--config", old],
        vec!["db", "copy", "--config", old, "--to", to.to_str().unwrap()],
    ] {
        // A Hub that started would serve until stopped: `timeout` ends it.
        let mut command = Command::new("timeout");
        common::outside_a_cluster(&mut command);
        command.arg("30").arg(hub_binary()).args(&args);
        let refused = run(command, None);
        assert_ne!(refused.code, 0, "{args:?}: {}", refused.all());
        assert!(
            refused.all().contains("storage.database_moved"),
            "{args:?}: {}",
            refused.all()
        );
    }
    let check = hub_command(&["check", "--config", old]);
    assert!(check.stdout.contains("MOVED"), "{}", check.all());

    // The Hub on PostgreSQL serves what it served, with no deployment.
    hub.start();
    serves_the_page(&hub);
    assert_eq!(deployments(&hub, "site"), 1);
    let ran = hub
        .cli("admin", Some(&job), &["run", "--follow"], None)
        .ok();
    assert!(ran.stdout.contains(SECRET), "{}", ran.all());
    hub.stop();

    // A data directory of another installation is refused.
    let kept = hub.data_dir().join("installation_id");
    let id = std::fs::read_to_string(&kept).unwrap();
    std::fs::write(&kept, "00000000-0000-4000-8000-000000000000\n").unwrap();
    hub.launch();
    let ended = hub.ended_within(Duration::from_secs(60));
    assert!(
        ended.is_some_and(|status| !status.success()),
        "{}",
        hub.log()
    );
    assert!(
        hub.log().contains("storage.installation_mismatch"),
        "{}",
        hub.log()
    );
    std::fs::write(&kept, id).unwrap();
}

/// A value the Hub made for a space goes to PostgreSQL and comes back, as
/// the space's secrets do: the same bytes, under the same key, and it still
/// opens. `rotate-keys` on PostgreSQL seals it again.
#[test]
fn a_copied_database_has_it() {
    use openseat_secrets::{Keys, generated_value_binding};
    use openseat_store::model::GeneratedValue;
    use openseat_store::repo::{GeneratedRepo, SpaceRepo, UserRepo};
    const NAME: &str = "SECRET_KEY_BASE";
    let Some(server) = server("a_copied_database_has_it") else {
        return;
    };
    let db = fresh(server);
    let hub = sqlite_hub();
    hub.operator(&["init-admin"]).ok();
    let text = std::fs::read_to_string(hub.config_path()).unwrap();
    let config = openseat_types::config::HubConfig::parse(&text).unwrap();
    let keys = || Keys::load_or_create(&config.server.keys_dir).unwrap();
    let read = |config: &Path| {
        runtime().block_on(async {
            let store = store_of(config).await;
            let all = store.list_all_generated_values().await.unwrap();
            store.close().await;
            all
        })
    };
    let made = runtime().block_on(async {
        let store = store_of(&hub.config_path()).await;
        let admin = store.user_by_name("admin").await.unwrap().unwrap();
        let space = openseat_store::conformance::space("sales", &admin);
        store.insert_space(&space).await.unwrap();
        let binding = generated_value_binding(&space.id.to_string(), NAME);
        let (key_id, ciphertext) = keys().sealer().seal(b"made once", &binding).unwrap();
        let made = GeneratedValue {
            space_id: space.id,
            name: NAME.to_owned(),
            created_at: 7,
            key_id,
            ciphertext,
        };
        assert!(store.insert_generated_value_if_absent(&made).await.unwrap());
        store.close().await;
        made
    });
    let opens = |value: &GeneratedValue| {
        let binding = generated_value_binding(&value.space_id.to_string(), NAME);
        let sealer = keys().sealer();
        let plain = sealer.open(&value.key_id, &value.ciphertext, &binding);
        assert_eq!(plain.unwrap().as_slice(), b"made once");
    };

    let to = target_config(&hub, &db);
    let copied = db_copy(&hub, &to);
    assert_eq!(copied.code, 0, "{}", copied.all());
    let there = read(&to);
    assert_eq!(there, std::slice::from_ref(&made));
    opens(&there[0]);

    let old = switch_to(&hub, &to);
    let rotated = hub.operator(&["rotate-keys"]).ok();
    assert!(
        rotated.stdout.contains("1 value(s) the Hub made"),
        "{}",
        rotated.all()
    );
    let again = read(&hub.config_path()).remove(0);
    assert_eq!((again.key_id.as_str(), again.created_at), ("2", 7));
    opens(&again);

    // And back to a new SQLite file.
    for name in ["hub.db", "hub.db-wal", "hub.db-shm"] {
        let path = hub.data_dir().join(name);
        if path.exists() {
            std::fs::rename(&path, hub.dir.path().join(format!("{name}.before"))).unwrap();
        }
    }
    let copied = db_copy(&hub, &old);
    assert_eq!(copied.code, 0, "{}", copied.all());
    let back = read(&old);
    assert_eq!(back, [again]);
    opens(&back[0]);
}

/// [5.1-D1] What `db copy` refuses, each before anything is written to the
/// target: a Hub holding the SQLite file; a source with U+0000, a long
/// indexed value or a flag of 2, named by table, column and id; a target at
/// another schema version; a target whose `hub` lease another holds; a
/// target with rows.
#[test]
fn a_copy_is_refused_and_the_target_s_tables_stay_as_they_were() {
    let Some(server) = server("a_copy_is_refused_and_the_target_s_tables_stay_as_they_were") else {
        return;
    };
    let db = fresh(server);
    let mut hub = sqlite_hub();
    started(&mut hub);
    site(&hub);
    let id = admin_id(&hub);
    let to = target_config(&hub, &db);

    // A Hub works on the source: nothing is touched on either side.
    let refused = db_copy(&hub, &to);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("storage.database_in_use"),
        "{}",
        refused.all()
    );
    assert_eq!(pg_counts(&db), None, "the target was touched");
    hub.stop();
    assert!(!hub.data_dir().join("database_moved").exists());

    // Values PostgreSQL does not store, one at a time.
    let files: Vec<(PathBuf, Vec<u8>)> = ["hub.db", "hub.db-wal", "hub.db-shm"]
        .iter()
        .map(|name| hub.data_dir().join(name))
        .filter_map(|path| std::fs::read(&path).ok().map(|bytes| (path, bytes)))
        .collect();
    let mut before = None;
    for (statement, column, what) in [
        (
            "UPDATE users SET email = 'a' || char(0) || 'b' WHERE name = 'admin'",
            "email",
            "U+0000",
        ),
        (
            "UPDATE users SET name = replace(hex(zeroblob(600)), '0', 'n') WHERE name = 'admin'",
            "name",
            "longer than 1024 bytes",
        ),
        (
            "UPDATE users SET mail_off = 2 WHERE name = 'admin'",
            "mail_off",
            "a flag holds 0 or 1",
        ),
    ] {
        on_sqlite(&hub, statement);
        let refused = db_copy(&hub, &to);
        assert_ne!(refused.code, 0, "{statement}: {}", refused.all());
        let said = refused.all();
        for part in ["table `users`", &format!("column `{column}`"), &id, what] {
            assert!(said.contains(part), "{statement}: {part}: {said}");
        }
        // The first copy made the target's schema; no row was written.
        let counts = pg_counts(&db).expect("the target's schema is made");
        assert!(
            counts.iter().all(|(table, n)| *n == 0
                || ["external_ids", "user_numbers", "installation", "access_revision"]
                    .contains(table)
                // The ten roles the target's own migrations made.
                || (*table == "roles" && *n == 10)),
            "{counts:?}"
        );
        assert!(before.is_none_or(|before| before == counts), "{counts:?}");
        before = Some(counts);
        for (path, bytes) in &files {
            std::fs::write(path, bytes).unwrap();
        }
        assert!(!hub.data_dir().join("database_moved").exists());
    }
    let before = before.unwrap();

    // A target at another schema version.
    let on_target = |statement: &'static str| {
        runtime().block_on(async {
            let mut conn = db.admin().await;
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&mut conn)
                .await
                .unwrap();
        });
    };
    on_target(
        "DELETE FROM schema_migrations WHERE number = (SELECT max(number) FROM schema_migrations)",
    );
    let refused = db_copy(&hub, &to);
    assert!(
        refused.all().contains("schema version"),
        "{}",
        refused.all()
    );
    assert_eq!(pg_counts(&db).unwrap(), before);
    // The target's migrations are this release's again.
    runtime().block_on(db.remake_schema());
    let refused = db_copy(&hub, &to);
    assert_eq!(
        refused.code,
        0,
        "the empty schema is copied into: {}",
        refused.all()
    );
    std::fs::remove_file(hub.data_dir().join("database_moved")).unwrap();

    // A target with rows.
    let with_rows = pg_counts(&db).unwrap();
    let refused = db_copy(&hub, &to);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(refused.all().contains("not empty"), "{}", refused.all());
    assert_eq!(pg_counts(&db).unwrap(), with_rows);
    assert!(!hub.data_dir().join("database_moved").exists());

    // A target whose `hub` lease another holds, as a Hub on it does.
    runtime().block_on(db.remake_schema());
    let rt = runtime();
    let target = rt
        .block_on(openseat_store::postgres::PgStore::open(&db.settings(), 0))
        .unwrap();
    let lease = rt
        .block_on(target.hold_hub(
            "hub pid 1 on another host",
            openseat_hub::database::lease_timing(),
        ))
        .unwrap();
    let schema_before = pg_counts(&db).unwrap();
    let refused = db_copy(&hub, &to);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("storage.database_in_use"),
        "{}",
        refused.all()
    );
    assert_eq!(pg_counts(&db).unwrap(), schema_before);
    assert!(!hub.data_dir().join("database_moved").exists());
    rt.block_on(lease.release()).unwrap();
    rt.block_on(target.close());
}

/// [5.1-D1] A Hub started on the target while a copy holds its `hub`
/// lease waits for the copy, and then serves what was copied: it is not
/// refused for the installation's id the target's own migrations made.
#[test]
fn a_hub_started_on_the_target_during_a_copy_waits_for_it() {
    let Some(server) = server("a_hub_started_on_the_target_during_a_copy_waits_for_it") else {
        return;
    };
    let db = fresh(server);
    let mut hub = sqlite_hub();
    started(&mut hub);
    site(&hub);
    hub.stop();
    let to = target_config(&hub, &db);
    let source = hub.data_dir().join("hub.db");
    let old = switch_to(&hub, &to);

    // The copy, step by step as `db copy` takes them.
    let rt = runtime();
    let mut export = rt
        .block_on(openseat_store::sqlite::SqliteStore::export(&source))
        .unwrap();
    let target = rt
        .block_on(openseat_store::postgres::PgStore::open_with(
            &db.settings(),
            0,
            openseat_store::postgres::Migrations::IfEmpty,
        ))
        .unwrap();
    let lease = rt
        .block_on(target.hold_hub(
            "db-copy pid 1 on this host",
            openseat_hub::database::lease_timing(),
        ))
        .unwrap();
    hub.launch();
    assert!(
        hub.ended_within(Duration::from_secs(5)).is_none(),
        "the Hub did not wait for the copy:\n{}",
        hub.log()
    );
    let mut import = rt.block_on(target.begin_import()).unwrap();
    rt.block_on(openseat_store::copy::copy(&mut export, &mut import))
        .unwrap();
    rt.block_on(import.commit()).unwrap();
    // The marker `db copy` makes final after its commit, before it gives
    // the lease up: since 5.1-D2 a Hub on PostgreSQL refuses a data
    // directory that holds a SQLite database and no marker naming its
    // database (C51).
    let settings = db.settings();
    let moved = openseat_hub::database::MovedTo {
        installation: export.installation_id().to_owned(),
        host: settings.host.clone(),
        port: settings.port,
        database: settings.name.clone(),
        schema: settings.schema.clone(),
        way: openseat_hub::database::Way::ToPostgres,
        file_sha256: String::new(),
        copy_id: String::new(),
    };
    std::fs::write(
        hub.data_dir().join("database_moved"),
        moved.marker(
            "final",
            openseat_store::sqlite::SqliteStore::schema_version(),
        ),
    )
    .unwrap();
    assert!(rt.block_on(export.finish()).unwrap());
    rt.block_on(lease.release()).unwrap();
    rt.block_on(target.close());
    hub.wait_for("the Hub on the target", Duration::from_secs(40), || {
        let listens = std::net::TcpStream::connect(("127.0.0.1", hub.port)).is_ok();
        (listens && hub.api("GET", "/api/v1/meta", None, None).status == 200).then_some(())
    });
    assert!(hub.log().contains("waiting up to"), "{}", hub.log());
    serves_the_page(&hub);
    hub.stop();
    drop(old);
}

/// The program `pg_dump` and `pg_restore` are in, or `None` after a line
/// that says the test did not run.
fn pg_bin() -> Option<PathBuf> {
    client_program("OPENSEAT_PG_BIN", "the directory of pg_dump and pg_restore").map(PathBuf::from)
}

/// `command` in a shell, with the client programs first on the path and
/// the role's password for them, as an operator has it at hand.
fn shell(command: &str, bin: &Path, db: &TestDatabase) -> Ran {
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", command])
        .env("PATH", path)
        .env("PGPASSWORD", db.password());
    for (name, value) in db.client().1 {
        shell.env(name, value);
    }
    run(shell, None)
}

/// [5.1-D1] On PostgreSQL `backup` writes the keys, the layout version
/// and `database.toml` without a secret, and prints the `pg_dump` command;
/// that dump, restored with the documented `pg_restore` list into a new
/// schema, gives a Hub that serves as before.
#[test]
fn a_backup_on_postgres_restores_into_a_hub_that_serves_as_before() {
    let Some(server) = server("a_backup_on_postgres_restores_into_a_hub_that_serves_as_before")
    else {
        return;
    };
    let db = fresh(server);
    let mut hub = sqlite_hub();
    let to = target_config(&hub, &db);
    std::fs::copy(&to, hub.config_path()).unwrap();
    started(&mut hub);
    site(&hub);
    serves_the_page(&hub);

    let dir = hub.dir.path().join("backup");
    let made = hub.operator(&["backup", dir.to_str().unwrap()]);
    assert_eq!(made.code, 0, "{}", made.all());
    let password = db.password().to_owned();
    assert!(!made.all().contains(&password));
    for name in ["keys", "layout_version", "database.toml"] {
        assert!(dir.join(name).exists(), "{name}: {}", made.all());
    }
    let table = std::fs::read_to_string(dir.join("database.toml")).unwrap();
    assert!(
        table.contains(&db.schema) && !table.contains(&password),
        "{table}"
    );
    assert_eq!(mode(&dir.join("database.toml")), 0o600);
    let dump = made
        .stdout
        .lines()
        .map(str::trim)
        .find(|line| line.contains("pg_dump --format"))
        .unwrap_or_else(|| panic!("no pg_dump line: {}", made.all()))
        .to_owned();
    assert!(!dump.contains(&password), "{dump}");
    let Some(bin) = pg_bin() else {
        hub.stop();
        return;
    };
    // A shell whose mask lets others read what it writes (C59(6)).
    let dumped = shell(&format!("umask 022; {dump}"), &bin, &db);
    assert_eq!(dumped.code, 0, "{dump}: {}", dumped.all());
    assert_eq!(mode(&dir.join("backup.dump")), 0o600);
    hub.stop();

    // A new, empty schema owned by the role, then the documented list.
    runtime().block_on(db.remake_schema());
    assert_eq!(pg_counts(&db), None);
    let file = dir.join("backup.dump");
    let list = dir.join("list");
    let connect = db.client().0;
    let restore = format!(
        "pg_restore -l {file} | grep -v ' SCHEMA - ' > {list} && \
         pg_restore --no-owner --no-privileges --exit-on-error -L {list} {connect} {file}",
        file = file.display(),
        list = list.display(),
    );
    let restored = shell(&restore, &bin, &db);
    assert_eq!(restored.code, 0, "{restore}: {}", restored.all());
    // The dump holds no row of `leases`: the restored Hub waits for no
    // holder (C59(6)).
    let listed = std::fs::read_to_string(&list).unwrap();
    assert!(listed.contains("TABLE DATA"), "{listed}");
    assert!(
        !listed
            .lines()
            .any(|line| line.contains("TABLE DATA") && line.contains(" leases ")),
        "{listed}"
    );
    hub.start();
    assert!(!hub.log().contains("waiting up to"), "{}", hub.log());
    serves_the_page(&hub);
    assert_eq!(deployments(&hub, "site"), 1);
    hub.stop();
}

/// [5.1-D2] A copy to PostgreSQL, a Hub's use there (a new version of the
/// site, a run of the job), then `db copy` back to a new SQLite file: every
/// table has as many rows on both sides and the command compared their
/// digests; the marker is gone; the Hub on SQLite serves every space as
/// the Hub on PostgreSQL left it; and the PostgreSQL configuration is
/// refused from then on (C51).
#[test]
fn an_installation_copied_back_to_sqlite_serves_what_was_written_on_postgres() {
    let Some(server) =
        server("an_installation_copied_back_to_sqlite_serves_what_was_written_on_postgres")
    else {
        return;
    };
    let db = fresh(server);
    let mut hub = sqlite_hub();
    started(&mut hub);
    let site_dir = site(&hub);
    let job = job(&hub);
    serves_the_page(&hub);
    hub.stop();
    let to = target_config(&hub, &db);
    let copied = db_copy(&hub, &to);
    assert_eq!(copied.code, 0, "{}", copied.all());
    let sqlite_config = switch_to(&hub, &to);

    // A day of use on PostgreSQL.
    hub.start();
    serves_the_page(&hub);
    const LATER: &str = "<p>a page written on PostgreSQL</p>";
    std::fs::write(site_dir.join("index.html"), LATER).unwrap();
    deploy(&hub, &site_dir);
    let ran = hub
        .cli("admin", Some(&job), &["run", "--follow"], None)
        .ok();
    assert!(ran.stdout.contains(SECRET), "{}", ran.all());
    hub.stop();
    let on_postgres = pg_counts(&db).unwrap();

    // Back, into a new SQLite file: the old one is in the way until it is
    // moved aside.
    let back = |hub: &Hub| {
        hub_command(&[
            "db",
            "copy",
            "--config",
            hub.config_path().to_str().unwrap(),
            "--to",
            sqlite_config.to_str().unwrap(),
        ])
    };
    let refused = back(&hub);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(refused.all().contains("aside"), "{}", refused.all());
    for name in ["hub.db", "hub.db-wal", "hub.db-shm"] {
        let path = hub.data_dir().join(name);
        if path.exists() {
            std::fs::rename(&path, hub.dir.path().join(format!("{name}.before"))).unwrap();
        }
    }
    let copied = back(&hub);
    assert_eq!(copied.code, 0, "{}", copied.all());
    assert!(
        copied.stdout.contains("count and digest are equal"),
        "{}",
        copied.all()
    );
    assert!(!copied.all().contains(&db.password().to_owned()));
    assert!(!hub.data_dir().join("database_moved").exists());
    assert_eq!(sqlite_counts(&hub), on_postgres);
    assert!(
        on_postgres
            .iter()
            .any(|(table, n)| *table == "runs" && *n >= 1)
    );

    // The PostgreSQL configuration is refused: a Hub, `backup`,
    // `rotate-keys`; `check` reports it.
    let pg_config = hub.dir.path().join("hub-pg-after.toml");
    std::fs::rename(hub.config_path(), &pg_config).unwrap();
    std::fs::copy(&sqlite_config, hub.config_path()).unwrap();
    let pg = pg_config.to_str().unwrap();
    let backup_dir = hub.dir.path().join("pg-backup");
    for args in [
        vec!["serve", "--config", pg],
        vec!["backup", "--config", pg, backup_dir.to_str().unwrap()],
        vec!["rotate-keys", "--config", pg],
    ] {
        let mut command = Command::new("timeout");
        common::outside_a_cluster(&mut command);
        command.arg("30").arg(hub_binary()).args(&args);
        let refused = run(command, None);
        assert_ne!(refused.code, 0, "{args:?}: {}", refused.all());
        assert!(
            refused.all().contains("storage.database_moved"),
            "{args:?}: {}",
            refused.all()
        );
    }
    let check = hub_command(&["check", "--config", pg]);
    assert!(check.stdout.contains("MOVED"), "{}", check.all());
    // What this release cannot read of an older schema, `check` says.
    let not_made = "are not made until the upgrade";
    assert!(!check.stdout.contains(not_made), "{}", check.all());
    runtime().block_on(async {
        let mut conn = db.admin().await;
        sqlx::raw_sql(openseat_store::testing_galaxies::UNDO_ON_POSTGRES)
            .execute(&mut conn)
            .await
            .unwrap();
    });
    let check = hub_command(&["check", "--config", pg]);
    assert!(check.stdout.contains(not_made), "{}", check.all());

    // The Hub on SQLite serves what the Hub on PostgreSQL left.
    hub.start();
    let bearer = format!("Bearer {}", hub.token("admin"));
    hub.wait_for(
        "the page written on PostgreSQL",
        Duration::from_secs(60),
        || {
            let reply = hub.space("site", "GET", "/", &[("Authorization", &bearer)]);
            (reply.status == 200 && reply.text().contains(LATER)).then_some(())
        },
    );
    assert_eq!(deployments(&hub, "site"), 2);
    let ran = hub
        .cli("admin", Some(&job), &["run", "--follow"], None)
        .ok();
    assert!(ran.stdout.contains(SECRET), "{}", ran.all());
    hub.stop();
}
