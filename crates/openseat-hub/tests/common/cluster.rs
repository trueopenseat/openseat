//! The harness of stage 5.2 (piece 5.2-H): several nodes on one machine.
//!
//! A [`Cluster`] is node processes started from the built `openseat-hub`
//! binary, as the tests start one Hub, with one data directory at one
//! path, one database, a relay of its own between each node and the
//! database, and, when asked for, a small balancer with a cookie. Each
//! node has a name, a port, a configuration file and a log of its own.
//!
//! What a test can do to a node: start it, stop it cleanly, kill its Hub
//! alone, "power it off" (kill the Hub and everything it started), freeze
//! and wake it (the stop and continue signals, to the Hub alone or with
//! everything it started), cut it from the database, slow its database.
//! What it can do to the database is in `cluster_db.rs`; a node in a
//! process-id namespace of its own is in `cluster_ns.rs`.
//!
//! A test includes this file alone, beside `mod common;`:
//!
//! ```ignore
//! mod common;
//! #[path = "common/cluster.rs"]
//! mod cluster;
//! ```
//!
//! **What a cluster is today.** Since piece 5.2a2 each Hub joins the
//! database as a member. A build without the feature `cluster-preview`
//! admits one member that is not ended: a second node of another name
//! waits 35 seconds and stops with `storage.database_in_use`. A build
//! with the feature admits several.
//!
//! **The runtime directory.** A Hub on the `process` backend keeps its
//! runtime files in `run` below its data directory and has no key to put
//! them elsewhere. Every Hub holds a lock on `member.lock` there for its
//! life, so two nodes that share the directory cannot run at one time:
//! the second stops at once with `node.name_taken`. A node in a
//! namespace of its own gets a directory of its own mounted there; that
//! needs root. So several nodes at one time are nodes in namespaces, and
//! a test without root starts its nodes one after another.
//! [`Node::runtime_dir`] says where a node's files are.

#![allow(dead_code)]

#[path = "balancer.rs"]
pub mod balancer;
#[path = "cluster_db.rs"]
pub mod db;
#[path = "cluster_net.rs"]
pub mod net;
#[path = "cluster_ns.rs"]
pub mod ns;

use crate::common::{
    CONTENT_DOMAIN, HUB_HOST, PYTHON, Ran, Reply, SAFEGUARDS_FOR_TESTS, TestBackend, cli_command,
    find_uv, free_port, http, hub_binary, run,
};
use balancer::{Backend, Balancer, BalancerOptions};
use db::{Database, signal};
use net::{Mode, Relay};
use ns::RunAs;
use openseat_store::testing_postgres as pg;
use rustix::process::Signal;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `1` makes a cluster test that cannot run here fail, not skip: for
/// want of the server programs, the time-shifting library, or the server
/// `OPENSEAT_TEST_POSTGRES` names. The `cluster` job of CI sets it.
pub const REQUIRE: &str = "OPENSEAT_REQUIRE_CLUSTER";

/// `1` makes a cluster test that needs root fail, not skip, when it is
/// not root. The `host` job of CI sets it for the step that runs them.
pub const REQUIRE_ROOT: &str = "OPENSEAT_REQUIRE_CLUSTER_ROOT";

/// Names the unprivileged user that the Hubs and the database server run
/// as when the test is root.
pub const USER_VARIABLE: &str = "OPENSEAT_TEST_CLUSTER_USER";

/// Names the Python that a node's configuration lists, where it is not
/// at the place the other tests use.
pub const PYTHON_VARIABLE: &str = "OPENSEAT_TEST_PYTHON";

/// What a test needs of the machine.
#[derive(Clone, Copy, Debug, Default)]
pub struct Needs {
    /// A database server that the harness runs itself.
    pub own_database: bool,
    /// The time-shifting library.
    pub shifted_clock: bool,
    /// The server `OPENSEAT_TEST_POSTGRES` names.
    pub given_database: bool,
    /// Root: a node in a namespace of its own.
    pub root: bool,
}

fn required(variable: &str) -> bool {
    std::env::var(variable).as_deref() == Ok("1")
}

