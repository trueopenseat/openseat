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
//!
//! **One fault at a time.** [`Database::stop`], [`Database::slow_pieces`]
//! and [`Database::restart_shifted`] fail the test while a node's own way
//! to the database is cut or slowed, and a node's way is not changed while
//! the database as a whole is slowed or stopped. [`Database::start`] undoes
//! a stop and nothing else: a slowdown that was set stays.
//!
//! **What a server of the harness's own leaves.** Nothing: it is stopped
//! in order, and [`Database::close`] names every shared-memory segment and
//! every file under `/dev/shm` of the server that is still there
//! afterwards. A cluster fails its test for any.

#![allow(dead_code)]

use super::net::{Mode, Relay, Switch, Whole};
use super::ns::RunAs;
use openseat_store::HubStore;
use openseat_store::postgres::{Migrations, PgStore};
use openseat_store::testing_postgres::{self as pg, TestDatabase};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgSslMode};
use sqlx::{Connection, Row};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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
    /// Where the server's data is: `dir/data`, and for a standby a
    /// directory of its own.
    data_dir: PathBuf,
    log_file: PathBuf,
    port: u16,
    admin_password: String,
    role_password: String,
    /// The user the server runs as, when the test is root: the server
    /// refuses to run as root.
    run_as: Option<RunAs>,
    child: Option<Child>,
    /// How far ahead the running server's clock is.
    shift: Duration,
    /// Every shared-memory segment and file under `/dev/shm` that a
    /// process of this server was seen with.
    shared_memory: BTreeSet<String>,
    /// When the server process that runs was started.
    started_at: u64,
}

/// The shared memory of the processes `pids`, as the system shows it:
/// the files under `/dev/shm` that one of them has mapped or that carry
/// its number in their name, by path, and the System V segments that one
/// of them made, as `sysv:<id>`. What is claimed by a number alone, not
/// by a mapping, must also be no older than `since`, in seconds of the
/// machine's clock: a process that is gone may have had the same number
/// and left a file or a segment that is not this server's.
fn shared_memory_of(pids: &[u32], since: u64) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for pid in pids {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default();
        for line in maps.lines() {
            if let Some(at) = line.find("/dev/shm/") {
                found.insert(line[at..].trim_end_matches(" (deleted)").to_owned());
            }
        }
    }
    // The time-shifting library names its files after the process.
    for entry in std::fs::read_dir("/dev/shm")
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let number = name.rsplit('_').next().and_then(|n| n.parse::<u32>().ok());
        let changed = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|at| at.as_secs());
        if name.contains("faketime")
            && number.is_some_and(|n| pids.contains(&n))
            && changed.is_some_and(|at| at >= since)
        {
            found.insert(entry.path().display().to_string());
        }
    }
    let segments = std::fs::read_to_string("/proc/sysvipc/shm").unwrap_or_default();
    for line in segments.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // key, id, permissions, size, the process that made it, the last
        // to use it, attached, four ids, three times: the last is when it
        // was made or last changed.
        let (Some(id), Some(maker), Some(made)) = (fields.get(1), fields.get(4), fields.get(13))
        else {
            continue;
        };
        if maker
            .parse::<u32>()
            .is_ok_and(|maker| pids.contains(&maker))
            && made.parse::<u64>().is_ok_and(|made| made >= since)
        {
            found.insert(format!("sysv:{id}"));
        }
    }
    found
}

/// Whether the segment or file that [`Database::shared_memory`] named is
/// there.
pub fn shared_memory_exists(name: &str) -> bool {
    match name.strip_prefix("sysv:") {
        None => Path::new(name).exists(),
        Some(id) => std::fs::read_to_string("/proc/sysvipc/shm")
            .unwrap_or_default()
            .lines()
            .skip(1)
            .any(|line| line.split_whitespace().nth(1) == Some(id)),
    }
}

/// The processes below `root`, with `root`.
fn with_children(root: u32) -> Vec<u32> {
    let mut parents: BTreeMap<u32, u32> = BTreeMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let stat = std::fs::read_to_string(entry.path().join("stat")).unwrap_or_default();
        let parent = stat
            .rfind(')')
            .and_then(|end| stat[end + 1..].split_whitespace().nth(1))
            .and_then(|parent| parent.parse::<u32>().ok());
        if let Some(parent) = parent {
            parents.insert(pid, parent);
        }
    }
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        next += 1;
        for (pid, of) in &parents {
            if *of == parent && !found.contains(pid) {
                found.push(*pid);
            }
        }
    }
    found
}

