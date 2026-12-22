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
//! database as a member. Every build admits several members
//! (the rule "alone" of C90 is gone); the feature `test-hooks` adds the
//! hooks of the tests.
//!
//! **The runtime directory.** A Hub on the `process` backend keeps its
//! runtime files in `run` below its data directory, and the nodes of a
//! cluster share that directory ([`RuntimeDir::Shared`], the default).
//! Every Hub holds a lock on `member.lock` for its life (piece 5.2a2),
//! so two nodes that share the lock's directory cannot run at one time:
//! the second stops at once with `node.name_taken`. A node is given a
//! directory of its own with [`RuntimeDir::Own`]: outside a namespace by
//! the key `node.runtime_dir` (C116(3)), which moves the lock and nothing
//! else; in a namespace of its own by a directory mounted over the one
//! place, which hides the other nodes' runtime files too.
//! Several nodes at one time each have a directory of their own; that
//! needs no root. Only a node in a namespace does.
//! [`Node::runtime_dir`] says where a node's lock is.
//!
//! **A node's processes.** Each Hub is started as the leader of a session
//! of its own (`setsid`). Everything it starts is in that session, and
//! stays in it when its parent ends or the Hub itself does: the `process`
//! backend gives an instance a process group of its own, not a session.
//! So a node's processes are the processes in the sessions of its Hubs,
//! for as long as they live, with what is below the Hub that runs and
//! with every process an earlier look found. [`Node::processes`] lists
//! them; [`Node::power_off`] ends them, looks again and fails the test if
//! one is left; the end of a cluster does the same. What the books cannot
//! follow: a process that makes a session of its own before any look saw
//! it. The end of a cluster looks for such a process by the cluster's
//! directory in its command line and fails the test for one it finds.
//!
//! **A test that cannot run.** [`can_run`] says whether a test has what
//! it needs. With `OPENSEAT_REQUIRE_CLUSTER=1` a test for an unprivileged
//! user that cannot run fails, whatever it lacks: also when the test
//! program runs as root. The one test that needs root is required by
//! `OPENSEAT_REQUIRE_CLUSTER_ROOT=1` instead: without that variable it
//! is skipped where it cannot run, as in the `cluster` job of CI.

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
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `1` makes a cluster test that cannot run here fail, not skip: for
/// want of the server programs, the time-shifting library, or the server
/// `OPENSEAT_TEST_POSTGRES` names, and because the test program is root
/// where the test is one for an unprivileged user. The `cluster` job of
/// CI sets it.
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
    /// A standby of the harness's own server: `pg_basebackup` and
    /// `pg_ctl` beside the server's programs.
    pub standby: bool,
    /// The server `OPENSEAT_TEST_POSTGRES` names.
    pub given_database: bool,
    /// Root: a node in a namespace of its own.
    pub root: bool,
}

fn required(variable: &str) -> bool {
    std::env::var(variable).as_deref() == Ok("1")
}

/// What [`verdict`] decides from: the machine and the variables. Each
/// `Option<String>` is `None` where the thing is there, else why it is
/// missing.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// The test program is root.
    pub root: bool,
    /// [`REQUIRE`] is `1`.
    pub require: bool,
    /// [`REQUIRE_ROOT`] is `1`.
    pub require_root: bool,
    /// `OPENSEAT_SKIP_POSTGRES` is `1`.
    pub postgres_skipped: bool,
    /// A node in a namespace of its own.
    pub namespace: Option<String>,
    /// The unprivileged user for a test that is root.
    pub user: Option<String>,
    /// The server programs.
    pub programs: Option<String>,
    /// The time-shifting library.
    pub library: Option<String>,
    /// `pg_basebackup` and `pg_ctl`.
    pub standby_programs: Option<String>,
    /// The server `OPENSEAT_TEST_POSTGRES` names.
    pub given: Option<String>,
}

impl Facts {
    /// The facts of this machine and this run.
    pub fn here() -> Facts {
        Facts {
            root: ns::is_root(),
            require: required(REQUIRE),
            require_root: required(REQUIRE_ROOT),
            postgres_skipped: pg::skipped(),
            namespace: ns::unavailable(),
            user: run_as().err(),
            programs: db::server_programs().err(),
            library: db::shift_library().err(),
            standby_programs: db::standby_programs().err(),
            given: pg::server()
                .is_none()
                .then(|| format!("{} names no Postgres server", pg::VARIABLE)),
        }
    }
}

