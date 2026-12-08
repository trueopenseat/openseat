//! The harness of stage 5.2 (piece 5.2-H): the database of a cluster.
//!
//! Two kinds (C112):
//!
//! *   **A server of the harness's own**, started from the server programs
//!     on the machine on a data directory under the cluster's directory.
//!     [`Database`] owns the process: it can stop it, start it, and start
//!     it again on the same data with a clock that is ahead
//!     ([`Database::restart_shifted`]), by a time-shifting library that is
//!     loaded before the server's own.
//! *   **The server `OPENSEAT_TEST_POSTGRES` names**, which somebody else
//!     runs. For the tests that need no fault of the server itself. Here
//!     "stopped" is the relays' switch: every node's connections are
//!     closed and refused, and the server goes on.
//!
//! In both, every node reaches the server through a relay of its own
//! (`cluster_net.rs`), and the test reads the database beside the nodes:
//! directly ([`Database::sql`]) or through a node's relay
//! ([`Database::sql_through`]).

#![allow(dead_code)]

use super::net::{Mode, Relay, Switch};
use super::ns::RunAs;
use openseat_store::testing_postgres::{self as pg, TestDatabase};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{Connection, Row};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Names the directory with `postgres`, `initdb` and `pg_ctl`, where the
/// harness would not find it.
pub const PROGRAMS_VARIABLE: &str = "OPENSEAT_TEST_POSTGRES_PROGRAMS";

/// Names the time-shifting library, where the harness would not find it.
pub const SHIFT_LIBRARY_VARIABLE: &str = "OPENSEAT_TEST_SHIFT_LIBRARY";

/// Runs the work that `make` gives to its end on a runtime of its own.
/// The tests are not asynchronous; this is callable from any of their
/// threads.
pub fn block<T: Send, W: Future<Output = T>>(make: impl FnOnce() -> W + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a runtime is built")
                    .block_on(make())
            })
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
    })
}

/// The directory of the server programs: the one the variable names,
/// else the newest version under `/usr/lib/postgresql`, else the
/// directory of a `postgres` on the `PATH`. Or what is missing.
pub fn server_programs() -> Result<PathBuf, String> {
    let complete = |dir: &Path| dir.join("postgres").is_file() && dir.join("initdb").is_file();
    if let Some(named) = std::env::var_os(PROGRAMS_VARIABLE) {
        let dir = PathBuf::from(named);
        return if complete(&dir) {
            Ok(dir)
        } else {
            Err(format!(
                "{PROGRAMS_VARIABLE} names {}, which does not hold `postgres` and `initdb`",
                dir.display()
            ))
        };
    }
    let mut versions: Vec<(u32, PathBuf)> = std::fs::read_dir("/usr/lib/postgresql")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let version = entry.file_name().to_string_lossy().parse::<u32>().ok()?;
            Some((version, entry.path().join("bin")))
        })
        .filter(|(_, dir)| complete(dir))
        .collect();
    versions.sort();
    if let Some((_, dir)) = versions.pop() {
        return Ok(dir);
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .find(|dir| complete(dir))
        .ok_or_else(|| {
            format!(
                "the server programs of PostgreSQL (`postgres`, `initdb`) are not under \
                 /usr/lib/postgresql/<version>/bin nor on the PATH; install the server's \
                 package, or name their directory with {PROGRAMS_VARIABLE}"
            )
        })
}

