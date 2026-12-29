//! A Postgres server for the tests of other crates (stage 5, piece
//! 5.1-C2): the Hub's Postgres subset, `e2e_postgres.rs`, and the test
//! stores of `openseat-auth` and `openseat-deploy`. Behind the feature
//! `testing`; a release build never has it.
//!
//! The server is described by the file that `OPENSEAT_TEST_POSTGRES`
//! names, in the format of `tests/postgres_conformance.rs`. Each
//! [`TestDatabase`] is a role and a schema of its own in the database
//! `openseat_test_hub`, which the first one of a process drops and makes
//! again, with the roles named `openseat_h_…`.

use crate::postgres::{Password, PgSettings, TlsMode};
use sqlx::Connection;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

/// The variable that names the server's file.
pub const VARIABLE: &str = "OPENSEAT_TEST_POSTGRES";

/// The variable that makes a missing server a failure.
pub const REQUIRE: &str = "OPENSEAT_REQUIRE_POSTGRES";

/// The database the test databases are made in.
pub const DATABASE: &str = "openseat_test_hub";

/// The server the tests use, as its file describes it.
#[derive(Debug)]
pub struct TestServer {
    pub host: String,
    pub port: u16,
    pub admin_user: String,
    admin_password: String,
    pub admin_database: String,
    pub tls: TlsMode,
    pub ca: Option<PathBuf>,
    /// The server under a name its certificate does not hold.
    pub other_name: Option<String>,
}

/// The server `OPENSEAT_TEST_POSTGRES` names, or `None`. Panics on a file
/// it cannot read.
pub fn server() -> Option<&'static TestServer> {
    static SERVER: OnceLock<Option<TestServer>> = OnceLock::new();
    SERVER
        .get_or_init(|| std::env::var_os(VARIABLE).map(|path| read(Path::new(&path))))
        .as_ref()
}

/// The variable that says the Postgres tests are skipped on purpose: a
/// run without a server and without it fails its sentinel tests.
pub const SKIP: &str = "OPENSEAT_SKIP_POSTGRES";

/// Whether `OPENSEAT_SKIP_POSTGRES=1`.
pub fn skipped() -> bool {
    std::env::var(SKIP).as_deref() == Ok("1")
}

/// Whether `OPENSEAT_REQUIRE_POSTGRES=1`.
pub fn required() -> bool {
    std::env::var(REQUIRE).as_deref() == Ok("1")
}

/// Says on the terminal, past the test harness's capture, that `test` did
/// not run for want of a server: one line, naming the variable.
pub fn say_skipped(test: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "skipped: {test}: {VARIABLE} names no Postgres server"
    );
}

/// The server, or `None` after [`say_skipped`].
pub fn server_or_skip(test: &str) -> Option<&'static TestServer> {
    let server = server();
    if server.is_none() {
        say_skipped(test);
    }
    server
}

fn read(path: &Path) -> TestServer {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read the file {VARIABLE} names: {e}"));
    let mut values = BTreeMap::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .unwrap_or_else(|| panic!("a line of the server's file is not `key = value`"));
        values.insert(key.trim().to_owned(), value.trim().to_owned());
    }
    let get = |key: &str| {
        values
            .get(key)
            .cloned()
            .unwrap_or_else(|| panic!("the server's file has no `{key}`"))
    };
    let admin_password = std::fs::read_to_string(get("admin_password_file"))
        .unwrap_or_else(|e| panic!("cannot read the administrative password's file: {e}"))
        .trim_end_matches(['\n', '\r'])
        .to_owned();
    TestServer {
        host: get("host"),
        port: get("port").parse().expect("a port number"),
        admin_user: get("admin_user"),
        admin_password,
        admin_database: values
            .get("admin_database")
            .cloned()
            .unwrap_or_else(|| "postgres".to_owned()),
        tls: match values.get("tls").map(String::as_str) {
            None | Some("verify-full") => TlsMode::VerifyFull,
            Some("verify-ca") => TlsMode::VerifyCa,
            Some("disable") => TlsMode::Disable,
            Some(_) => panic!("`tls` is verify-full, verify-ca or disable"),
        },
        ca: values.get("tls_ca_file").map(PathBuf::from),
        other_name: values.get("other_name").cloned(),
    }
}