/// What becomes of a test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Run,
    /// It passes without running, with this line on the terminal.
    Skip(String),
    /// It fails with this reason: it cannot run, and is required.
    Fail(String),
}

/// What becomes of a test with these needs on a machine with these facts.
/// A test that cannot run is skipped, or fails where the variable for it
/// is `1`; never the first where the second is asked for.
pub fn verdict(needs: Needs, facts: &Facts) -> Verdict {
    let missing = |why: &str, required: bool, variable: &str| {
        if required {
            Verdict::Fail(format!("{why}, and {variable}=1 requires this test"))
        } else {
            Verdict::Skip(why.to_owned())
        }
    };
    if needs.root {
        if let Some(why) = facts.namespace.as_ref().or(facts.user.as_ref()) {
            return missing(why, facts.require_root, REQUIRE_ROOT);
        }
    } else if facts.root {
        return missing(
            "the test program is root, and this test runs as an unprivileged user, as the \
             other tests of the Hub do",
            facts.require,
            REQUIRE,
        );
    }
    if needs.own_database || needs.shifted_clock {
        if facts.postgres_skipped && !facts.require {
            return Verdict::Skip(format!("{}=1 skips the tests on PostgreSQL", pg::SKIP));
        }
        if let Some(why) = &facts.programs {
            return missing(why, facts.require, REQUIRE);
        }
    }
    if needs.standby
        && let Some(why) = &facts.standby_programs
    {
        return missing(why, facts.require, REQUIRE);
    }
    if needs.shifted_clock
        && let Some(why) = &facts.library
    {
        return missing(why, facts.require, REQUIRE);
    }
    if needs.given_database
        && let Some(why) = &facts.given
    {
        return missing(why, facts.require, REQUIRE);
    }
    Verdict::Run
}