impl OwnServer {
    fn data(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn log_path(&self) -> PathBuf {
        self.log_file.clone()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    fn command_of(&self, programs: &Path, program: &str) -> Command {
        let program = programs.join(program);
        match &self.run_as {
            None => Command::new(program),
            Some(user) => user.command(&program),
        }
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
        // Kept from the first moment, so that a start that fails leaves no
        // server behind.
        // By the machine's clock, with a second to spare for its grain.
        self.started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |now| now.as_secs().saturating_sub(1));
        self.child = Some(command.spawn().expect("the database server starts"));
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
            let child = self.child.as_mut().expect("the server was started");
            if let Some(status) = child.try_wait().expect("the server's state is read") {
                self.child = None;
                panic!(
                    "the database server ended at start ({status}):\n{}",
                    self.log()
                );
            }
            if Instant::now() >= deadline {
                self.stop();
                panic!(
                    "the database server took no connection within 120 s:\n{}",
                    self.log()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.shift = shift;
        self.look_at_shared_memory();
    }

    /// Notes the shared memory of the server's processes that run now.
    fn look_at_shared_memory(&mut self) {
        if let Some(child) = &self.child {
            let found = shared_memory_of(&with_children(child.id()), self.started_at);
            self.shared_memory.extend(found);
        }
    }

    /// What is still there of the shared memory that the server's
    /// processes were seen with.
    fn shared_memory_left(&self) -> Vec<String> {
        self.shared_memory
            .iter()
            .filter(|name| shared_memory_exists(name))
            .cloned()
            .collect()
    }

    /// Stops the server as its "fast" shutdown does, and waits for it.
    fn stop(&mut self) {
        self.look_at_shared_memory();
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

impl OwnServer {
    /// Ends the server as a crash does: its postmaster is told to quit at
    /// once and its processes are aborted, with no checkpoint and no
    /// wait for a standby. Waits for the end.
    fn crash(&mut self) {
        self.look_at_shared_memory();
        let Some(mut child) = self.child.take() else {
            return;
        };
        let processes = with_children(child.id());
        signal(child.id(), rustix::process::Signal::QUIT);
        // A process that the test froze takes the signal when it runs
        // again, and ends at once.
        for pid in processes {
            signal(pid, rustix::process::Signal::CONT);
        }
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

    /// Runs `sql` as the administrative role on `database`, on a
    /// connection that passes no relay.
    fn admin_sql(&self, database: &str, sql: &str) -> Vec<serde_json::Value> {
        let options = self.admin_options(database);
        let sql = sql.to_owned();
        block(move || async move {
            let mut conn = PgConnection::connect_with(&options)
                .await
                .expect("the administrative role connects");
            let rows = run(&mut conn, &sql).await;
            let _ = conn.close().await;
            rows
        })
    }
}

/// Names the program that makes a base backup, where the harness would not
/// find it next to the server's.
pub fn standby_programs() -> Result<PathBuf, String> {
    let dir = server_programs()?;
    for program in ["pg_basebackup", "pg_ctl"] {
        if !dir.join(program).is_file() {
            return Err(format!(
                "`{program}` is not in {}, beside the server's programs; a standby needs \
                 `pg_basebackup` and `pg_ctl`: install the server's package in full, or name \
                 their directory with {PROGRAMS_VARIABLE}",
                dir.display()
            ));
        }
    }
    Ok(dir)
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
    /// A standby of the server of the harness's own, kept up to date
    /// by streaming replication (`Database::add_standby`).
    standby: Option<Box<OwnServer>>,
    /// The servers that a promoted standby replaced, stopped.
    former: Vec<OwnServer>,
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
            data_dir: dir.join("data"),
            log_file: dir.join("server.log"),
            port: 0,
            admin_password: random_hex(),
            role_password: random_hex(),
            run_as: run_as.cloned(),
            child: None,
            shift: Duration::ZERO,
            shared_memory: BTreeSet::new(),
            started_at: 0,
        };
        // The directory holds the superuser's password for a moment and
        // the server's key for good: its owner alone enters it.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .expect("the server's directory is closed to others");
        let password_file = dir.join("admin-password");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&password_file)
            .and_then(|mut file| file.write_all(server.admin_password.as_bytes()))
            .expect("the password is written");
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
        // The server has the password now; the file is of no more use.
        std::fs::remove_file(&password_file).expect("the password's file is removed");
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
                // The start itself left no server behind.
                Err(_) => {}
            }
        }
        let options = server.admin_options("postgres");
        let role_password = server.role_password.clone();
        block(|| async {
            let mut conn = PgConnection::connect_with(&options).await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE DATABASE {OWN_DATABASE}"
            )))
            .execute(&mut conn)
            .await
            .expect("the database is made");
            let _ = conn.close().await;
        });
        let options = server.admin_options(OWN_DATABASE);
        block(|| async {
            let mut conn = PgConnection::connect_with(&options).await.unwrap();
            // The password is of the harness's own making: hexadecimal.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE ROLE {OWN_ROLE} LOGIN PASSWORD '{role_password}';
                 CREATE SCHEMA {OWN_SCHEMA} AUTHORIZATION {OWN_ROLE};
                 ALTER ROLE {OWN_ROLE} SET search_path = {OWN_SCHEMA}"
            )))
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
            inner: Mutex::new(Inner {
                kind,
                standby: None,
                former: Vec::new(),
            }),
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

    /// Fails the test while a node's own way to the database is cut or
    /// slowed: the two kinds of fault are not in force together.
    fn no_node_is_cut_or_slowed(&self, what: &str) {
        let relays = self.relays.lock().unwrap_or_else(|e| e.into_inner());
        for relay in relays.iter() {
            let own = relay.own_mode();
            assert!(
                own == Mode::Pass,
                "{what} was not done: the relay at port {} is set to {own:?} for its node alone, \
                 and the two kinds of fault are not built to be in force together; reconnect \
                 that node first",
                relay.port()
            );
        }
    }

    /// The database as a whole, as the nodes find it.
    pub fn whole(&self) -> Whole {
        self.all.whole()
    }

    /// The database stops for every node. A server of the harness's own
    /// is stopped; with a server that somebody else runs, every relay
    /// closes its connections and refuses new ones. Fails the test while a
    /// node's own way is cut or slowed.
    pub fn stop(&self) {
        self.no_node_is_cut_or_slowed("stopping the database");
        match &mut self.inner().kind {
            Kind::Own(server) => {
                server.stop();
                self.all.stop(false);
            }
            Kind::Given(_) => self.all.stop(true),
        }
    }

    /// Undoes [`Database::stop`], and nothing else: a server of the
    /// harness's own runs again with the clock it had, and a slowdown
    /// that was set before the stop is in force again.
    pub fn start(&self) {
        if let Kind::Own(server) = &mut self.inner().kind
            && server.child.is_none()
        {
            let shift = server.shift;
            server.start(shift);
        }
        self.all.start();
    }

    /// Every piece that any node sends waits `by` on its way to the
    /// server, one piece of a connection after another. Zero ends it.
    /// Not a delay per statement: a simple query waits once, the first
    /// use of a prepared statement twice, a new connection once for each
    /// piece of its handshake ([`Database::new_connection`] measures it).
    /// Fails the test while the database is stopped or a node's own way
    /// is cut or slowed.
    pub fn slow_pieces(&self, by: Duration) {
        self.no_node_is_cut_or_slowed("slowing the database");
        assert!(
            self.all.whole() != Whole::Stopped,
            "slowing the database was not done: the database is stopped, so it would have no \
             effect; start it first"
        );
        self.all.slow(by);
    }

    /// Stops the server and serves the same data from a server process
    /// whose clock is `by` ahead. Fails the test when the server's own
    /// time does not show the shift within 2 s, for a server that the
    /// harness does not run, while the database is stopped, and while a
    /// node's own way is cut or slowed. Zero gives the machine's clock
    /// again.
    pub fn restart_shifted(&self, by: Duration) {
        self.no_node_is_cut_or_slowed("restarting the database");
        assert!(
            self.all.whole() != Whole::Stopped,
            "restarting the database was not done: the test stopped it; start it first"
        );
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
    // A standby and a failover.

    /// Makes a standby of the server of the harness's own: a base backup
    /// in a directory of its own, a second server on a port of its own
    /// that streams from the first, with its clock `shift` ahead. When
    /// the standby has caught up, the first server commits only what the
    /// standby has flushed (`synchronous_standby_names`): a write that a
    /// node saw acknowledged is on the standby.
    pub fn add_standby(&self, shift: Duration) {
        let mut inner = self.inner();
        assert!(inner.standby.is_none(), "the database has a standby");
        let Kind::Own(primary) = &inner.kind else {
            panic!(
                "a standby needs a database server of the harness's own \
                 (ClusterOptions::own_database)"
            );
        };
        let programs = standby_programs().unwrap_or_else(|why| panic!("{why}"));
        let data = primary.dir.join("standby-data");
        let made = {
            let mut command = primary.command_of(&programs, "pg_basebackup");
            command
                .env("PGPASSWORD", &primary.admin_password)
                .arg("-D")
                .arg(&data)
                .args(["-h", "127.0.0.1", "-p", &primary.port.to_string()])
                .args([
                    "-U",
                    OWN_ADMIN,
                    "-X",
                    "stream",
                    "-c",
                    "fast",
                    "--no-password",
                ])
                .output()
                .expect("pg_basebackup runs")
        };
        assert!(
            made.status.success(),
            "pg_basebackup failed:\n{}\n{}",
            String::from_utf8_lossy(&made.stdout),
            String::from_utf8_lossy(&made.stderr)
        );
        let mut standby = OwnServer {
            programs: primary.programs.clone(),
            dir: primary.dir.clone(),
            data_dir: data.clone(),
            log_file: primary.dir.join("standby.log"),
            port: crate::common::free_port(),
            admin_password: primary.admin_password.clone(),
            role_password: primary.role_password.clone(),
            run_as: primary.run_as.clone(),
            child: None,
            shift: Duration::ZERO,
            shared_memory: BTreeSet::new(),
            started_at: 0,
        };
        // The later file wins over the copied `postgresql.conf`: the port
        // of its own, and where to stream from, named `standby` for the
        // primary's list of synchronous standbys.
        let auto = format!(
            "port = {}\nprimary_conninfo = 'host=127.0.0.1 port={} user={OWN_ADMIN} \
             password={} application_name=standby sslmode=disable'\n",
            standby.port, primary.port, primary.admin_password
        );
        std::fs::write(data.join("postgresql.auto.conf"), auto)
            .expect("the standby's configuration is written");
        std::fs::write(data.join("standby.signal"), "").expect("standby.signal is written");
        standby.start(shift);
        let waited = |what: &str, wanted: &str| {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let rows = primary.admin_sql(
                    "postgres",
                    "SELECT sync_state::text AS state FROM pg_stat_replication \
                     WHERE application_name = 'standby'",
                );
                if rows.first().is_some_and(|row| row["state"] == wanted) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{what} within 60 s; the standby's log:\n{}",
                    standby.log()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        waited("the standby did not stream", "async");
        primary.admin_sql(
            "postgres",
            "ALTER SYSTEM SET synchronous_standby_names = 'standby'",
        );
        primary.admin_sql("postgres", "SELECT pg_reload_conf()::text AS done");
        waited("the standby did not become synchronous", "sync");
        inner.standby = Some(Box::new(standby));
    }

    /// Freezes the first server's process that sends the log to the
    /// standby (`SIGSTOP`), so that what the server commits from now on
    /// does not reach the standby: a write that a node then sees
    /// acknowledged was either held back by synchronous commit until the
    /// log is sent, or is lost with the server. Ended by
    /// [`Database::crash`], which lets the frozen process see the crash.
    pub fn lag_standby(&self) {
        let inner = self.inner();
        let Kind::Own(primary) = &inner.kind else {
            panic!("the database has no server of the harness's own");
        };
        let root = primary.child.as_ref().expect("the server runs").id();
        let senders: Vec<u32> = with_children(root)
            .into_iter()
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .map(|bytes| String::from_utf8_lossy(&bytes).contains("walsender"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(
            senders.len(),
            1,
            "the server has one process that sends the log to the standby: {senders:?}"
        );
        signal(senders[0], rustix::process::Signal::STOP);
    }

    /// Whether a standby has been added and not promoted.
    pub fn has_standby(&self) -> bool {
        self.inner().standby.is_some()
    }

    /// The server crashes: it is aborted at once, with no checkpoint, as
    /// a machine that fails does it. Every node's connection ends. The
    /// relays go on leading to its port, where nothing answers, until
    /// [`Database::open_relays`].
    pub fn crash(&self) {
        self.no_node_is_cut_or_slowed("crashing the database");
        match &mut self.inner().kind {
            Kind::Own(server) => {
                server.crash();
                self.all.stop(false);
            }
            Kind::Given(_) => panic!("crash needs a database server of the harness's own"),
        }
    }

    /// The standby becomes the database's server: it leaves recovery and
    /// takes writes. The server that crashed is kept, stopped, for the end
    /// of the cluster. The relays still lead to the old port.
    pub fn promote(&self) {
        let mut inner = self.inner();
        let standby = inner.standby.take().expect("the database has a standby");
        let promoted = standby
            .command("pg_ctl")
            .arg("promote")
            .arg("-D")
            .arg(standby.data())
            .args(["-w", "-t", "60"])
            .output()
            .expect("pg_ctl runs");
        assert!(
            promoted.status.success(),
            "pg_ctl promote failed:\n{}\n{}\nthe standby's log:\n{}",
            String::from_utf8_lossy(&promoted.stdout),
            String::from_utf8_lossy(&promoted.stderr),
            standby.log()
        );
        let Kind::Own(old) = std::mem::replace(&mut inner.kind, Kind::Own(standby)) else {
            unreachable!("a standby was added to a server of the harness's own");
        };
        inner.former.push(*old);
    }

    /// The relays lead to the server that runs now, and the nodes'
    /// connections are taken again.
    pub fn open_relays(&self) {
        let (_, port) = self.address();
        for relay in self.relays.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            relay.retarget(port);
        }
        self.all.start();
    }

    // -----------------------------------------------------------------
    // Reading and writing beside the nodes.

    /// Runs `sql` on the Hubs' schema as an administrative role, on a
    /// connection that passes no relay. A `SELECT`, `WITH`, `VALUES`,
    /// `TABLE` or `SHOW`, and an `INSERT`, `UPDATE` or `DELETE` with
    /// `RETURNING`, gives its rows, each as a JSON object by column name.
    /// The statements that are known to give no row give none. Any other
    /// text fails the test: one that begins with a bracket or a comment,
    /// or with a word this file does not know.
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
                    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                        "SET search_path = {OWN_SCHEMA}"
                    )))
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

    /// Gives `work` a store of its own on the Hubs' schema, on
    /// connections that pass no relay, as the Hubs' own role: for what the
    /// store's test helpers write. Only on the server that
    /// `OPENSEAT_TEST_POSTGRES` names.
    pub fn with_store(&self, work: impl AsyncFnOnce(&HubStore) + Send) {
        let settings = match &self.inner().kind {
            Kind::Given(db) => db.settings(),
            Kind::Own(_) => panic!("the store is opened on the given server only"),
        };
        block(move || async move {
            let store = PgStore::open_with(&settings, 0, Migrations::IfEmpty)
                .await
                .expect("the store opens beside the nodes");
            let store = HubStore::Postgres(store);
            work(&store).await;
            store.close().await;
        });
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

    /// How a new connection travels through a relay that delays each
    /// piece by `by`: the number of pieces the node's side sent until the
    /// connection could be used, and the time that took. The time is the
    /// pieces times `by`, and what the machine adds. The connection is
    /// made as a Hub's store makes one: by name, with TLS where the server
    /// asks for it, as the Hubs' role with its password.
    ///
    /// The relay is one of its own that no node uses, so nothing else is
    /// counted. A later test states its bound for "slow" from this number,
    /// not from a guess. Fails the test while the database as a whole is
    /// slowed or stopped.
    pub fn new_connection(&self, by: Duration) -> (u64, Duration) {
        let relay = self.relay();
        relay.set(Mode::DelayPieces(by));
        let before = relay.counts().pieces_from_node;
        let started = Instant::now();
        let limit = by * 40 + Duration::from_secs(30);
        let made = self
            .connect_through(&relay, limit)
            .unwrap_or_else(|| panic!("no connection through a slowed relay within {limit:?}"))
            .unwrap_or_else(|why| panic!("no connection through a slowed relay: {why}"));
        let took = started.elapsed();
        let pieces = relay.counts().pieces_from_node - before;
        drop(made);
        relay.set(Mode::Pass);
        self.relays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|other| !Arc::ptr_eq(other, &relay));
        (pieces, took)
    }

    /// The shared-memory segments and the files under `/dev/shm` of a
    /// server of the harness's own that are there now: files by path,
    /// System V segments as `sysv:<id>`. Empty for a server that somebody
    /// else runs.
    pub fn shared_memory(&self) -> Vec<String> {
        match &mut self.inner().kind {
            Kind::Own(server) => {
                server.look_at_shared_memory();
                server.shared_memory_left()
            }
            Kind::Given(_) => Vec::new(),
        }
    }

    /// For the end of a cluster: a server of the harness's own is stopped
    /// in order. What it left of its shared memory, which is removed here
    /// and named to the caller: a server that was stopped in order leaves
    /// none.
    pub fn close(&self) -> Vec<String> {
        let mut inner = self.inner();
        let Inner {
            kind,
            standby,
            former,
        } = &mut *inner;
        let Kind::Own(server) = kind else {
            return Vec::new();
        };
        // The standby first: it streams from the server.
        if let Some(standby) = standby.as_mut() {
            standby.stop();
        }
        server.stop();
        let mut left = server.shared_memory_left();
        if let Some(standby) = standby.as_ref() {
            left.extend(standby.shared_memory_left());
        }
        for other in former.iter_mut() {
            other.stop();
            left.extend(other.shared_memory_left());
        }
        for name in &left {
            match name.strip_prefix("sysv:") {
                None => {
                    let _ = std::fs::remove_file(name);
                }
                Some(id) => {
                    let _ = Command::new("ipcrm").args(["-m", id]).status();
                }
            }
        }
        left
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
        let mut inner = self.inner();
        if let Some(standby) = &mut inner.standby {
            standby.stop();
        }
        if let Kind::Own(server) = &mut inner.kind {
            server.stop();
        }
    }
}