/// Drops what an earlier process left, and makes the database.
const DROP_DATABASE: &str = "DROP DATABASE IF EXISTS openseat_test_hub WITH (FORCE)";

const DROP_ROLES: &str = "DO $$ DECLARE r text; BEGIN
        FOR r IN SELECT rolname FROM pg_roles WHERE rolname LIKE 'openseat\\_h\\_%'
        LOOP EXECUTE format('DROP ROLE %I', r); END LOOP;
    END $$";

const CREATE_DATABASE: &str = "CREATE DATABASE openseat_test_hub";

/// Makes a role and a schema it owns, alone on its search path. Every
/// name is bound, and quoted by the server.
const MAKE: &str = "CREATE FUNCTION pg_temp.make_hub(role text, password text, schema text)
    RETURNS void LANGUAGE plpgsql AS $$
    BEGIN
        EXECUTE format('CREATE ROLE %I LOGIN PASSWORD %L', role, password);
        EXECUTE format('CREATE SCHEMA %I AUTHORIZATION %I', schema, role);
        EXECUTE format('ALTER ROLE %I SET search_path = %I', role, schema);
    END $$";

const CALL_MAKE: &str = "SELECT pg_temp.make_hub($1, $2, $3)";

/// Drops a schema with everything in it and makes it again, empty and
/// owned by the role. Every name is bound, and quoted by the server.
const REMAKE: &str = "CREATE FUNCTION pg_temp.remake_schema(role text, schema text)
    RETURNS void LANGUAGE plpgsql AS $$
    BEGIN
        EXECUTE format('DROP SCHEMA %I CASCADE', schema);
        EXECUTE format('CREATE SCHEMA %I AUTHORIZATION %I', schema, role);
    END $$";

const CALL_REMAKE: &str = "SELECT pg_temp.remake_schema($1, $2)";

/// Drops a schema with everything in it, and its role. Every name is
/// bound, and quoted by the server.
const DROP: &str = "CREATE FUNCTION pg_temp.drop_hub(role text, schema text)
    RETURNS void LANGUAGE plpgsql AS $$
    BEGIN
        EXECUTE format('DROP SCHEMA %I CASCADE', schema);
        EXECUTE format('DROP ROLE %I', role);
    END $$";

const CALL_DROP: &str = "SELECT pg_temp.drop_hub($1, $2)";

/// Ends every session of a role but the caller's.
const END_SESSIONS: &str = "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
    WHERE usename = $1 AND pid <> pg_backend_pid()";

impl TestServer {
    fn options(&self, database: &str) -> PgConnectOptions {
        let mut options = PgConnectOptions::new_without_pgpass()
            .host(&self.host)
            .port(self.port)
            .username(&self.admin_user)
            .password(&self.admin_password)
            .database(database)
            .ssl_mode(match self.tls {
                TlsMode::VerifyFull => PgSslMode::VerifyFull,
                TlsMode::VerifyCa => PgSslMode::VerifyCa,
                TlsMode::Disable => PgSslMode::Disable,
            });
        if let Some(ca) = &self.ca {
            options = options.ssl_root_cert(ca);
        }
        options
    }

    /// A connection of the administrative role to `database`.
    pub async fn admin(&self, database: &str) -> PgConnection {
        PgConnection::connect_with(&self.options(database))
            .await
            .expect("the administrative role connects")
    }

    async fn prepared(&self) {
        static PREPARED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
        PREPARED
            .get_or_init(|| async {
                let mut conn = self.admin(&self.admin_database).await;
                sqlx::raw_sql(DROP_DATABASE)
                    .execute(&mut conn)
                    .await
                    .expect("the test database is dropped");
                sqlx::raw_sql(DROP_ROLES)
                    .execute(&mut conn)
                    .await
                    .expect("the test roles are dropped");
                sqlx::raw_sql(CREATE_DATABASE)
                    .execute(&mut conn)
                    .await
                    .expect("the test database is made");
                let _ = conn.close().await;
            })
            .await;
    }