/// Whether the test `test` can run here. If not, one line on the
/// terminal says why it is skipped; where the variable for it is `1`,
/// the test fails with that reason instead.
pub fn can_run(test: &str, needs: Needs) -> bool {
    let missing = |why: String, variable: &str| -> bool {
        assert!(
            !required(variable),
            "{test}: {why}, and {variable}=1 requires this test"
        );
        let _ = writeln!(std::io::stderr(), "skipped: {test}: {why}");
        false
    };
    if needs.root {
        if let Some(why) = ns::unavailable() {
            return missing(why, REQUIRE_ROOT);
        }
        if let Err(why) = run_as() {
            return missing(why, REQUIRE_ROOT);
        }
    } else if ns::is_root() {
        // Never required: the step that runs the tests as root names the
        // tests that need root.
        let _ = writeln!(
            std::io::stderr(),
            "skipped: {test}: it runs as an unprivileged user, as the other tests of the Hub do"
        );
        return false;
    }
    if needs.own_database || needs.shifted_clock {
        if pg::skipped() && !required(REQUIRE) {
            let _ = writeln!(
                std::io::stderr(),
                "skipped: {test}: {}=1 skips the tests on PostgreSQL",
                pg::SKIP
            );
            return false;
        }
        if let Err(why) = db::server_programs() {
            return missing(why, REQUIRE);
        }
    }
    if needs.shifted_clock
        && let Err(why) = db::shift_library()
    {
        return missing(why, REQUIRE);
    }
    if needs.given_database && pg::server().is_none() {
        return missing(
            format!("{} names no Postgres server", pg::VARIABLE),
            REQUIRE,
        );
    }
    true
}

/// The user of [`USER_VARIABLE`] when the test is root; `None` when it
/// is not root.
fn run_as() -> Result<Option<RunAs>, String> {
    if !ns::is_root() {
        return Ok(None);
    }
    let name = std::env::var(USER_VARIABLE).map_err(|_| {
        format!(
            "the test is root, and {USER_VARIABLE} names no unprivileged user for the Hubs and \
             the database server to run as"
        )
    })?;
    RunAs::named(&name).map(Some)
}

// ---------------------------------------------------------------------
// Processes, as `/proc` shows them.

/// One process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub group: u32,
    /// `R` running, `S` sleeping, `T` stopped by a signal, `Z` ended and
    /// not yet collected.
    pub state: char,
    /// When it started, in clock ticks since boot: with `pid`, which
    /// process it is.
    pub started: u64,
}

impl Process {
    /// The process `pid`, if there is one.
    pub fn read(pid: u32) -> Option<Process> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name may hold spaces and brackets; the fields follow its
        // last closing bracket.
        let rest = &stat[stat.rfind(')')? + 1..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        Some(Process {
            pid,
            state: fields.first()?.chars().next()?,
            parent: fields.get(1)?.parse().ok()?,
            group: fields.get(2)?.parse().ok()?,
            started: fields.get(19)?.parse().ok()?,
        })
    }

    /// Every process the test can see.
    pub fn all() -> Vec<Process> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_string_lossy().parse::<u32>().ok())
            .filter_map(Process::read)
            .collect()
    }

    /// The processes below `root`: its children, theirs, and so on.
    pub fn below(root: u32) -> Vec<Process> {
        let all = Process::all();
        let mut found: Vec<Process> = Vec::new();
        let mut parents = vec![root];
        while let Some(parent) = parents.pop() {
            for process in all.iter().filter(|p| p.parent == parent) {
                if !found.iter().any(|f| f.pid == process.pid) {
                    found.push(*process);
                    parents.push(process.pid);
                }
            }
        }
        found
    }

    /// This same process now, if it still exists and has not ended.
    pub fn now(&self) -> Option<Process> {
        Process::read(self.pid).filter(|p| p.started == self.started && p.state != 'Z')
    }
}

/// Waits up to `limit` for `done`, looking every 20 ms. `/proc` tells
/// nobody when a process changes, so this looks.
fn until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---------------------------------------------------------------------
// Options.