/// Whether the test `test` can run here. If not, one line on the
/// terminal says why it is skipped; where the variable for it is `1`,
/// the test fails with that reason instead.
pub fn can_run(test: &str, needs: Needs) -> bool {
    // The nodes of the harness are started with the knob that lets a node
    // run without a deadline, which only a build with the test hooks
    // reads (a release does not). The tests of a node in a namespace, which
    // the `host` job runs in a build without them, do not rely on it.
    if !cfg!(feature = "test-hooks") && !needs.root {
        let _ = writeln!(
            std::io::stderr(),
            "skipped: {test}: this build has no test hooks; a build with the feature \
             `test-hooks` runs it"
        );
        return false;
    }
    match verdict(needs, &Facts::here()) {
        Verdict::Run => true,
        Verdict::Skip(why) => {
            let _ = writeln!(std::io::stderr(), "skipped: {test}: {why}");
            false
        }
        Verdict::Fail(why) => panic!("{test}: {why}"),
    }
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
    /// The session it is in. A node's Hub leads a session of its own, and
    /// what it starts stays in that session.
    pub session: u32,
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
            session: fields.get(3)?.parse().ok()?,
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

    /// Sends `signal_to_send` to this process if it is still the same
    /// one: a number that another process has taken since is left alone.
    pub fn signal(&self, signal_to_send: Signal) {
        if self.now().is_some() {
            signal(self.pid, signal_to_send);
        }
    }

    /// Which process this is, whatever state it is in.
    fn identity(&self) -> (u32, u64) {
        (self.pid, self.started)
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
    /// The one place a Hub has for them, `run` below the data directory,
    /// which every node of the cluster that asks for nothing else shares.
    #[default]
    Shared,
    /// A directory of the node's own. Outside a namespace the node's
    /// configuration names it with `node.runtime_dir` (C116(3)): the
    /// lock is there, the other runtime files stay in the one place. In
    /// a process-id namespace of its own the harness mounts it over the
    /// Hub's one place.
    Own,
    /// The runtime directory of the node with this index, as a second
    /// Hub on the same host has it. A node outside a namespace cannot
    /// have the directory of a node in one, which is mounted there.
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
    /// A balancer in front of the nodes. The nodes then count the
    /// balancer's forwarded headers: this machine is in their
    /// `server.trusted_proxies`.
    pub balancer: bool,
    /// With `balancer`: the balancer behaves as an AWS Application Load
    /// Balancer does (see [`balancer::Mode::Alb`]).
    pub alb: bool,
    /// The nodes trust this machine as a proxy (`server.trusted_proxies`)
    /// although the harness runs no balancer: a balancer of the test's own,
    /// such as Traefik, stands in front of them. `balancer` implies it.
    pub behind_proxy: bool,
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
            alb: false,
            behind_proxy: false,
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

thread_local! {
    /// Whether this thread holds a cluster: a second one would wait for
    /// the first for ever.
    static HOLDS_A_CLUSTER: Cell<bool> = const { Cell::new(false) };
}

/// Where each node's runtime files really are, or why the options cannot
/// be met.
pub fn runtime_places(options: &ClusterOptions, root: &Path) -> Result<Vec<PathBuf>, String> {
    let of = |index: usize| {
        options
            .node_options
            .get(&index)
            .copied()
            .unwrap_or_default()
    };
    let shared = root.join("data/run");
    let own = |index: usize| root.join(format!("n{index}")).join("run");
    let mut places = Vec::new();
    for index in 0..options.nodes {
        let node = of(index);
        places.push(match node.runtime_dir {
            RuntimeDir::Shared => shared.clone(),
            RuntimeDir::Own => own(index),
            RuntimeDir::Of(other) => {
                if other >= options.nodes {
                    return Err(format!("node {index}: there is no node {other}"));
                }
                let named = of(other);
                match named.runtime_dir {
                    RuntimeDir::Shared => shared.clone(),
                    RuntimeDir::Own if named.pid_namespace && !node.pid_namespace => {
                        return Err(format!(
                            "node {index}: RuntimeDir::Of({other}) cannot be given: node \
                             {other} has a directory of its own in a namespace, where it is \
                             mounted over the one place; a node outside a namespace is not \
                             given that one"
                        ));
                    }
                    RuntimeDir::Own => own(other),
                    _ => {
                        return Err(format!(
                            "node {index}: RuntimeDir::Of({other}) names a node that has no \
                             runtime directory the harness can give"
                        ));
                    }
                }
            }
        });
    }
    Ok(places)
}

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
    _held: Held,
    _one: MutexGuard<'static, ()>,
}

/// Says for as long as it lives that this thread holds a cluster.
struct Held;

impl Drop for Held {
    fn drop(&mut self) {
        HOLDS_A_CLUSTER.set(false);
    }
}

/// The processes whose command line names `dir`, except this one.
fn naming(dir: &Path) -> Vec<(Process, String)> {
    let pattern = format!("{}/", dir.display());
    Process::all()
        .into_iter()
        .filter(|process| process.pid != std::process::id() && process.state != 'Z')
        .filter_map(|process| {
            let line = std::fs::read(format!("/proc/{}/cmdline", process.pid)).ok()?;
            let line = String::from_utf8_lossy(&line).replace('\0', " ");
            line.contains(&pattern)
                .then(|| (process, line.trim().to_owned()))
        })
        .collect()
}

impl Cluster {
    /// Makes the cluster and starts the nodes that `options.start` names.
    /// Fails the test where the machine lacks what the options need; a
    /// test asks [`can_run`] first.
    pub fn start(options: ClusterOptions) -> Cluster {
        assert!(options.nodes >= 1, "a cluster has a node");
        assert!(
            options.balancer || !options.alb,
            "the ALB-like mode is a mode of the balancer: ask for `balancer` too"
        );
        assert!(
            options.backend == TestBackend::Process,
            "the nodes of the harness run on the `process` backend only so far; the lines of \
             the plan that need the systemd backend bring it"
        );
        for (index, node) in &options.node_options {
            assert!(*index < options.nodes, "there is no node {index}");
            if node.pid_namespace
                && let Some(why) = ns::unavailable()
            {
                panic!("node {index}: {why}");
            }
        }
        // Before anything is made: options that cannot be met are refused.
        if let Err(why) = runtime_places(&options, Path::new("/")) {
            panic!("{why}");
        }
        assert!(
            !HOLDS_A_CLUSTER.get(),
            "this test holds a cluster already: one cluster at a time in a test program, and a \
             second one on the same thread would wait for the first for ever"
        );
        let one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        HOLDS_A_CLUSTER.set(true);
        let held = Held;
        let run_as = run_as().unwrap_or_else(|why| panic!("{why}"));
        // A short path: instance sockets live below it, and a socket's
        // path has little room.
        let dir = tempfile::Builder::new()
            .prefix("osn")
            .tempdir_in("/tmp")
            .expect("the cluster's directory is made");
        let root = dir.path();
        // The owner alone enters. Where the Hubs and the server run as
        // another user than the test, that user's group passes through.
        std::fs::set_permissions(root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("the cluster's directory is closed to others");
        if let Some(user) = &run_as {
            let status = Command::new("chgrp")
                .arg(user.gid.to_string())
                .arg(root)
                .status()
                .expect("chgrp runs");
            assert!(status.success(), "the cluster's directory gets its group");
            std::fs::set_permissions(root, std::os::unix::fs::PermissionsExt::from_mode(0o750))
                .expect("the cluster's directory opens to the nodes' user");
        }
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
        let places = runtime_places(&options, root).unwrap_or_else(|why| panic!("{why}"));
        let mut nodes = Vec::new();
        for (index, run_dir) in places.into_iter().enumerate() {
            let node_options = options
                .node_options
                .get(&index)
                .copied()
                .unwrap_or_default();
            nodes.push(Node::prepare(
                index,
                node_options,
                run_dir,
                options.balancer || options.behind_proxy,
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
                if options.alb {
                    BalancerOptions::alb()
                } else {
                    BalancerOptions::default()
                },
            )
        });
        let cluster = Cluster {
            nodes,
            balancer,
            shared,
            dir,
            _held: held,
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
    ///
    /// The administrator confirms at once that the installation's spaces
    /// may run on several nodes (C98, C112(7)): the feature
    /// `test-hooks` does not skip the confirmation, the harness
    /// gives it through the API. A test of the question itself uses
    /// [`Cluster::first_admin_unconfirmed`].
    pub fn first_admin(&self, index: usize) -> String {
        let token = self.first_admin_unconfirmed(index);
        let confirmed = self.node(index).api().request(
            "POST",
            "/api/v1/admin/nodes/confirmation",
            Some(&token),
            Some("{}"),
        );
        assert_eq!(confirmed.status, 200, "{}", confirmed.text());
        token
    }

    /// [`Cluster::first_admin`] without the confirmation of C98.
    pub fn first_admin_unconfirmed(&self, index: usize) -> String {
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
        // In order: the nodes and everything they started, then the
        // database server, which is stopped as its own stop does and never
        // killed with the rest.
        let mut faults: Vec<String> = Vec::new();
        for node in &self.nodes {
            let left = node.end();
            if !left.is_empty() {
                faults.push(format!(
                    "node {}: these processes were left after its end: {left:?}",
                    node.name
                ));
            }
        }
        let memory = self.shared.database.close();
        if !memory.is_empty() {
            faults.push(format!(
                "the database server left shared memory behind, which was removed: {memory:?}"
            ));
        }
        // Last, what no book knew: a process that names this directory.
        let strays = naming(self.dir.path());
        for (process, _) in &strays {
            process.signal(Signal::KILL);
        }
        if !strays.is_empty() {
            faults.push(format!(
                "these processes name the cluster's directory and were in no node's books; they \
                 were killed: {strays:?}"
            ));
        }
        self.nodes.clear();
        // Environments and bundles are read-only; open them so that the
        // directory can be removed.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(self.dir.path())
            .status();
        // A cluster that leaves something behind fails its test. Not on
        // top of a failure that is already under way.
        if !faults.is_empty() {
            if std::thread::panicking() {
                eprintln!("the cluster did not end cleanly:\n{}", faults.join("\n"));
            } else {
                panic!("the cluster did not end cleanly:\n{}", faults.join("\n"));
            }
        }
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
    /// The Hub, by the number the test sees. `None` for a Hub in a
    /// namespace that ended before the test saw it.
    hub: Option<Process>,
}

#[derive(Default)]
struct NodeState {
    running: Option<Running>,
    /// The sessions that this node's Hubs led, each with its Hub, for as
    /// long as a look finds a process in them.
    sessions: BTreeMap<u32, Process>,
    /// Every process of the node that a look has found, by number and
    /// start, until it is gone.
    known: BTreeSet<(u32, u64)>,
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
    /// Variables for the node's Hub and its operator commands, beside
    /// the small environment every node gets.
    env: Mutex<BTreeMap<String, String>>,
}

/// Names the control file of the stand-in for a file system that
/// misbehaves, which a Hub built with `test-hooks` reads
/// (`openseat_hub::shared::LAYER_VARIABLE`).
pub const STORAGE_LAYER_VARIABLE: &str = "OPENSEAT_TEST_STORAGE_LAYER";

/// Names a file with more lines for the mount table that a Hub built
/// with `test-hooks` reads (`openseat_hub::mounts::GIVEN_VARIABLE`).
pub const MOUNT_TABLE_VARIABLE: &str = "OPENSEAT_TEST_MOUNTINFO";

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

    /// A request with a JSON body and the `If-Match` of a revision read.
    pub fn request_with_revision(
        &self,
        method: &str,
        path: &str,
        token: &str,
        revision: i64,
        json: &str,
    ) -> Reply {
        let bearer = format!("Bearer {token}");
        let if_match = revision.to_string();
        http(
            self.port,
            method,
            &self.host,
            path,
            &[
                ("Authorization", bearer.as_str()),
                ("Content-Type", "application/json"),
                ("If-Match", if_match.as_str()),
            ],
            Some(json.as_bytes()),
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
        behind_balancer: bool,
        shared: &Arc<Shared>,
        python: &(PathBuf, String),
    ) -> Node {
        let name = format!("n{index}");
        let dir = shared.dir.join(&name);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let port = free_port();
        let relay = shared.database.relay();
        let root = shared.dir.display();
        // A directory of the node's own outside a namespace is named in
        // its configuration (C116(3)); in a namespace it is mounted.
        let named = !options.pid_namespace && run_dir != shared.data_dir().join("run");
        let node_table = if WRITES_NODE_TABLE && named {
            std::fs::create_dir_all(&run_dir).unwrap();
            format!(
                "[node]\nname = \"{name}\"\nruntime_dir = \"{}\"\n\n",
                run_dir.display()
            )
        } else if WRITES_NODE_TABLE {
            format!("[node]\nname = \"{name}\"\n\n")
        } else {
            String::new()
        };
        // The balancer is a proxy on this machine: its forwarded headers
        // count, as an operator with a balancer sets it.
        let proxies = if behind_balancer {
            "trusted_proxies = [\"127.0.0.1\"]\n"
        } else {
            ""
        };
        let config = format!(
            "[server]\nhub_host = \"{HUB_HOST}\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
             allow_insecure_cookies = true\n{proxies}\n\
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
            env: Mutex::new(BTreeMap::new()),
        }
    }

    /// Sets a variable for the node's Hub, from its next start, and for
    /// its operator commands. Not for a node in a namespace of its own.
    pub fn set_env(&self, name: &str, value: &str) {
        assert!(
            !self.options.pid_namespace,
            "a node in a namespace gets no variables from the test"
        );
        self.env
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), value.to_owned());
    }

    fn with_env(&self, command: &mut Command) {
        outside_a_cluster(command);
        // The harness has only the process backend, which has no moving
        // deadline: a space on one node would be refused on it (C141(1)).
        // The tests of the holder's logic allow it; a test of the refusal
        // sets the variable to the empty text.
        command.env("OPENSEAT_TEST_ONE_NODE_WITHOUT_DEADLINE", "1");
        for (name, value) in self.env.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            command.env(name, value);
        }
    }

    /// Sets what the stand-in layer in front of this node's calls on its
    /// data directory does (piece 5.2b1, C117(9)): the words of
    /// `openseat_hub::shared::Layer`, for example `stand_still` or
    /// `refuse_chown`; none for a directory that answers. The first call
    /// must come before the node starts; later calls change a running
    /// node, which reads the words at each call.
    pub fn storage_layer(&self, words: &[&str]) {
        let control = self.dir.join("storage-layer");
        let text: String = words.iter().map(|word| format!("{word}\n")).collect();
        // Replaced in one step: the Hub never reads half a file.
        let next = self.dir.join("storage-layer.next");
        std::fs::write(&next, text).unwrap();
        std::fs::rename(&next, &control).unwrap();
        self.set_env(STORAGE_LAYER_VARIABLE, &control.display().to_string());
    }

    /// Gives this node lines for its mount table, in the form of
    /// `/proc/self/mountinfo` (piece 5.2b1, C117(9)): they decide for the
    /// paths below their mount points. Before the node starts.
    pub fn mount_table(&self, lines: &str) {
        let file = self.dir.join("mountinfo");
        std::fs::write(&file, lines).unwrap();
        self.set_env(MOUNT_TABLE_VARIABLE, &file.display().to_string());
    }

    /// One line for [`Node::mount_table`]: `fs_type` mounted at `point`
    /// with the options of the file system `options`.
    pub fn mount_line(point: &Path, fs_type: &str, options: &str) -> String {
        format!(
            "900 1 0:900 / {} rw,relatime - {fs_type} server:/export {options}\n",
            point.display()
        )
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
    /// unless that node asked for it.
    pub fn has_own_runtime_dir(&self) -> bool {
        self.options.runtime_dir == RuntimeDir::Own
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
        self.with_env(&mut command);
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
            // The leader of a session of its own: see the head of this
            // file. `setsid` becomes the Hub; no process is between.
            let mut command = match &self.shared.run_as {
                Some(user) => user.command_in(&hub_binary(), true),
                None => {
                    let mut command = Command::new("setsid");
                    command.arg(hub_binary());
                    command
                }
            };
            command.arg("serve").arg("--config").arg(self.config_path());
            self.with_env(&mut command);
            command
        };
        let child = command
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("the log is shared"))
            .stderr(log)
            .spawn()
            .expect("the node starts: `setsid` of util-linux is on the PATH");
        let number = if self.options.pid_namespace {
            ns::hub_under(&child, &hub_binary(), Duration::from_secs(30))
        } else {
            Some(child.id())
        };
        // The Hub leads its session before anything is asked of it. A Hub
        // that has ended already keeps its numbers until it is collected.
        let mut hub = None;
        if let Some(number) = number {
            let leads = until(Duration::from_secs(30), || {
                hub = Process::read(number);
                hub.is_none_or(|hub| hub.session == number)
            });
            assert!(
                leads,
                "node {}: its Hub did not become the leader of a session of its own: {hub:?}",
                self.name
            );
        }
        if let Some(hub) = hub {
            state.sessions.insert(hub.session, hub);
        }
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
    /// gives how it ended; `None` while it runs. What the Hub had started
    /// stays in the node's books.
    pub fn ended_within(&self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            let mut state = self.state();
            Self::look(&mut state);
            if Self::ended(state.running.as_mut()?) {
                // The last look, before the Hub is collected.
                Self::look(&mut state);
                let mut running = state.running.take()?;
                return Some(running.child.wait().expect("the node's state is read"));
            }
            drop(state);
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Whether the Hub has ended, without collecting a Hub that is the
    /// test's own child: until it is collected its number and its
    /// session's number are nobody else's, and it starts nothing more. So
    /// a look that follows finds everything it left, and the session is
    /// known to be this node's. The caller looks, then collects.
    fn ended(running: &mut Running) -> bool {
        match running.hub {
            Some(hub) if hub.pid == running.child.id() => {
                Process::read(hub.pid).is_none_or(|now| now.state == 'Z')
            }
            // In a namespace: everything there ends with the Hub.
            _ => running
                .child
                .try_wait()
                .expect("the node's state is read")
                .is_some(),
        }
    }

    /// Whether the node's Hub runs.
    pub fn runs(&self) -> bool {
        self.ended_within(Duration::ZERO).is_none() && self.state().running.is_some()
    }

    /// The number of the node's Hub as the test sees it.
    pub fn pid(&self) -> Option<u32> {
        let state = self.state();
        let hub = state.running.as_ref()?.hub?;
        Some(hub.pid)
    }

    /// Every process that this node's Hubs started and that has not
    /// ended, whether the Hub that started it still runs or not, and
    /// whether its parent still lives or not: see the head of this file.
    /// The Hub itself is not among them.
    pub fn processes(&self) -> Vec<Process> {
        Self::look(&mut self.state())
    }

    /// One look at the node's processes. The books are brought up to
    /// date: a session with nobody in it is forgotten, every process
    /// found is remembered.
    fn look(state: &mut NodeState) -> Vec<Process> {
        let all = Process::all();
        // The Hub only while its number is still its own. The Hub of a
        // node in a namespace is collected by another process, so its
        // number may be another process's before the test knows that the
        // Hub has ended; nothing is looked for below such a number, and
        // no signal follows from it.
        let hub = state
            .running
            .as_ref()
            .and_then(|running| running.hub)
            .filter(|hub| {
                all.iter()
                    .any(|p| p.identity() == hub.identity() && p.state != 'Z')
            });
        // A session's number is free for another process once nobody is
        // in it. The session is this node's while its leader is the Hub
        // that led it, or, once that Hub is gone, while somebody is in it
        // whom an earlier look found: a session that emptied and was made
        // again under the same number by others is not this node's.
        state.sessions.retain(|session, led_by| {
            let leaders: Vec<&Process> = all.iter().filter(|p| p.pid == *session).collect();
            if leaders.iter().any(|p| p.started != led_by.started) {
                return false;
            }
            let mut members = all
                .iter()
                .filter(|p| p.session == *session && p.state != 'Z');
            if leaders.iter().any(|p| p.state != 'Z') {
                return true;
            }
            members.any(|p| state.known.contains(&p.identity()))
        });
        // The Hub that runs is not one of the processes it started, and a
        // process that has ended and waits to be collected is gone.
        let counts = |process: &Process| {
            process.state != 'Z' && hub.is_none_or(|hub| hub.identity() != process.identity())
        };
        let mut found: BTreeMap<(u32, u64), Process> = all
            .iter()
            .filter(|p| {
                state.sessions.contains_key(&p.session) || state.known.contains(&p.identity())
            })
            .filter(|p| counts(p))
            .map(|p| (p.identity(), *p))
            .collect();
        // And what is below the Hub that runs, whatever session it is in.
        if let Some(hub) = hub {
            let mut parents = vec![hub.pid];
            while let Some(parent) = parents.pop() {
                for process in all.iter().filter(|p| p.parent == parent && counts(p)) {
                    found.insert(process.identity(), *process);
                    parents.push(process.pid);
                }
            }
        }
        state.known = found.keys().copied().collect();
        found.into_values().collect()
    }

    /// Asks the Hub to stop with `SIGTERM` and waits for it. What it
    /// started goes on, as after a stop of the Hub's service, and stays in
    /// the node's books. The Hub of a node in a namespace of its own is
    /// the first process there: everything in the namespace ends with it.
    /// Fails the test for a frozen node, which cannot act on the signal.
    pub fn stop_clean(&self) {
        let mut state = self.state();
        Self::look(&mut state);
        let Some(mut running) = state.running.take() else {
            return;
        };
        let frozen_hub = running
            .hub
            .is_some_and(|hub| state.frozen.iter().any(|f| f.identity() == hub.identity()));
        if frozen_hub {
            state.running = Some(running);
            panic!(
                "node {} is frozen and cannot stop cleanly; wake it first",
                self.name
            );
        }
        if let Some(hub) = running.hub {
            hub.signal(Signal::TERM);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while !Self::ended(&mut running) {
            assert!(
                Instant::now() < deadline,
                "node {} did not stop on SIGTERM within 60 s:\n{}",
                self.name,
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // The last look, before the Hub is collected.
        Self::look(&mut state);
        let _ = running.child.wait();
    }

    /// Ends the Hub's process alone with `SIGKILL`: nothing is flushed,
    /// nothing is told, and what it started goes on and stays in the
    /// node's books. The Hub of a node in a namespace of its own is the
    /// first process there, so everything in the namespace ends with it.
    /// Of a frozen node, what was frozen with the Hub stays frozen until
    /// [`Node::wake`].
    pub fn kill_hub(&self) {
        let mut state = self.state();
        Self::look(&mut state);
        if let Some(mut running) = state.running.take() {
            if let Some(hub) = running.hub {
                hub.signal(Signal::KILL);
                state.frozen.retain(|f| f.identity() != hub.identity());
            }
            if self.options.pid_namespace {
                let _ = running.child.kill();
            }
            // The last look, before the Hub is collected.
            until(Duration::from_secs(30), || Self::ended(&mut running));
            Self::look(&mut state);
            let _ = running.child.wait();
        }
    }

    /// Ends the Hub and every process of the node until a look finds
    /// none. What is left after `limit`.
    fn end_everything(&self, state: &mut NodeState, limit: Duration) -> Vec<Process> {
        // The Hub is stopped first, so that it starts nothing while the
        // test looks.
        if let Some(hub) = state.running.as_ref().and_then(|running| running.hub) {
            hub.signal(Signal::STOP);
            until(Duration::from_secs(10), || {
                hub.now().is_none_or(|now| now.state == 'T')
            });
        }
        let targets = Self::look(state);
        if let Some(mut running) = state.running.take() {
            if let Some(hub) = running.hub {
                hub.signal(Signal::KILL);
            }
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
        signal_all(&targets, Signal::KILL);
        // Again, until a look finds nothing: what a process started
        // between a look and its own end is found by the next look.
        let mut left = Vec::new();
        until(limit, || {
            left = Self::look(state);
            signal_all(&left, Signal::KILL);
            left.is_empty()
        });
        state.frozen.clear();
        left
    }

    /// "Powers the node off": ends the Hub and every process of the node
    /// with `SIGKILL`, whichever of the node's Hubs started it, then
    /// looks again and fails the test if a process of the node is left.
    pub fn power_off(&self) {
        let mut state = self.state();
        let left = self.end_everything(&mut state, Duration::from_secs(30));
        assert!(
            left.is_empty(),
            "node {}: after a power-off these processes are left: {left:?}",
            self.name
        );
    }

    /// Stops the node cleanly if it runs, and starts it.
    pub fn restart(&self) {
        self.stop_clean();
        self.start();
    }

    /// For the end of a test: everything of the node goes. What is left
    /// all the same, for the cluster to fail the test with.
    fn end(&self) -> Vec<Process> {
        let mut state = self.state();
        self.end_everything(&mut state, Duration::from_secs(15))
    }

    // -----------------------------------------------------------------
    // Freezing.

    /// Freezes the node with the stop signal: its Hub alone, or the Hub
    /// and every process of the node. Returns when each of them is
    /// stopped. The machine's clocks go on.
    pub fn freeze(&self, what: Freeze) {
        let mut state = self.state();
        state.frozen.retain(|f| f.now().is_some());
        assert!(
            state.frozen.is_empty(),
            "node {} is frozen already",
            self.name
        );
        let hub = state
            .running
            .as_ref()
            .and_then(|running| running.hub)
            .and_then(|hub| hub.now())
            .unwrap_or_else(|| panic!("node {} does not run", self.name));
        // The Hub first, so that it starts nothing more.
        hub.signal(Signal::STOP);
        let mut targets = vec![hub];
        let stopped = until(Duration::from_secs(30), || {
            if what == Freeze::WithUnits {
                // Again at every look: a process may have started another
                // before the signal reached it.
                for unit in Self::look(&mut state) {
                    if !targets.iter().any(|t| t.identity() == unit.identity()) {
                        targets.push(unit);
                    }
                }
                signal_all(&targets, Signal::STOP);
            }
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

    fn set_database_path(&self, mode: Mode) {
        self.relay.try_set(mode).unwrap_or_else(|why| {
            panic!(
                "node {}: its way to the database was not changed: {why}",
                self.name
            )
        });
    }

    /// Cuts the node from the database, as a network that drops packets
    /// does: nothing passes, nothing is closed. Fails the test while the
    /// database as a whole is slowed or stopped: the cut would not act.
    pub fn cut_database(&self) {
        self.set_database_path(Mode::Hold);
    }

    /// Every *piece* that the node sends to the database waits `by`, one
    /// piece of a connection after another. This is not a delay per
    /// statement: a simple query on an open connection waits once, the
    /// first use of a prepared statement on a connection twice, a new
    /// connection once for each piece of its handshake
    /// ([`Database::new_connection`] measures that number). Fails the
    /// test while the database as a whole is slowed or stopped.
    pub fn slow_database_pieces(&self, by: Duration) {
        self.set_database_path(Mode::DelayPieces(by));
    }

    /// The node reaches the database again, at once. Fails the test
    /// while the database as a whole is slowed or stopped: the node would
    /// not reach it "at once".
    pub fn reconnect_database(&self) {
        self.set_database_path(Mode::Pass);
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
        process.signal(signal_to_send);
    }
}

/// Keeps a Hub started by a test from taking the test runner's own pod,
/// when the runner is one, for its own (stage 6, C33 (e)): without the
/// cluster's variables, and with the service account's token pointed at
/// a file that is not there. A test of that rule sets them again.
pub(crate) fn outside_a_cluster(command: &mut Command) -> &mut Command {
    command
        .env_remove("KUBERNETES_SERVICE_HOST")
        .env_remove("KUBERNETES_SERVICE_PORT")
        .env(
            "OPENSEAT_TEST_SERVICE_ACCOUNT_TOKEN",
            "/nonexistent/openseat-test-service-account-token",
        )
}