    /// A role and a schema of their own, in [`DATABASE`].
    pub async fn fresh(&'static self) -> TestDatabase {
        self.prepared().await;
        let id = hex();
        let made = TestDatabase {
            server: self,
            role: format!("openseat_h_{id}"),
            schema: format!("h_{id}"),
            password: hex(),
        };
        let mut conn = self.admin(DATABASE).await;
        sqlx::raw_sql(MAKE).execute(&mut conn).await.unwrap();
        sqlx::query(CALL_MAKE)
            .bind(&made.role)
            .bind(&made.password)
            .bind(&made.schema)
            .execute(&mut conn)
            .await
            .expect("the role and the schema are made");
        let _ = conn.close().await;
        made
    }
}

fn hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// A role and a schema of one test.
#[derive(Debug)]
pub struct TestDatabase {
    pub server: &'static TestServer,
    pub role: String,
    pub schema: String,
    password: String,
}

impl TestDatabase {
    /// The store's settings for this role and schema.
    pub fn settings(&self) -> PgSettings {
        let server = self.server;
        let mut settings = PgSettings::new(server.host.clone());
        settings.port = server.port;
        settings.name = DATABASE.to_owned();
        settings.user = self.role.clone();
        settings.schema = self.schema.clone();
        settings.password = Some(Password::new(self.password.clone()));
        settings.tls = server.tls;
        settings.ca = server.ca.clone();
        settings.connect_timeout = Duration::from_secs(30);
        settings
    }

    /// Writes the password into `password_file`, readable by its owner
    /// alone, and returns a Hub's `[database]` table for this role and
    /// schema, reaching the server at `host` and `port`.
    pub fn database_table_at(&self, password_file: &Path, host: &str, port: u16) -> String {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(password_file)
            .expect("the password file is written");
        file.write_all(self.password.as_bytes()).unwrap();
        let server = self.server;
        let tls = match server.tls {
            TlsMode::VerifyFull => "verify-full",
            TlsMode::VerifyCa => "verify-ca",
            TlsMode::Disable => "disable",
        };
        let ca = match &server.ca {
            Some(ca) => format!("tls_ca_file = \"{}\"\n", ca.display()),
            None => String::new(),
        };
        format!(
            "\n[database]\nkind = \"postgres\"\nhost = \"{host}\"\nport = {port}\n\
             name = \"{DATABASE}\"\nuser = \"{}\"\nschema = \"{}\"\n\
             password_file = \"{}\"\ntls = \"{tls}\"\n{ca}",
            self.role,
            self.schema,
            password_file.display(),
        )
    }

    /// As [`TestDatabase::database_table_at`], at the server's own host
    /// and port.
    pub fn database_table(&self, password_file: &Path) -> String {
        self.database_table_at(password_file, &self.server.host, self.server.port)
    }

    /// The administrative role, on this schema.
    pub async fn admin(&self) -> PgConnection {
        let mut conn = self.server.admin(DATABASE).await;
        sqlx::query("SELECT set_config('search_path', $1, false)")
            .bind(&self.schema)
            .execute(&mut conn)
            .await
            .unwrap();
        conn
    }

    /// The role's password: for a client program the test runs as an
    /// operator would, with the password at hand.
    pub fn password(&self) -> &str {
        &self.password
    }

    /// Drops the schema with everything in it and makes it again, empty
    /// and owned by the role, as an operator does before a restore. The
    /// role's sessions are ended first.
    pub async fn remake_schema(&self) {
        self.end_sessions().await;
        let mut conn = self.server.admin(DATABASE).await;
        sqlx::raw_sql(REMAKE).execute(&mut conn).await.unwrap();
        sqlx::query(CALL_REMAKE)
            .bind(&self.role)
            .bind(&self.schema)
            .execute(&mut conn)
            .await
            .expect("the schema is made again");
        let _ = conn.close().await;
    }