/// Which nodes [`Cluster::start`] starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StartNodes {
    /// Every node, one after another, each when the one before answers.
    #[default]
    All,
    /// The first node only.
    First,
    /// None: the test starts them.
    None,
}

/// Where a node keeps its runtime files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RuntimeDir {
    /// A directory of its own, where the harness can give one: see the
    /// head of this file.
    #[default]
    Own,
    /// The runtime directory of the node with this index, as a second
    /// Hub on the same host has it.
    Of(usize),
}

/// What is special about one node.
#[derive(Clone, Copy, Debug, Default)]
pub struct NodeOptions {
    /// The node's Hub is process 1 of a process-id namespace of its own.
    /// Needs root: [`Cluster::start`] fails with that reason elsewhere.
    pub pid_namespace: bool,
    pub runtime_dir: RuntimeDir,
}

#[derive(Clone, Debug)]
pub struct ClusterOptions {
    pub nodes: usize,
    /// The backend the nodes run content on. Only `process` so far.
    pub backend: TestBackend,
    /// A balancer in front of the nodes.
    pub balancer: bool,
    pub start: StartNodes,
    /// The database is a server that the harness runs itself, which a
    /// test can stop, start and restart with a shifted clock. Otherwise
    /// it is the server `OPENSEAT_TEST_POSTGRES` names.
    pub own_database: bool,
    /// The options of the nodes that have any, by index.
    pub node_options: BTreeMap<usize, NodeOptions>,
}

impl Default for ClusterOptions {
    fn default() -> Self {
        ClusterOptions {
            nodes: 3,
            backend: TestBackend::Process,
            balancer: false,
            start: StartNodes::All,
            own_database: false,
            node_options: BTreeMap::new(),
        }
    }
}

/// What [`Node::freeze`] stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freeze {
    /// The Hub's process alone. What it started goes on.
    HubOnly,
    /// The Hub and every process it started.
    WithUnits,
}

// ---------------------------------------------------------------------
// The cluster.

/// Whether a node's configuration has a `[node]` table with its name:
/// since piece 5.2a2, which brought the table.
const WRITES_NODE_TABLE: bool = true;

/// One cluster at a time in a test program: the tests are timed against
/// leases and heartbeats, and a server of the harness's own is restarted.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Shared {
    dir: PathBuf,
    database: Database,
    run_as: Option<RunAs>,
}

impl Shared {
    fn data_dir(&self) -> PathBuf {
        self.dir.join("data")
    }
}

pub struct Cluster {
    nodes: Vec<Node>,
    balancer: Option<Balancer>,
    shared: Arc<Shared>,
    dir: tempfile::TempDir,
    _one: MutexGuard<'static, ()>,
}