/// The time-shifting library: the one the variable names, else
/// `libfaketime.so.1` where the distribution's package puts it. Or what
/// is missing.
pub fn shift_library() -> Result<PathBuf, String> {
    if let Some(named) = std::env::var_os(SHIFT_LIBRARY_VARIABLE) {
        let file = PathBuf::from(named);
        return if file.is_file() {
            Ok(file)
        } else {
            Err(format!(
                "{SHIFT_LIBRARY_VARIABLE} names {}, which is not a file",
                file.display()
            ))
        };
    }
    let mut places = vec![PathBuf::from("/usr/lib/faketime/libfaketime.so.1")];
    for entry in std::fs::read_dir("/usr/lib")
        .into_iter()
        .flatten()
        .flatten()
    {
        places.push(entry.path().join("faketime/libfaketime.so.1"));
    }
    places.push(PathBuf::from("/usr/lib64/faketime/libfaketime.so.1"));
    places
        .into_iter()
        .find(|file| file.is_file())
        .ok_or_else(|| {
            format!(
                "the time-shifting library libfaketime.so.1 is not under /usr/lib; install the \
             package `libfaketime`, or name the file with {SHIFT_LIBRARY_VARIABLE}"
            )
        })
}

fn random_hex() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system gives random bytes");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Makes an authority and a certificate for `localhost` in `dir`: a Hub
/// reaches a server over the network with TLS only. The files are
/// `ca.crt`, `server.crt` and `server.key`.
fn make_certificate(dir: &Path) {
    let ca_key = rcgen::KeyPair::generate().expect("a key");
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "cluster harness authority");
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    let ca = ca_params.self_signed(&ca_key).expect("an authority");
    let key = rcgen::KeyPair::generate().expect("a key");
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let certificate = params.signed_by(&key, &ca, &ca_key).expect("a certificate");
    std::fs::write(dir.join("ca.crt"), ca.pem()).expect("the authority is written");
    std::fs::write(dir.join("server.crt"), certificate.pem()).expect("the certificate is written");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join("server.key"))
        .expect("the key's file opens");
    file.write_all(key.serialize_pem().as_bytes())
        .expect("the key is written");
}

/// The database of the Hubs on a server of the harness's own.
const OWN_DATABASE: &str = "openseat_cluster";
const OWN_ROLE: &str = "openseat_hub";
const OWN_SCHEMA: &str = "openseat";
const OWN_ADMIN: &str = "postgres";

/// A server process that the harness runs.
struct OwnServer {
    programs: PathBuf,
    dir: PathBuf,
    port: u16,
    admin_password: String,
    role_password: String,
    /// The user the server runs as, when the test is root: the server
    /// refuses to run as root.
    run_as: Option<RunAs>,
    child: Option<Child>,
    /// How far ahead the running server's clock is.
    shift: Duration,
}

impl OwnServer {
    fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("server.log")
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    fn command(&self, program: &str) -> Command {
        let program = self.programs.join(program);
        match &self.run_as {
            None => Command::new(program),
            Some(user) => user.command(&program),
        }
    }

    fn admin_options(&self, database: &str) -> PgConnectOptions {
        PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(self.port)
            .username(OWN_ADMIN)
            .password(&self.admin_password)
            .database(database)
            .ssl_mode(PgSslMode::Disable)
    }

    /// Starts the server with its clock `shift` ahead, and waits until it
    /// takes a connection.
    fn start(&mut self, shift: Duration) {
        assert!(self.child.is_none(), "the database server runs already");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .expect("the server's log opens");
        let mut command = self.command("postgres");
        command
            .arg("-D")
            .arg(self.data())
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("the log is shared"))
            .stderr(log);
        if !shift.is_zero() {
            let library = shift_library().unwrap_or_else(|why| panic!("{why}"));
            command
                .env("LD_PRELOAD", library)
                .env("FAKETIME", format!("+{}s", shift.as_secs()))
                // Waits inside the server count real time.
                .env("DONT_FAKE_MONOTONIC", "1");
        }
        let mut child = command.spawn().expect("the database server starts");
        let options = self.admin_options("postgres");
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let connected = block(|| async {
                match PgConnection::connect_with(&options).await {
                    Ok(conn) => {
                        let _ = conn.close().await;
                        true
                    }
                    Err(_) => false,
                }
            });
            if connected {
                break;
            }
            if let Some(status) = child.try_wait().expect("the server's state is read") {
                panic!(
                    "the database server ended at start ({status}):\n{}",
                    self.log()
                );
            }
            assert!(
                Instant::now() < deadline,
                "the database server took no connection within 120 s:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        self.child = Some(child);
        self.shift = shift;
    }