    /// Drops the schema with everything in it, and the role, whose sessions
    /// are ended first: for a test that makes hundreds. Each schema has some
    /// megabytes on the server's disk, and statistics of each of its tables
    /// and indexes in the server's shared memory, until it is dropped.
    pub async fn drop_all(self) {
        self.end_sessions().await;
        let mut conn = self.server.admin(DATABASE).await;
        sqlx::raw_sql(DROP).execute(&mut conn).await.unwrap();
        sqlx::query(CALL_DROP)
            .bind(&self.role)
            .bind(&self.schema)
            .execute(&mut conn)
            .await
            .expect("the schema and the role are dropped");
        let _ = conn.close().await;
    }

    /// The arguments and the environment by which a client program of
    /// PostgreSQL reaches this database as the role, without its password.
    pub fn client(&self) -> (String, Vec<(&'static str, String)>) {
        let server = self.server;
        let arguments = format!(
            "--host={} --port={} --username={} --dbname={DATABASE}",
            server.host, server.port, self.role
        );
        let mut environment = vec![("PGSSLMODE", server.tls.as_str().to_owned())];
        if let Some(ca) = &server.ca {
            environment.push(("PGSSLROOTCERT", ca.display().to_string()));
        }
        (arguments, environment)
    }

    /// Ends every session of this role: what a server restart does to it.
    pub async fn end_sessions(&self) -> i64 {
        let mut conn = self.server.admin(DATABASE).await;
        let ended: i64 = sqlx::query_scalar(END_SESSIONS)
            .bind(&self.role)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let _ = conn.close().await;
        ended
    }
}

/// Where a test's store is, so that a test can open it again as a Hub's
/// restart does.
#[derive(Debug)]
pub enum StoreAt {
    Sqlite(PathBuf),
    Postgres(TestDatabase),
}

impl StoreAt {
    /// A role and schema of its own when `OPENSEAT_TEST_POSTGRES` names a
    /// server, else the SQLite file `path`.
    pub async fn new(path: &Path) -> StoreAt {
        match server() {
            Some(server) => StoreAt::Postgres(server.fresh().await),
            None => StoreAt::Sqlite(path.to_owned()),
        }
    }

    /// Opens the store, migrating it.
    pub async fn open(&self, now: crate::model::Millis) -> crate::StoreResult<crate::HubStore> {
        match self {
            StoreAt::Sqlite(path) => Ok(crate::sqlite::SqliteStore::open(path, now).await?.into()),
            StoreAt::Postgres(made) => Ok(crate::postgres::PgStore::open(&made.settings(), now)
                .await?
                .into()),
        }
    }
}

/// A store for a test: on a role and schema of its own when
/// `OPENSEAT_TEST_POSTGRES` names a server, else the SQLite file `path`.
pub async fn store_at(path: &Path, now: crate::model::Millis) -> crate::HubStore {
    StoreAt::new(path)
        .await
        .open(now)
        .await
        .expect("the test store opens")
}

/// The file in a test's directory that keeps its `[database]` table.
pub const TABLE_FILE: &str = "test-database.toml";

/// The `[database]` table for a Hub whose files are in `dir`: nothing
/// without a server, so that the Hub is on SQLite; else a role and schema
/// of its own, the same for every call with the same `dir`, so that a
/// Hub started again finds its data. Callable inside a runtime or not.
pub fn database_table_for(dir: &Path) -> String {
    let Some(server) = server() else {
        return String::new();
    };
    let kept = dir.join(TABLE_FILE);
    if let Ok(table) = std::fs::read_to_string(&kept) {
        return table;
    }
    let password_file = dir.join("test-database-password");
    let table = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime");
                let made = runtime.block_on(server.fresh());
                made.database_table(&password_file)
            })
            .join()
            .expect("the test database is made")
    });
    std::fs::write(&kept, &table).expect("the test database's table is kept");
    table
}