impl Cluster {
    /// Makes the cluster and starts the nodes that `options.start` names.
    /// Fails the test where the machine lacks what the options need; a
    /// test asks [`can_run`] first.
    pub fn start(options: ClusterOptions) -> Cluster {
        assert!(options.nodes >= 1, "a cluster has a node");
        assert!(
            options.backend == TestBackend::Process,
            "the nodes of the harness run on the `process` backend only so far; the lines of \
             the plan that need the systemd backend bring it"
        );
        let one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let run_as = run_as().unwrap_or_else(|why| panic!("{why}"));
        for (index, node) in &options.node_options {
            assert!(*index < options.nodes, "there is no node {index}");
            if node.pid_namespace
                && let Some(why) = ns::unavailable()
            {
                panic!("node {index}: {why}");
            }
            if let RuntimeDir::Of(other) = node.runtime_dir {
                assert!(other < options.nodes, "there is no node {other}");
            }
        }
        // A short path: instance sockets live below it, and a socket's
        // path has little room.
        let dir = tempfile::Builder::new()
            .prefix("osn")
            .tempdir_in("/tmp")
            .expect("the cluster's directory is made");
        let root = dir.path();
        // The nodes' users pass through; what is below has its own modes.
        std::fs::set_permissions(root, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("the cluster's directory opens");
        for name in ["data", "data/run", "keys", "cli"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let database = if options.own_database {
            let at = root.join("pg");
            std::fs::create_dir(&at).unwrap();
            Database::own(&at, run_as.as_ref())
        } else {
            Database::given()
        }
        .unwrap_or_else(|missing| panic!("the cluster has no database: {}", missing.0));
        let shared = Arc::new(Shared {
            dir: root.to_owned(),
            database,
            run_as,
        });
        let python = python();
        let mut nodes = Vec::new();
        for index in 0..options.nodes {
            let node_options = options
                .node_options
                .get(&index)
                .copied()
                .unwrap_or_default();
            // Where the node's runtime files really are: a directory of
            // its own for a node in a namespace, another node's when
            // asked, else the one place the Hub has for them.
            let own = |index: usize| {
                let of = options
                    .node_options
                    .get(&index)
                    .copied()
                    .unwrap_or_default();
                if of.pid_namespace && of.runtime_dir == RuntimeDir::Own {
                    root.join(format!("n{index}")).join("run")
                } else {
                    root.join("data/run")
                }
            };
            let run_dir = match node_options.runtime_dir {
                RuntimeDir::Own => own(index),
                RuntimeDir::Of(other) => own(other),
            };
            nodes.push(Node::prepare(
                index,
                node_options,
                run_dir,
                &shared,
                &python,
            ));
        }
        if let Some(user) = &shared.run_as {
            for name in ["data", "keys"] {
                user.own(&root.join(name));
            }
            for node in &nodes {
                user.own(&node.dir);
            }
        }
        let balancer = options.balancer.then(|| {
            Balancer::start(
                nodes
                    .iter()
                    .map(|node| Backend {
                        name: node.name.clone(),
                        port: node.port,
                    })
                    .collect(),
                BalancerOptions::default(),
            )
        });
        let cluster = Cluster {
            nodes,
            balancer,
            shared,
            dir,
            _one: one,
        };
        match options.start {
            StartNodes::All => cluster.nodes.iter().for_each(Node::start),
            StartNodes::First => cluster.nodes[0].start(),
            StartNodes::None => {}
        }
        cluster
    }

    pub fn node(&self, index: usize) -> &Node {
        &self.nodes[index]
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn database(&self) -> &Database {
        &self.shared.database
    }

    /// The balancer. Fails the test for a cluster without one.
    pub fn balancer(&self) -> &Balancer {
        self.balancer
            .as_ref()
            .expect("the cluster was started with `balancer: true`")
    }

    /// The cluster's directory: the test's own files go here too.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// The one data directory of every node.
    pub fn data_dir(&self) -> PathBuf {
        self.shared.data_dir()
    }

    /// Runs the real CLI. `profile` is its configuration directory: one
    /// per user of the test, the same whichever node it talks to.
    pub fn cli(
        &self,
        profile: &str,
        cwd: Option<&Path>,
        args: &[&str],
        stdin: Option<&str>,
    ) -> Ran {
        let mut command = cli_command(&self.dir.path().join("cli").join(profile), args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        run(command, stdin)
    }

    /// Signs a user in with the CLI at the address `server`: a node's
    /// [`Node::url`] or the balancer's. With `new_password`, the account
    /// has a one-time password that is replaced on the way.
    pub fn login(
        &self,
        server: &str,
        profile: &str,
        user: &str,
        password: &str,
        new_password: Option<&str>,
        admin: bool,
    ) -> Ran {
        let mut args = vec![
            "login",
            "--server",
            server,
            "--username",
            user,
            "--password-stdin",
        ];
        if admin {
            args.push("--admin");
        }
        let stdin = match new_password {
            Some(new) => format!("{password}\n{new}\n"),
            None => format!("{password}\n"),
        };
        self.cli(profile, None, &args, Some(&stdin))
    }

    /// The token the CLI stored for a profile.
    pub fn token(&self, profile: &str) -> String {
        let path = self
            .dir
            .path()
            .join("cli")
            .join(profile)
            .join("config.toml");
        let text = std::fs::read_to_string(&path).expect("the profile exists");
        text.lines()
            .find_map(|line| line.trim().strip_prefix("token = "))
            .map(|value| value.trim_matches('"').to_owned())
            .expect("the profile has a token")
    }

    /// Makes the first administrator through the node `index`, which
    /// must not run yet, starts the node and signs the administrator in
    /// with the CLI as the profile `admin`. The administrator's token.
    pub fn first_admin(&self, index: usize) -> String {
        let node = self.node(index);
        let otp = node.operator(&["init-admin"]).ok().stdout.trim().to_owned();
        node.start();
        self.login(
            &node.url(),
            "admin",
            "admin",
            &otp,
            Some(crate::common::ADMIN_PASSWORD),
            true,
        )
        .ok();
        self.token("admin")
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for node in &self.nodes {
                let log = node.log();
                let lines: Vec<&str> = log.lines().collect();
                eprintln!(
                    "--- the end of the log of node {} ---\n{}",
                    node.name,
                    lines[lines.len().saturating_sub(40)..].join("\n")
                );
            }
        }
        for node in &self.nodes {
            node.end();
        }
        // What a node started outlives its Hub by design. Theirs are the
        // processes whose command line names this directory.
        let pattern = format!("{}/", self.dir.path().display());
        let _ = Command::new("pkill").args(["-9", "-f", &pattern]).status();
        // The database's own process goes when `shared` goes; the nodes
        // hold it too, and go first.
        self.nodes.clear();
        // Environments and bundles are read-only; open them so that the
        // directory can be removed.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.dir.path())
            .status();
    }
}

/// The Python a node's configuration lists, and its version.
fn python() -> (PathBuf, String) {
    let path = std::env::var_os(PYTHON_VARIABLE)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(PYTHON));
    let output = Command::new(&path)
        .args(["-c", "import platform; print(platform.python_version())"])
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "the Python {} does not run ({e}); name one with {PYTHON_VARIABLE}",
                path.display()
            )
        });
    (
        path,
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
    )
}