/// What kind of statement `sql` is, by its first word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gives {
    /// Rows that can be read as a sub-query.
    Rows,
    /// The one value of `SHOW`.
    Shown,
    /// The rows of a `RETURNING`.
    Returned,
    Nothing,
}

/// The statements that give no row.
const NO_ROWS: [&str; 22] = [
    "alter", "analyze", "begin", "call", "comment", "commit", "create", "delete", "do", "drop",
    "grant", "insert", "lock", "notify", "reset", "revoke", "rollback", "set", "truncate",
    "update", "vacuum", "reindex",
];

/// Whether `sql` gives rows, or why this file cannot tell.
fn gives(sql: &str) -> Result<Gives, String> {
    let lowered = sql.to_ascii_lowercase();
    let mut words = lowered.split(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    let first = words.next().unwrap_or("");
    match first {
        "select" | "with" | "values" | "table" => Ok(Gives::Rows),
        "show" => Ok(Gives::Shown),
        "insert" | "update" | "delete" if words.any(|word| word == "returning") => {
            Ok(Gives::Returned)
        }
        word if NO_ROWS.contains(&word) => Ok(Gives::Nothing),
        _ => Err(format!(
            "the harness cannot tell whether this statement gives rows, and would not return \
             \"no rows\" for one that has some: begin it with its own first word, without a \
             bracket or a comment before it:\n{sql}"
        )),
    }
}

async fn try_run(
    conn: &mut PgConnection,
    sql: &str,
) -> Result<Vec<serde_json::Value>, sqlx::Error> {
    let wrapped = match gives(sql).unwrap_or_else(|why| panic!("{why}")) {
        Gives::Nothing => {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(conn)
                .await?;
            return Ok(Vec::new());
        }
        Gives::Shown => {
            let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .fetch_all(conn)
                .await?;
            return Ok(rows
                .iter()
                .map(|row| serde_json::json!({ "value": row.try_get::<String, _>(0).unwrap_or_default() }))
                .collect());
        }
        Gives::Rows => format!("SELECT row_to_json(q)::text FROM ({sql}) q"),
        Gives::Returned => {
            format!("WITH q AS ({sql}) SELECT row_to_json(q)::text FROM q")
        }
    };
    let rows = sqlx::raw_sql(sqlx::AssertSqlSafe(wrapped))
        .fetch_all(conn)
        .await?;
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

    /// Runs a query as a prepared statement that the connection keeps, as
    /// most of a Hub's statements travel: prepared at its first use on
    /// this connection, which is two pieces, and one piece afterwards.
    /// The number of rows; `None` when no answer came within `limit`.
    pub fn prepared(&mut self, sql: &str, limit: Duration) -> Option<Result<usize, String>> {
        let mut conn = self.conn.take().expect("the connection is still usable");
        let done = self.runtime.block_on(async {
            let asked = sqlx::query(sqlx::AssertSqlSafe(sql))
                .persistent(true)
                .fetch_all(&mut conn);
            match tokio::time::timeout(limit, asked).await {
                Ok(done) => Some((done.map(|rows| rows.len()), conn)),
                Err(_) => None,
            }
        });
        let (done, conn) = done?;
        self.conn = Some(conn);
        Some(done.map_err(|why| why.to_string()))
    }
}