    /// Stops the server as its "fast" shutdown does, and waits for it.
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        signal(child.id(), rustix::process::Signal::INT);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if child
                .try_wait()
                .expect("the server's state is read")
                .is_some()
            {
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Sends `signal` to the process `pid`. A process that is gone is no
/// error.
pub fn signal(pid: u32, signal: rustix::process::Signal) {
    if let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, signal);
    }
}

enum Kind {
    Own(Box<OwnServer>),
    Given(TestDatabase),
}

struct Inner {
    kind: Kind,
}

/// The database of a cluster.
pub struct Database {
    inner: Mutex<Inner>,
    all: Arc<Switch>,
    relays: Mutex<Vec<Arc<Relay>>>,
}

/// Why a cluster cannot have its database here.
#[derive(Debug)]
pub struct Missing(pub String);

impl Database {
    /// A server of the harness's own in `dir`, which must exist and be
    /// empty. `run_as` names the user the server runs as when the test is
    /// root.
    pub fn own(dir: &Path, run_as: Option<&RunAs>) -> Result<Database, Missing> {
        let programs = server_programs().map_err(Missing)?;
        let mut server = OwnServer {
            programs,
            dir: dir.to_owned(),
            port: 0,
            admin_password: random_hex(),
            role_password: random_hex(),
            run_as: run_as.cloned(),
            child: None,
            shift: Duration::ZERO,
        };
        let password_file = dir.join("admin-password");
        std::fs::write(&password_file, &server.admin_password).expect("the password is written");
        make_certificate(dir);
        if let Some(user) = run_as {
            user.own(dir);
        }
        let made = server
            .command("initdb")
            .arg("-D")
            .arg(server.data())
            .args(["-U", OWN_ADMIN, "--auth=scram-sha-256", "--no-sync"])
            .args(["--encoding=UTF8", "--locale=C"])
            .arg(format!("--pwfile={}", password_file.display()))
            .output()
            .expect("initdb runs");
        assert!(
            made.status.success(),
            "initdb failed:\n{}\n{}",
            String::from_utf8_lossy(&made.stdout),
            String::from_utf8_lossy(&made.stderr)
        );
        // The server cannot choose its own port and say which; a port that
        // another process took in between is tried again.
        let conf = server.data().join("postgresql.conf");
        let base = std::fs::read_to_string(&conf).expect("the server's configuration is read");
        for attempt in 0.. {
            server.port = crate::common::free_port();
            std::fs::write(
                &conf,
                format!(
                    "{base}\nport = {}\nlisten_addresses = '127.0.0.1'\n\
                     unix_socket_directories = ''\nfsync = off\nmax_connections = 200\n\
                     ssl = on\nssl_cert_file = '{dir}/server.crt'\n\
                     ssl_key_file = '{dir}/server.key'\n",
                    server.port,
                    dir = dir.display()
                ),
            )
            .expect("the server's configuration is written");
            let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                server.start(Duration::ZERO)
            }));
            match started {
                Ok(()) => break,
                Err(why) if attempt >= 2 => std::panic::resume_unwind(why),
                Err(_) => {
                    if let Some(mut child) = server.child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
        }
        let options = server.admin_options("postgres");
        let role_password = server.role_password.clone();
        block(|| async {
            let mut conn = PgConnection::connect_with(&options).await.unwrap();
            sqlx::raw_sql(&format!("CREATE DATABASE {OWN_DATABASE}"))
                .execute(&mut conn)
                .await
                .expect("the database is made");
            let _ = conn.close().await;
        });
        let options = server.admin_options(OWN_DATABASE);
        block(|| async {
            let mut conn = PgConnection::connect_with(&options).await.unwrap();
            // The password is of the harness's own making: hexadecimal.
            sqlx::raw_sql(&format!(
                "CREATE ROLE {OWN_ROLE} LOGIN PASSWORD '{role_password}';
                 CREATE SCHEMA {OWN_SCHEMA} AUTHORIZATION {OWN_ROLE};
                 ALTER ROLE {OWN_ROLE} SET search_path = {OWN_SCHEMA}"
            ))
            .execute(&mut conn)
            .await
            .expect("the role and the schema are made");
            let _ = conn.close().await;
        });
        Ok(Database::of(Kind::Own(Box::new(server))))
    }

    /// A role and a schema of their own on the server that
    /// `OPENSEAT_TEST_POSTGRES` names.
    pub fn given() -> Result<Database, Missing> {
        let server = pg::server()
            .ok_or_else(|| Missing(format!("{} names no Postgres server", pg::VARIABLE)))?;
        let made = block(|| server.fresh());
        Ok(Database::of(Kind::Given(made)))
    }

    fn of(kind: Kind) -> Database {
        Database {
            inner: Mutex::new(Inner { kind }),
            all: Switch::new(),
            relays: Mutex::new(Vec::new()),
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the harness runs the server.
    pub fn owned(&self) -> bool {
        matches!(self.inner().kind, Kind::Own(_))
    }

    /// The server's own address, past every relay.
    pub fn address(&self) -> (String, u16) {
        match &self.inner().kind {
            Kind::Own(server) => ("127.0.0.1".to_owned(), server.port),
            Kind::Given(db) => (db.server.host.clone(), db.server.port),
        }
    }

    /// A relay of its own for one more node.
    pub fn relay(&self) -> Arc<Relay> {
        let (host, port) = self.address();
        let relay = Arc::new(Relay::start(&host, port, Arc::clone(&self.all)));
        self.relays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::clone(&relay));
        relay
    }

    /// The `[database]` table of a node that reaches the server at
    /// `port` of this machine, with the password in `password_file`.
    pub fn table_at(&self, password_file: &Path, port: u16) -> String {
        match &self.inner().kind {
            Kind::Given(db) => db.database_table_at(password_file, "localhost", port),
            Kind::Own(server) => {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(password_file)
                    .expect("the password file is written");
                file.write_all(server.role_password.as_bytes()).unwrap();
                format!(
                    "\n[database]\nkind = \"postgres\"\nhost = \"localhost\"\nport = {port}\n\
                     name = \"{OWN_DATABASE}\"\nuser = \"{OWN_ROLE}\"\nschema = \"{OWN_SCHEMA}\"\n\
                     password_file = \"{}\"\ntls = \"verify-full\"\n\
                     tls_ca_file = \"{}\"\n",
                    password_file.display(),
                    server.dir.join("ca.crt").display()
                )
            }
        }
    }

    // -----------------------------------------------------------------
    // Faults.

    /// The database stops for every node. A server of the harness's own
    /// is stopped; with a server that somebody else runs, every relay
    /// closes its connections and refuses new ones.
    pub fn stop(&self) {
        match &mut self.inner().kind {
            Kind::Own(server) => server.stop(),
            Kind::Given(_) => self.all.set(Mode::Refuse),
        }
    }

    /// The database is back, as it was before [`Database::stop`]: a
    /// server of the harness's own with the clock it had.
    pub fn start(&self) {
        match &mut self.inner().kind {
            Kind::Own(server) => {
                if server.child.is_none() {
                    let shift = server.shift;
                    server.start(shift);
                }
            }
            Kind::Given(_) => self.all.set(Mode::Pass),
        }
    }

    /// Every piece that any node sends waits `by` on its way to the
    /// server. Zero ends it.
    pub fn slow(&self, by: Duration) {
        self.all.set(if by.is_zero() {
            Mode::Pass
        } else {
            Mode::Delay(by)
        });
    }

    /// Stops the server and serves the same data from a server process
    /// whose clock is `by` ahead. Fails the test when the server's own
    /// time does not show the shift within 2 s, and for a server that the
    /// harness does not run. Zero gives the machine's clock again.
    pub fn restart_shifted(&self, by: Duration) {
        {
            let mut inner = self.inner();
            let Kind::Own(server) = &mut inner.kind else {
                panic!(
                    "restart_shifted needs a database server of the harness's own \
                     (ClusterOptions::own_database); the server {} names is run by somebody else",
                    pg::VARIABLE
                );
            };
            server.stop();
            server.start(by);
        }
        let ahead = self.clock_ahead();
        let wanted = by.as_secs_f64();
        assert!(
            (ahead - wanted).abs() <= 2.0,
            "the database server's clock is {ahead:.3} s ahead of the test's after a restart \
             that asked for {wanted} s: the shift does not show"
        );
    }

    /// How many seconds the server's own time is ahead of the test's.
    pub fn clock_ahead(&self) -> f64 {
        let before = SystemTime::now();
        let rows = self.sql("SELECT extract(epoch FROM clock_timestamp())::float8 AS now");
        let after = SystemTime::now();
        let server = rows[0]["now"]
            .as_f64()
            .expect("the server's time is a number");
        let seconds = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        server - (seconds(before) + seconds(after)) / 2.0
    }

    // -----------------------------------------------------------------
    // Reading and writing beside the nodes.

    /// Runs `sql` on the Hubs' schema as an administrative role, on a
    /// connection that passes no relay. A `SELECT`, `WITH`, `VALUES` or
    /// `SHOW` gives its rows, each as a JSON object by column name; any
    /// other statement gives no row.
    pub fn sql(&self, sql: &str) -> Vec<serde_json::Value> {
        let sql = sql.to_owned();
        let inner = self.inner();
        match &inner.kind {
            Kind::Own(server) => {
                let options = server.admin_options(OWN_DATABASE);
                block(move || async move {
                    let mut conn = PgConnection::connect_with(&options)
                        .await
                        .expect("the administrative role connects");
                    sqlx::raw_sql(&format!("SET search_path = {OWN_SCHEMA}"))
                        .execute(&mut conn)
                        .await
                        .unwrap();
                    let rows = run(&mut conn, &sql).await;
                    let _ = conn.close().await;
                    rows
                })
            }
            Kind::Given(db) => block(move || async move {
                let mut conn = db.admin().await;
                let rows = run(&mut conn, &sql).await;
                let _ = conn.close().await;
                rows
            }),
        }
    }

    /// Runs `sql` as the Hubs' own role through the relay of `relay`, as
    /// a statement of that node travels. `None` when no answer came
    /// within `limit`: neither rows nor an error.
    pub fn sql_through(
        &self,
        relay: &Relay,
        sql: &str,
        limit: Duration,
    ) -> Option<Result<Vec<serde_json::Value>, String>> {
        let conn = self.connect_through(relay, limit)?;
        match conn {
            Ok(mut conn) => conn.sql(sql, limit),
            Err(why) => Some(Err(why)),
        }
    }

    /// A connection of the Hubs' own role through `relay`, kept open for
    /// several statements. `None` when it was not made within `limit`.
    pub fn connect_through(
        &self,
        relay: &Relay,
        limit: Duration,
    ) -> Option<Result<Through, String>> {
        let inner = self.inner();
        let options = match &inner.kind {
            // As a Hub connects: by name, with the authority's certificate.
            Kind::Own(server) => PgConnectOptions::new_without_pgpass()
                .host("localhost")
                .port(relay.port())
                .username(OWN_ROLE)
                .password(&server.role_password)
                .database(OWN_DATABASE)
                .ssl_mode(PgSslMode::VerifyFull)
                .ssl_root_cert(server.dir.join("ca.crt")),
            Kind::Given(db) => {
                use openseat_store::postgres::TlsMode;
                let server = db.server;
                let mut options = PgConnectOptions::new_without_pgpass()
                    .host("localhost")
                    .port(relay.port())
                    .username(&db.role)
                    .password(db.password())
                    .database(pg::DATABASE)
                    .ssl_mode(match server.tls {
                        TlsMode::VerifyFull => PgSslMode::VerifyFull,
                        TlsMode::VerifyCa => PgSslMode::VerifyCa,
                        TlsMode::Disable => PgSslMode::Disable,
                    });
                if let Some(ca) = &server.ca {
                    options = options.ssl_root_cert(ca);
                }
                options
            }
        };
        drop(inner);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a runtime is built");
        let connected = runtime.block_on(async {
            tokio::time::timeout(limit, PgConnection::connect_with(&options)).await
        });
        match connected {
            Err(_) => None,
            Ok(Err(why)) => Some(Err(why.to_string())),
            Ok(Ok(conn)) => Some(Ok(Through {
                runtime,
                conn: Some(conn),
            })),
        }
    }

    /// Every table of the Hubs' schema with the number of its rows and a
    /// digest of them.
    pub fn tables(&self) -> BTreeMap<String, (i64, String)> {
        let names = self.sql(
            "SELECT table_name::text AS name FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' ORDER BY 1",
        );
        let mut tables = BTreeMap::new();
        for row in names {
            let name = row["name"].as_str().unwrap().to_owned();
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "a table's name is plain: {name}"
            );
            let found = self.sql(&format!(
                "SELECT count(*) AS rows, \
                 coalesce(md5(string_agg(t::text, E'\\n' ORDER BY t::text)), '') AS digest \
                 FROM \"{name}\" t"
            ));
            tables.insert(
                name,
                (
                    found[0]["rows"].as_i64().unwrap(),
                    found[0]["digest"].as_str().unwrap().to_owned(),
                ),
            );
        }
        tables
    }

    /// The end of the log of a server of the harness's own.
    pub fn server_log(&self) -> String {
        match &self.inner().kind {
            Kind::Own(server) => server.log(),
            Kind::Given(_) => String::new(),
        }
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Kind::Own(server) = &mut self.inner().kind {
            server.stop();
        }
    }
}