// ---------------------------------------------------------------------
// A node.

struct Running {
    /// The process the test started: the Hub, or for a node in a
    /// namespace the program that made the namespace and waits for it.
    child: Child,
    /// The Hub, by the number the test sees.
    hub: u32,
}

#[derive(Default)]
struct NodeState {
    running: Option<Running>,
    /// What Hubs of this node that are gone had started, as far as it
    /// still ran when they went.
    left: Vec<Process>,
    /// What [`Node::freeze`] stopped, for [`Node::wake`].
    frozen: Vec<Process>,
}

pub struct Node {
    index: usize,
    name: String,
    port: u16,
    dir: PathBuf,
    /// Where the node's runtime files really are.
    run_dir: PathBuf,
    options: NodeOptions,
    relay: Arc<Relay>,
    shared: Arc<Shared>,
    state: Mutex<NodeState>,
}

/// A client of one node's API.
pub struct NodeClient {
    port: u16,
    host: String,
}

impl NodeClient {
    /// A request to the Hub host, with a bearer token if given.
    pub fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        json: Option<&str>,
    ) -> Reply {
        let bearer = token.map(|t| format!("Bearer {t}"));
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer));
        }
        if json.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(
            self.port,
            method,
            &self.host,
            path,
            &headers,
            json.map(str::as_bytes),
        )
    }

    pub fn get(&self, path: &str, token: Option<&str>) -> Reply {
        self.request("GET", path, token, None)
    }

    /// The status of a `GET`, or `None` when the node gave no answer
    /// within `limit`: it does not listen, or it does not answer.
    pub fn status_within(&self, path: &str, limit: Duration) -> Option<u16> {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        let mut stream = TcpStream::connect_timeout(&address, limit).ok()?;
        stream.set_read_timeout(Some(limit)).ok()?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            self.host
        );
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = Vec::new();
        let mut buffer = [0u8; 1024];
        while !answer.contains(&b'\n') {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => answer.extend_from_slice(&buffer[..n]),
            }
        }
        String::from_utf8_lossy(&answer)
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }
}

impl Node {
    /// Writes the node's configuration. Nothing runs yet.
    fn prepare(
        index: usize,
        options: NodeOptions,
        run_dir: PathBuf,
        shared: &Arc<Shared>,
        python: &(PathBuf, String),
    ) -> Node {
        let name = format!("n{index}");
        let dir = shared.dir.join(&name);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let port = free_port();
        let relay = shared.database.relay();
        let root = shared.dir.display();
        let node_table = if WRITES_NODE_TABLE {
            format!("[node]\nname = \"{name}\"\n\n")
        } else {
            String::new()
        };
        let config = format!(
            "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
             allow_insecure_cookies = true\n\n\
             {node_table}\
             {SAFEGUARDS_FOR_TESTS}\
             [content]\nmode = \"subdomain\"\ndomain = \"{CONTENT_DOMAIN}\"\n\n\
             [tools]\nuv = \"{}\"\n\n\
             [[interpreters.python]]\nversion = \"{}\"\npath = \"{}\"\n\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\
             {}",
            find_uv().display(),
            python.1,
            python.0.display(),
            shared
                .database
                .table_at(&dir.join("pg-password"), relay.port()),
        );
        std::fs::write(dir.join("hub.toml"), config).unwrap();
        Node {
            index,
            name,
            port,
            dir,
            run_dir,
            options,
            relay,
            shared: Arc::clone(shared),
            state: Mutex::new(NodeState::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, NodeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The node's own address, past the balancer.
    pub fn url(&self) -> String {
        format!("http://{}", self.hub_host())
    }

    pub fn hub_host(&self) -> String {
        format!("{HUB_HOST}:{}", self.port)
    }

    pub fn space_host(&self, space: &str) -> String {
        format!("{space}.{CONTENT_DOMAIN}:{}", self.port)
    }

    pub fn api(&self) -> NodeClient {
        NodeClient {
            port: self.port,
            host: self.hub_host(),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("hub.toml")
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join("hub.log")
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    /// Whether the node has a runtime directory that no other node uses
    /// unless that node asked for it: today only a node in a namespace of
    /// its own that did not ask for another node's.
    pub fn has_own_runtime_dir(&self) -> bool {
        self.options.pid_namespace && self.options.runtime_dir == RuntimeDir::Own
    }

    /// Where the node's runtime files are, as the test sees them. The
    /// node itself may know the place under another path.
    pub fn runtime_dir(&self) -> PathBuf {
        self.run_dir.clone()
    }

    /// The relay between this node and the database.
    pub fn relay(&self) -> &Relay {
        &self.relay
    }

    /// Runs an operator command of the Hub binary with this node's
    /// configuration.
    pub fn operator(&self, args: &[&str]) -> Ran {
        let mut command = self.as_user(&hub_binary());
        command.args(args).arg("--config").arg(self.config_path());
        run(command, None)
    }

    fn as_user(&self, program: &Path) -> Command {
        match &self.shared.run_as {
            Some(user) => user.command(program),
            None => Command::new(program),
        }
    }

    // -----------------------------------------------------------------
    // Starting and stopping.

    /// Starts `openseat-hub serve` and returns at once: for a start that
    /// waits, or is refused.
    pub fn launch(&self) {
        let mut state = self.state();
        assert!(state.running.is_none(), "node {} runs already", self.name);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .expect("the node's log opens");
        let mut command = if self.options.pid_namespace {
            let user = self
                .shared
                .run_as
                .as_ref()
                .expect("a node in a namespace runs as the user the test names");
            // The node's own directory, or the other node's, is put over
            // the place where the Hub keeps its runtime files.
            let place = self.shared.data_dir().join("run");
            let over = (self.run_dir != place).then_some((self.run_dir.as_path(), place.as_path()));
            ns::command(&hub_binary(), &self.config_path(), user, over)
        } else {
            let mut command = self.as_user(&hub_binary());
            command.arg("serve").arg("--config").arg(self.config_path());
            command
        };
        let mut child = command
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("the log is shared"))
            .stderr(log)
            .spawn()
            .expect("the node starts");
        let hub = if self.options.pid_namespace {
            // A Hub that refused to start may have ended already: the
            // node is then known by the process that made its namespace.
            let outer = child.id();
            ns::hub_under(outer, &hub_binary(), Duration::from_secs(30), || {
                matches!(child.try_wait(), Ok(Some(_)))
            })
            .unwrap_or(outer)
        } else {
            child.id()
        };
        state.running = Some(Running { child, hub });
    }

    /// Starts the node and waits until it answers. A Hub whose earlier
    /// process was killed waits for that process's lease to run out
    /// first, up to 30 s.
    pub fn start(&self) {
        self.launch();
        let limit = Duration::from_secs(120);
        let deadline = Instant::now() + limit;
        let api = self.api();
        loop {
            if api.status_within("/api/v1/meta", Duration::from_secs(5)) == Some(200) {
                return;
            }
            if let Some(status) = self.ended_within(Duration::ZERO) {
                panic!(
                    "node {} ended at start ({status}):\n{}",
                    self.name,
                    self.log()
                );
            }
            assert!(
                Instant::now() < deadline,
                "node {} did not answer within {} s:\n{}",
                self.name,
                limit.as_secs(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits up to `within` for the node's Hub to end by itself, and
    /// gives how it ended; `None` while it runs.
    pub fn ended_within(&self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            let mut state = self.state();
            let running = state.running.as_mut()?;
            if let Some(status) = running.child.try_wait().expect("the node's state is read") {
                state.running = None;
                return Some(status);
            }
            drop(state);
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether the node's Hub runs.
    pub fn runs(&self) -> bool {
        self.ended_within(Duration::ZERO).is_none() && self.state().running.is_some()
    }

    /// The number of the node's Hub as the test sees it.
    pub fn pid(&self) -> Option<u32> {
        self.state().running.as_ref().map(|running| running.hub)
    }

    /// Every process that this node's Hubs started and that has not
    /// ended: the processes below the Hub that runs, and what earlier
    /// Hubs of the node left.
    pub fn processes(&self) -> Vec<Process> {
        let state = self.state();
        Self::started(&state)
    }

    fn started(state: &NodeState) -> Vec<Process> {
        let mut found: BTreeSet<Process> = state.left.iter().filter_map(Process::now).collect();
        if let Some(running) = &state.running {
            found.extend(
                Process::below(running.hub)
                    .into_iter()
                    .filter(|p| p.state != 'Z'),
            );
        }
        found.into_iter().collect()
    }

    /// Asks the Hub to stop with `SIGTERM` and waits for it. What it
    /// started goes on, as after a stop of the Hub's service.
    pub fn stop_clean(&self) {
        let mut state = self.state();
        state.left = Self::started(&state);
        let Some(mut running) = state.running.take() else {
            return;
        };
        signal(running.hub, Signal::TERM);
        let deadline = Instant::now() + Duration::from_secs(60);
        while running
            .child
            .try_wait()
            .expect("the node's state is read")
            .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "node {} did not stop on SIGTERM within 60 s:\n{}",
                self.name,
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Ends the Hub's process alone with `SIGKILL`: nothing is flushed,
    /// nothing is told, and what it started goes on. The Hub of a node in
    /// a namespace of its own is the first process there, so everything
    /// in the namespace ends with it.
    pub fn kill_hub(&self) {
        let mut state = self.state();
        state.left = Self::started(&state);
        if let Some(mut running) = state.running.take() {
            signal(running.hub, Signal::KILL);
            let _ = running.child.wait();
        }
    }

    /// "Powers the node off": ends the Hub and everything this node's
    /// Hubs started with `SIGKILL`, and waits until none of it is left.
    pub fn power_off(&self) {
        let mut state = self.state();
        // The Hub first, so that it starts nothing more.
        let targets = Self::started(&state);
        if let Some(mut running) = state.running.take() {
            signal(running.hub, Signal::KILL);
            let _ = running.child.wait();
        }
        // Once more: what it started between the look and its end.
        let mut targets: BTreeSet<Process> = targets.into_iter().collect();
        targets.extend(Self::started(&state));
        let targets: Vec<Process> = targets.into_iter().collect();
        signal_all(&targets, Signal::KILL);
        let gone = until(Duration::from_secs(30), || {
            targets.iter().all(|p| p.now().is_none())
        });
        assert!(
            gone,
            "node {}: after a power-off these processes are left: {:?}",
            self.name,
            targets.iter().filter_map(Process::now).collect::<Vec<_>>()
        );
        state.left.clear();
        state.frozen.clear();
    }

    /// Stops the node cleanly if it runs, and starts it.
    pub fn restart(&self) {
        self.stop_clean();
        self.start();
    }

    /// For the end of a test: everything of the node goes, and nothing
    /// fails.
    fn end(&self) {
        let mut state = self.state();
        let targets = Self::started(&state);
        signal_all(&state.frozen, Signal::CONT);
        if let Some(mut running) = state.running.take() {
            signal(running.hub, Signal::KILL);
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
        signal_all(&targets, Signal::KILL);
    }

    // -----------------------------------------------------------------
    // Freezing.

    /// Freezes the node with the stop signal: its Hub alone, or the Hub
    /// and every process it started. Returns when each of them is
    /// stopped. The machine's clocks go on.
    pub fn freeze(&self, what: Freeze) {
        let mut state = self.state();
        assert!(
            state.frozen.is_empty(),
            "node {} is frozen already",
            self.name
        );
        let hub = state
            .running
            .as_ref()
            .map(|running| running.hub)
            .unwrap_or_else(|| panic!("node {} does not run", self.name));
        // The Hub first, so that it starts nothing more.
        signal(hub, Signal::STOP);
        let mut targets = vec![Process::read(hub).expect("the Hub's process exists")];
        if what == Freeze::WithUnits {
            let units = Self::started(&state);
            signal_all(&units, Signal::STOP);
            targets.extend(units);
        }
        let stopped = until(Duration::from_secs(30), || {
            targets
                .iter()
                .all(|p| p.now().is_none_or(|now| now.state == 'T'))
        });
        assert!(stopped, "node {}: not every process stopped", self.name);
        state.frozen = targets;
    }

    /// Wakes a frozen node with the continue signal. Returns when no
    /// process of it is stopped any more.
    pub fn wake(&self) {
        let mut state = self.state();
        let targets = std::mem::take(&mut state.frozen);
        assert!(!targets.is_empty(), "node {} is not frozen", self.name);
        signal_all(&targets, Signal::CONT);
        let woken = until(Duration::from_secs(30), || {
            targets
                .iter()
                .all(|p| p.now().is_none_or(|now| now.state != 'T'))
        });
        assert!(woken, "node {}: not every process woke", self.name);
    }

    // -----------------------------------------------------------------
    // The node's way to the database.

    /// Cuts the node from the database, as a network that drops packets
    /// does: nothing passes, nothing is closed.
    pub fn cut_database(&self) {
        self.relay.set(Mode::Hold);
    }

    /// Every piece the node sends to the database waits `by`.
    pub fn slow_database(&self, by: Duration) {
        self.relay.set(Mode::Delay(by));
    }

    /// The node reaches the database again, at once.
    pub fn reconnect_database(&self) {
        self.relay.set(Mode::Pass);
    }
}

/// Sends `signal` to every process of `targets`: first to each process
/// group among them, so that no member of a group starts another process
/// in between, then to each process. A process's group is its own or one
/// that a process the Hub started leads; never the test's.
fn signal_all(targets: &[Process], signal_to_send: Signal) {
    let own_group = Process::read(std::process::id()).map(|p| p.group);
    let pids: BTreeSet<u32> = targets.iter().map(|p| p.pid).collect();
    let groups: BTreeSet<u32> = targets
        .iter()
        .filter_map(Process::now)
        .map(|p| p.group)
        // A group that one of the targets leads.
        .filter(|group| pids.contains(group) && Some(*group) != own_group)
        .collect();
    for group in groups {
        if let Some(group) = i32::try_from(group)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, signal_to_send);
        }
    }
    for process in targets {
        if process.now().is_some() {
            signal(process.pid, signal_to_send);
        }
    }
}