/// Whether `sql` gives rows.
fn gives_rows(sql: &str) -> bool {
    let first = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(first.as_str(), "select" | "with" | "values" | "show")
}

async fn try_run(
    conn: &mut PgConnection,
    sql: &str,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    if !gives_rows(sql) {
        sqlx::raw_sql(sql).execute(conn).await?;
        return Ok(Vec::new());
    }
    let first = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if first == "show" {
        let rows = sqlx::raw_sql(sql).fetch_all(conn).await?;
        return Ok(rows
            .iter()
            .map(|row| serde_json::json!({ "value": row.try_get::<String, _>(0).unwrap_or_default() }))
            .collect());
    }
    let wrapped = format!("SELECT row_to_json(q)::text FROM ({sql}) q");
    let rows = sqlx::raw_sql(&wrapped).fetch_all(conn).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let text: String = row.try_get(0).expect("a row as text");
            serde_json::from_str(&text).expect("a row as JSON")
        })
        .collect())
}

async fn run(conn: &mut PgConnection, sql: &str) -> Vec<serde_json::Value> {
    try_run(conn, sql)
        .await
        .unwrap_or_else(|why| panic!("the statement failed: {why}\n{sql}"))
}

/// A connection through a node's relay.
pub struct Through {
    runtime: tokio::runtime::Runtime,
    conn: Option<PgConnection>,
}

impl Through {
    /// Runs one statement, sent in one piece. `None` when no answer came
    /// within `limit`; the connection is of no use afterwards.
    pub fn sql(
        &mut self,
        sql: &str,
        limit: Duration,
    ) -> Option<Result<Vec<serde_json::Value>, String>> {
        let mut conn = self.conn.take().expect("the connection is still usable");
        let done = self.runtime.block_on(async {
            match tokio::time::timeout(limit, try_run(&mut conn, sql)).await {
                Ok(done) => Some((done, conn)),
                // Dropped in the middle of an exchange: closed, not used again.
                Err(_) => None,
            }
        });
        let (done, conn) = done?;
        self.conn = Some(conn);
        Some(done.map_err(|why| why.to_string()))
    }
}
