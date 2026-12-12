//! The database restarted and failed over (stage 5.2, piece 5.2e2, G-6):
//! a restart under load, a primary that is stopped and a standby that is
//! promoted, and the same failover to a server whose clock is two
//! minutes ahead (C27, C94, C95, C112).
//!
//! The nodes are real Hubs on one database server that the harness runs
//! itself (`cluster_db.rs`), each reaching it through a relay of its own.
//! A failover is made with a second server of the harness's own: a base
//! backup of the first in a directory below the cluster's, started as a
//! standby that streams from it, with the first server committing only
//! what the standby has flushed (`synchronous_standby_names`). The test
//! crashes the first server, promotes the standby, and leads the relays
//! to it.
//!
//! They need a build with the feature `cluster-preview`, as a build
//! without it admits one member (C90), the server's programs of
//! PostgreSQL with `pg_basebackup` and `pg_ctl`, the time-shifting
//! library for the third test, and Python at `/usr/local/bin/python3`.
//! Without them each test writes one line and passes; with
//! `OPENSEAT_REQUIRE_CLUSTER=1` it fails.
//!
//! The load, in every test: visitors at each node ask a service of three
//! instances for a page with a token; one writer at each node creates
//! groups and tokens and asks for runs of a quick job, and notes each
//! answer that acknowledged a row with the row's id; a reader asks each
//! node for `/ready`; jobs write lines throughout. The sweep reads every
//! table's ids; the runs of the quick job are counted and not swept, as
//! a space keeps only so many finished runs.
//!
//! The failover test makes the standby lag: the first server's process
//! that sends the log is frozen for four seconds before the crash. With
//! synchronous commit the writes of those seconds wait and are not
//! acknowledged; with asynchronous commit they would be acknowledged
//! and lost, which the sweep shows (checked by making the commit
//! asynchronous).
//!
//! **A choice where the plan is silent.** "The pass conditions of the
//! 90-second line" (C27, CUJ-K4) are taken as: no failed request to the
//! service; no member ended and no member's id changed; every node
//! answered `/ready` with `200` throughout; no instance and no run's
//! process was started while the database was gone; both jobs wrote
//! their lines without a gap and ended `succeeded`; and a deployment
//! succeeds afterwards.

#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/draining.rs"]
mod draining;
#[path = "common/types_dir.rs"]
mod types_dir;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use draining::{READY, eventually, instances_by_node};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NODES: usize = 3;
const SERVICE: &str = "visited";
const QUICK: &str = "quick";

/// A node silent for 25 s may be declared gone; what a run of a gone
/// node was doing is acted on 160 s after its last heartbeat (C95).
const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";
const WAIT: Duration = Duration::from_secs(160);

const TYPE: &str = r#"content_type(
    name = "plainsocket", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request",
)

def detect(bundle):
    if bundle.has("serve.py"):
        return match(reason = "serve.py is there")
    return None

def plan(ctx):
    return service_plan(
        environment = python_uv(lockfile = "uv.lock", python = None),
        launch = launch(
            command = ["{env}/bin/python", "{bundle}/serve.py", "{socket}"],
            listen = unix_socket(),
        ),
        readiness = http_get(path = "/", expect_status = [200], interval = "500ms"),
        routing = routing(websocket = False),
        defaults = capacity(slots_per_instance = 50),
    )
"#;

const PYPROJECT: &str = "[project]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                         requires-python = \">=3.9\"\ndependencies = []\n";

const LOCK: &str = "version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n\n\
                    [[package]]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                    source = { virtual = \".\" }\n";

/// `GET /` answers `pid=<process number> <version>`.
const SERVER: &str = r#"import http.server, os, socketserver, sys

PID = str(os.getpid())

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        here = os.path.dirname(os.path.abspath(__file__))
        with open(os.path.join(here, "version.txt")) as marker:
            version = marker.read().strip()
        body = ("pid=" + PID + " " + version).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

Server(sys.argv[1], Handler).serve_forever()
"#;

// ---------------------------------------------------------------------
// The cluster.

/// Three nodes on a server of the harness's own, with the `[cluster]`
/// times and a directory of content types, none started. `standby`: the
/// test adds a standby with the clock that many seconds ahead, so the
/// machine must have what that needs. `None` where the test cannot run.
fn cluster_of(test: &str, standby: Option<u64>) -> Option<(Cluster, tempfile::TempDir)> {
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return None;
    }
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            standby: standby.is_some(),
            shifted_clock: standby.is_some_and(|ahead| ahead > 0),
            ..Needs::default()
        },
    ) {
        return None;
    }
    if !Path::new("/usr/local/bin/python3").exists() {
        eprintln!("skipped: {test}: no Python at /usr/local/bin/python3");
        return None;
    }
    let own = NodeOptions {
        pid_namespace: false,
        runtime_dir: RuntimeDir::Own,
    };
    let cluster = Cluster::start(ClusterOptions {
        nodes: NODES,
        own_database: true,
        start: StartNodes::None,
        node_options: (0..NODES)
            .map(|index| (index, own))
            .collect::<BTreeMap<_, _>>(),
        ..ClusterOptions::default()
    });
    // Not under `/tmp`, which every user of the host may write: a Hub
    // refuses a directory of types below such a directory.
    let types = types_dir::new();
    std::fs::set_permissions(
        types.path(),
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(types.path().join("plainsocket.star"), TYPE).unwrap();
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(
            node.config_path(),
            format!(
                "{config}{CLUSTER}\n[content_types]\ndir = \"{}\"\n",
                types.path().display()
            ),
        )
        .unwrap();
    }
    Some((cluster, types))
}

/// All the nodes, started, with the first administrator; the token.
fn started(cluster: &Cluster) -> String {
    let token = cluster.first_admin(0);
    for index in 1..NODES {
        cluster.node(index).start();
    }
    token
}

fn project_of(cluster: &Cluster, name: &str) -> PathBuf {
    cluster.dir().join("projects").join(name)
}

/// The service, deployed through the first node with the version marker
/// `version`.
fn deploy_service(cluster: &Cluster, version: &str) {
    let dir = project_of(cluster, SERVICE);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("serve.py"), SERVER).unwrap();
    std::fs::write(dir.join("version.txt"), version).unwrap();
    std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
    std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n[space]\nname = \"{SERVICE}\"\ntype = \"plainsocket\"\n\n\
             [capacity]\nmin_instances = {NODES}\nmax_instances = {NODES}\n"
        ),
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// A bash job deployed through the first node, whose `main.sh` is
/// `script`; `concurrency` is its `[job] concurrency`.
fn deploy_job(cluster: &Cluster, space: &str, script: &str, concurrency: &str) {
    let dir = project_of(cluster, space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), script).unwrap();
    let init = cluster.cli("admin", Some(&dir), &["init"], None);
    assert_eq!(init.code, 0, "{}", init.all());
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    file.entry("job")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert("concurrency".to_owned(), concurrency.into());
    std::fs::write(&path, file.to_string()).unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// The job whose runs the writers ask for: it ends at once.
fn deploy_quick(cluster: &Cluster) {
    deploy_job(cluster, QUICK, "#!/bin/bash\necho quick\n", "allow");
}

/// A job that writes the time to the file that is returned, five times a
/// second, while the file `hold` beside it exists, and then the line
/// `end`.
fn deploy_steady(cluster: &Cluster, space: &str) -> (PathBuf, PathBuf) {
    let lines = cluster.dir().join(format!("{space}.lines"));
    let hold = cluster.dir().join(format!("{space}.hold"));
    std::fs::write(&lines, "").unwrap();
    std::fs::write(&hold, "").unwrap();
    deploy_job(
        cluster,
        space,
        &format!(
            "#!/bin/bash\nwhile [ -e '{hold}' ]; do date +%s.%N >> '{lines}'; sleep 0.2; done\n\
             echo end >> '{lines}'\n",
            lines = lines.display(),
            hold = hold.display()
        ),
        "skip",
    );
    (lines, hold)
}

fn run_row(cluster: &Cluster, id: &str) -> serde_json::Value {
    let found = cluster.database().sql(&format!(
        "SELECT id, state, node_id, reason, updated_at, finished_at \
         FROM runs WHERE id = '{id}'"
    ));
    assert_eq!(found.len(), 1, "run {id}");
    found[0].clone()
}

/// Asks for a run of `space` through `node` and waits until it is
/// running and has written a line: the run's id and the index of the node
/// that holds it.
fn run_going(
    cluster: &Cluster,
    node: usize,
    token: &str,
    space: &str,
    lines: &Path,
) -> (String, usize) {
    let reply = cluster.node(node).api().request(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(token),
        None,
    );
    assert_eq!(reply.status, 202, "{:?}", reply.json());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    eventually("the run to be going", Duration::from_secs(90), || {
        (run_row(cluster, &id)["state"] == "running" && !times_of(lines).is_empty()).then_some(())
    });
    let member = run_row(cluster, &id)["node_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let name = cluster
        .database()
        .sql(&format!("SELECT name FROM nodes WHERE id = '{member}'"))[0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let held_by = cluster
        .nodes()
        .iter()
        .position(|node| node.name() == name)
        .unwrap();
    (id, held_by)
}

/// The times the job wrote, in the order it wrote them.
fn times_of(lines: &Path) -> Vec<f64> {
    std::fs::read_to_string(lines)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.parse().ok())
        .collect()
}

fn ends_of(lines: &Path) -> usize {
    std::fs::read_to_string(lines)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == "end")
        .count()
}

fn longest_gap(lines: &Path) -> f64 {
    times_of(lines)
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .fold(0.0, f64::max)
}

/// The members that are not ended, as `(name, id, state)`.
fn members(cluster: &Cluster) -> Vec<(String, String, String)> {
    cluster
        .database()
        .sql("SELECT name, id, state FROM nodes WHERE ended_at IS NULL ORDER BY name")
        .iter()
        .map(|row| {
            (
                row["name"].as_str().unwrap().to_owned(),
                row["id"].as_str().unwrap().to_owned(),
                row["state"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The processes of the node that are an instance of the service
/// (`serve.py`) or a run of a job (`main.sh`) itself, not the `sleep` and
/// `date` it starts again and again.
fn units_of(node: &cluster::Node, what: &[&str]) -> BTreeSet<(u32, u64)> {
    node.processes()
        .into_iter()
        .filter(|process| {
            let command = std::fs::read(format!("/proc/{}/cmdline", process.pid))
                .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
                .unwrap_or_default();
            what.iter().any(|word| command.contains(word))
        })
        .map(|process| (process.pid, process.started))
        .collect()
}

/// The units of each of the nodes that are there at two looks a second
/// apart: a quick run that a writer asked for is not among them.
fn stable_units(cluster: &Cluster, on: &[usize]) -> Vec<BTreeSet<(u32, u64)>> {
    let look = || -> Vec<BTreeSet<(u32, u64)>> {
        on.iter()
            .map(|&i| units_of(cluster.node(i), &["serve.py", "main.sh"]))
            .collect()
    };
    let first = look();
    std::thread::sleep(Duration::from_millis(1200));
    look()
        .into_iter()
        .zip(first)
        .map(|(second, first)| second.intersection(&first).copied().collect())
        .collect()
}

// ---------------------------------------------------------------------
// The load.

/// What the load saw.
#[derive(Default)]
struct Seen {
    /// Requests for the service: how many, and each that did not get the
    /// page.
    asked: usize,
    failed: Vec<String>,
    /// Each answer of `/ready` that was not `200`.
    not_ready: Vec<String>,
    /// The rows that an answer acknowledged: `(table, id)`.
    acknowledged: Vec<(String, String)>,
    /// The names of the groups that a request was sent for, whatever
    /// the answer.
    sent_groups: BTreeSet<String>,
    refused: usize,
}

/// One request for the service's page: whether it got it.
fn visit(port: u16, host: &str, token: &str) -> Result<(), String> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .map_err(|e| format!("connect: {e}"))?;
    let limit = Some(Duration::from_secs(15));
    stream.set_read_timeout(limit).unwrap();
    stream.set_write_timeout(limit).unwrap();
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut answer = Vec::new();
    stream
        .read_to_end(&mut answer)
        .map_err(|e| format!("read: {e}"))?;
    let text = String::from_utf8_lossy(&answer).into_owned();
    let status = text.split_whitespace().nth(1).unwrap_or("none").to_owned();
    if status == "200" && text.contains("pid=") {
        Ok(())
    } else {
        Err(format!(
            "status {status}: {}",
            text.lines().last().unwrap_or_default()
        ))
    }
}

/// Visitors, a writer and a reader of `/ready` for each of the nodes of
/// `on`, until [`Load::stop`].
struct Load {
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Seen>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Load {
    fn start(cluster: &Cluster, token: &str, on: &[usize], prefix: &str) -> Load {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let mut threads = Vec::new();
        for &index in on {
            let node = cluster.node(index);
            let (port, host) = (node.port(), node.space_host(SERVICE));
            // Visitors: two at each node.
            for _ in 0..2 {
                let (stop, seen) = (Arc::clone(&stop), Arc::clone(&seen));
                let (host, token) = (host.clone(), token.to_owned());
                let at = Instant::now();
                threads.push(std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let answered = visit(port, &host, &token);
                        let mut seen = seen.lock().unwrap();
                        seen.asked += 1;
                        if let Err(why) = answered {
                            seen.failed.push(format!(
                                "node {index} at {:.1} s: {why}",
                                at.elapsed().as_secs_f64()
                            ));
                        }
                        drop(seen);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }));
            }
            // The reader of readiness.
            {
                let (stop, seen) = (Arc::clone(&stop), Arc::clone(&seen));
                let client = node.api();
                let at = Instant::now();
                threads.push(std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let status = client.status_within(READY, Duration::from_secs(3));
                        if status != Some(200) {
                            seen.lock().unwrap().not_ready.push(format!(
                                "node {index} at {:.1} s: {status:?}",
                                at.elapsed().as_secs_f64()
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }));
            }
            // The writer: a group at each turn, a run at every third.
            {
                let (stop, seen) = (Arc::clone(&stop), Arc::clone(&seen));
                let client = node.api();
                let (token, prefix) = (token.to_owned(), prefix.to_owned());
                threads.push(std::thread::spawn(move || {
                    let mut turn = 0u64;
                    while !stop.load(Ordering::SeqCst) {
                        turn += 1;
                        let name = format!("{prefix}-n{index}-{turn}");
                        seen.lock().unwrap().sent_groups.insert(name.clone());
                        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            client.request(
                                "POST",
                                "/api/v1/groups",
                                Some(&token),
                                Some(&format!("{{\"name\":\"{name}\",\"members\":[]}}")),
                            )
                        }));
                        record(&seen, "groups", 201, asked);
                        if turn.is_multiple_of(2) {
                            let asked =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    client.request(
                                        "POST",
                                        "/api/v1/tokens",
                                        Some(&token),
                                        Some(&format!(
                                            "{{\"label\":\"{name}\",\"scopes\":[\"read\"]}}"
                                        )),
                                    )
                                }));
                            record(&seen, "tokens", 201, asked);
                        }
                        if turn.is_multiple_of(3) {
                            let asked =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    client.request(
                                        "POST",
                                        &format!("/api/v1/spaces/{QUICK}/runs"),
                                        Some(&token),
                                        None,
                                    )
                                }));
                            record(&seen, "runs", 202, asked);
                        }
                        std::thread::sleep(Duration::from_millis(300));
                    }
                }));
            }
        }
        Load {
            stop,
            seen,
            threads,
        }
    }

    fn stop(self) -> Seen {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads {
            let _ = thread.join();
        }
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

/// Notes what an answer to a write was: its id when it acknowledged the
/// row, else a refusal.
fn record(
    seen: &Mutex<Seen>,
    table: &str,
    acknowledging: u16,
    asked: std::thread::Result<common::Reply>,
) {
    let mut seen = seen.lock().unwrap();
    match asked {
        Ok(reply) if reply.status == acknowledging => {
            let id = reply.json()["id"]
                .as_str()
                .unwrap_or_else(|| panic!("an acknowledged row has an id: {}", reply.text()))
                .to_owned();
            seen.acknowledged.push((table.to_owned(), id));
        }
        _ => seen.refused += 1,
    }
}

/// The sweep: every table of the schema that has an `id`, its ids read
/// from the database, against the rows that the requests the test sent
/// had acknowledged. No acknowledged row may be missing; and no group
/// of the test's own naming may be there that no request was sent for.
fn sweep(cluster: &Cluster, seen: &Seen, prefix: &str) {
    let tables = cluster.database().sql(
        "SELECT c.table_name::text AS name FROM information_schema.columns c \
         JOIN information_schema.tables t ON t.table_schema = c.table_schema \
         AND t.table_name = c.table_name AND t.table_type = 'BASE TABLE' \
         WHERE c.table_schema = current_schema() AND c.column_name = 'id' \
         AND c.data_type = 'text' ORDER BY 1",
    );
    let mut ids: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for table in &tables {
        let name = table["name"].as_str().unwrap();
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        let rows = cluster
            .database()
            .sql(&format!("SELECT id FROM \"{name}\""));
        ids.insert(
            name.to_owned(),
            rows.iter()
                .map(|row| row["id"].as_str().unwrap().to_owned())
                .collect(),
        );
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut missing = Vec::new();
    for (table, id) in &seen.acknowledged {
        *counts.entry(table.as_str()).or_default() += 1;
        // Accepted: retention prunes the quick job's finished runs beyond
        // the number a space keeps, so a run that is not there may have
        // been removed on purpose. The runs are counted and not swept;
        // the rows of the other tables stay.
        if table == "runs" {
            continue;
        }
        if !ids.get(table).is_some_and(|found| found.contains(id)) {
            missing.push(format!("{table}: {id}"));
        }
    }
    eprintln!(
        "sweep: {} tables with ids, acknowledged rows {counts:?}, {} requests refused",
        ids.len(),
        seen.refused
    );
    assert!(
        missing.is_empty(),
        "{} acknowledged rows are missing from the database: {missing:?}",
        missing.len()
    );
    assert!(
        counts.get("groups").copied().unwrap_or_default() > 0
            && counts.get("tokens").copied().unwrap_or_default() > 0
            && counts.get("runs").copied().unwrap_or_default() > 0,
        "the load acknowledged no group, token or run: {counts:?}"
    );
    // The other way: a group of the test's own naming that no request
    // was sent for would be a row from nowhere.
    let groups = cluster.database().sql(&format!(
        "SELECT name FROM groups WHERE name LIKE '{prefix}-%'"
    ));
    for group in groups {
        let name = group["name"].as_str().unwrap();
        assert!(
            seen.sent_groups.contains(name),
            "the group {name} is in the database and no request was sent for it"
        );
    }
}

// ---------------------------------------------------------------------
// What a node believes, and what the database says.

/// The number of instances of the service that the node lists, as its
/// own dispatcher holds them.
fn listed_instances(cluster: &Cluster, node: usize, token: &str) -> Option<usize> {
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cluster.node(node).api().request(
            "GET",
            &format!("/api/v1/spaces/{SERVICE}/instances"),
            Some(token),
            None,
        )
    }))
    .ok()?;
    (reply.status == 200).then(|| reply.json()["items"].as_array().map_or(0, Vec::len))
}

/// Waits until each node's entries, leases and runs agree with the
/// database, for the nodes of `on`:
///
/// *   entries: the instances a node lists are as many as the database's
///     entries of its member, and every node holds one;
/// *   leases: every lease that has not run out names a member that is
///     not ended, and the janitor's lease is held;
/// *   runs: each run the database says is running names a member that
///     is not ended, and its job has a process on that node; no node has
///     the process of a job that the database holds for another.
fn agree(cluster: &Cluster, token: &str, on: &[usize], jobs: &[(&str, &Path)]) {
    eventually(
        "the entries of every node to agree with its instances",
        Duration::from_secs(120),
        || {
            let held = instances_by_node(cluster, SERVICE);
            on.iter()
                .all(|&index| {
                    let name = cluster.node(index).name();
                    let in_database = held.get(name).copied().unwrap_or(0);
                    in_database >= 1
                        && listed_instances(cluster, index, token)
                            == usize::try_from(in_database).ok()
                })
                .then_some(())
        },
    );
    eventually(
        "every lease to be held by a member that is not ended",
        Duration::from_secs(120),
        || {
            let leases = cluster.database().sql(
                "SELECT l.name, n.id AS member FROM leases l \
                 LEFT JOIN nodes n ON n.id = l.holder AND n.ended_at IS NULL \
                 WHERE l.expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
            );
            (leases.iter().any(|lease| lease["name"] == "janitor")
                && leases.iter().all(|lease| !lease["member"].is_null()))
            .then_some(())
        },
    );
    let live = members(cluster);
    for (space, lines) in jobs {
        let rows = cluster.database().sql(&format!(
            "SELECT r.id, r.node_id FROM runs r JOIN spaces s ON s.id = r.space_id \
             WHERE s.name = '{space}' AND r.finished_at IS NULL"
        ));
        let before = times_of(lines).len();
        for row in &rows {
            let holder = row["node_id"].as_str().unwrap();
            let node = live
                .iter()
                .find(|(_, id, _)| id == holder)
                .unwrap_or_else(|| panic!("the run {} names a member that is ended", row["id"]));
            let index = cluster
                .nodes()
                .iter()
                .position(|n| n.name() == node.0)
                .unwrap();
            assert!(
                !units_of(cluster.node(index), &["main.sh"]).is_empty(),
                "node {} holds the run {} of {space} in the database and runs nothing",
                node.0,
                row["id"]
            );
        }
        std::thread::sleep(Duration::from_secs(1));
        if !rows.is_empty() {
            assert!(
                times_of(lines).len() > before,
                "{space}: the database says a run goes on, and its job wrote nothing"
            );
        }
    }
}

/// The pass conditions of the 90-second line, for a database that was
/// gone or moved while `seen` was collected, from the members and the
/// units of the nodes before.
fn pass_conditions(
    cluster: &Cluster,
    seen: &Seen,
    members_before: &[(String, String, String)],
    units_before: &[BTreeSet<(u32, u64)>],
    units_during: &[BTreeSet<(u32, u64)>],
) {
    assert!(seen.asked > 100, "the visitors asked {} times", seen.asked);
    assert!(
        seen.failed.is_empty(),
        "{} of {} requests for the service failed: {:?}",
        seen.failed.len(),
        seen.asked,
        &seen.failed[..seen.failed.len().min(10)]
    );
    assert!(
        seen.not_ready.is_empty(),
        "a node did not answer /ready with 200: {:?}",
        seen.not_ready
    );
    assert_eq!(
        members(cluster),
        members_before,
        "a member changed: ended, or joined again under another id"
    );
    let gone = cluster
        .database()
        .sql("SELECT name FROM nodes WHERE state = 'gone'");
    assert!(gone.is_empty(), "members were declared gone: {gone:?}");
    assert_eq!(
        units_during, units_before,
        "an instance or a run was started or ended while the database was gone"
    );
}

/// Both jobs end: their holds are removed, and each run ends
/// `succeeded` with its lines written without a gap.
fn jobs_end(cluster: &Cluster, jobs: &[(&str, &Path, &Path)]) {
    for (_, _, hold) in jobs {
        std::fs::remove_file(hold).unwrap();
    }
    eventually("the runs to end", Duration::from_secs(120), || {
        cluster
            .database()
            .sql(&format!(
                "SELECT r.id FROM runs r JOIN spaces s ON s.id = r.space_id \
                 WHERE s.name IN ({}) AND r.finished_at IS NULL",
                jobs.iter()
                    .map(|(space, _, _)| format!("'{space}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .is_empty()
            .then_some(())
    });
    for (space, lines, _) in jobs {
        let runs = cluster.database().sql(&format!(
            "SELECT r.state, r.reason FROM runs r JOIN spaces s ON s.id = r.space_id \
             WHERE s.name = '{space}' AND r.trigger = 'api'"
        ));
        assert_eq!(runs.len(), 1, "{space}: {runs:?}");
        assert_eq!(runs[0]["state"], "succeeded", "{space}: {runs:?}");
        assert_eq!(ends_of(lines), 1, "{space} ended once");
        let gap = longest_gap(lines);
        assert!(gap < 3.0, "{space} wrote with a gap of {gap:.1} s");
    }
}

/// The load that the three tests share: the service with an instance on
/// every node, the quick job and two steady jobs running.
struct Fixtures {
    token: String,
    jobs: Vec<(&'static str, PathBuf, PathBuf)>,
}

fn fixtures(cluster: &Cluster, jobs: &[&'static str]) -> Fixtures {
    let token = started(cluster);
    deploy_service(cluster, "one");
    eventually(
        "an instance on every node",
        Duration::from_secs(180),
        || {
            let held = instances_by_node(cluster, SERVICE);
            (held.len() == NODES).then_some(())
        },
    );
    deploy_quick(cluster);
    let mut made = Vec::new();
    for (n, space) in jobs.iter().enumerate() {
        let (lines, hold) = deploy_steady(cluster, space);
        run_going(cluster, n % NODES, &token, space, &lines);
        made.push((*space, lines, hold));
    }
    Fixtures { token, jobs: made }
}

// ---------------------------------------------------------------------
// The lines.

/// [5.2e2, G-6] With the database restarted during a load test: after
/// it each node's entries, leases and runs agree with the database, no
/// acknowledged write is missing, and no member was ended.
#[test]
fn after_the_database_is_restarted_under_load_each_node_agrees_with_it() {
    let Some((cluster, _types)) = cluster_of("after_the_database_is_restarted_under_load", None)
    else {
        return;
    };
    let fixed = fixtures(&cluster, &["joba", "jobb"]);
    let all: Vec<usize> = (0..NODES).collect();
    let before = members(&cluster);
    let load = Load::start(&cluster, &fixed.token, &all, "restart");
    std::thread::sleep(Duration::from_secs(10));

    // The server is stopped in order and started again on its data.
    cluster.database().stop();
    std::thread::sleep(Duration::from_secs(5));
    cluster.database().start();
    std::thread::sleep(Duration::from_secs(25));

    let seen = load.stop();
    let jobs: Vec<(&str, &Path)> = fixed
        .jobs
        .iter()
        .map(|(space, lines, _)| (*space, lines.as_path()))
        .collect();
    agree(&cluster, &fixed.token, &all, &jobs);
    assert_eq!(members(&cluster), before, "a member changed");
    sweep(&cluster, &seen, "restart");
    let ends: Vec<(&str, &Path, &Path)> = fixed
        .jobs
        .iter()
        .map(|(space, lines, hold)| (*space, lines.as_path(), hold.as_path()))
        .collect();
    jobs_end(&cluster, &ends);
    // Whatever the restart did to the nodes, they still agree.
    agree(&cluster, &fixed.token, &all, &[]);
}

/// [5.2e2, G-6] With a primary that is stopped and a standby promoted,
/// the relays moved to it within 30 s, under load: the pass conditions of
/// the 90-second line hold; no member is `gone`; and, with synchronous
/// commit to the standby, no acknowledged write is missing, checked by a
/// sweep of every table's ids against the requests sent.
#[test]
fn a_failover_to_a_standby_loses_no_acknowledged_write_and_ends_no_member() {
    let Some((cluster, _types)) = cluster_of(
        "a_failover_to_a_standby_loses_no_acknowledged_write",
        Some(0),
    ) else {
        return;
    };
    let fixed = fixtures(&cluster, &["joba", "jobb"]);
    let all: Vec<usize> = (0..NODES).collect();
    cluster.database().add_standby(Duration::ZERO);
    let before = members(&cluster);
    let load = Load::start(&cluster, &fixed.token, &all, "failover");
    std::thread::sleep(Duration::from_secs(15));
    let units_before = stable_units(&cluster, &all);

    // The standby lags: for four seconds the log does not leave the first
    // server, and the nodes go on writing. With synchronous commit each of these writes
    // waits for it and is not acknowledged; with asynchronous commit it
    // would be acknowledged and lost with the first server.
    let began = Instant::now();
    cluster.database().lag_standby();
    std::thread::sleep(Duration::from_secs(4));
    cluster.database().crash();
    // Nobody is told; the operator needs a while to see it.
    std::thread::sleep(Duration::from_secs(11));
    let units_during = stable_units(&cluster, &all);
    cluster.database().promote();
    cluster.database().open_relays();
    let moved = began.elapsed();
    eprintln!("the relays were moved {moved:?} after the primary was stopped");
    assert!(
        moved <= Duration::from_secs(30),
        "the failover took {moved:?}"
    );
    std::thread::sleep(Duration::from_secs(30));
    let seen = load.stop();

    pass_conditions(&cluster, &seen, &before, &units_before, &units_during);
    sweep(&cluster, &seen, "failover");
    let jobs: Vec<(&str, &Path)> = fixed
        .jobs
        .iter()
        .map(|(space, lines, _)| (*space, lines.as_path()))
        .collect();
    agree(&cluster, &fixed.token, &all, &jobs);
    let ends: Vec<(&str, &Path, &Path)> = fixed
        .jobs
        .iter()
        .map(|(space, lines, hold)| (*space, lines.as_path(), hold.as_path()))
        .collect();
    jobs_end(&cluster, &ends);
    // A deployment succeeds afterwards.
    deploy_service(&cluster, "two");
    eventually(
        "the new version on every node",
        Duration::from_secs(120),
        || {
            all.iter()
                .all(|&index| visit_version(&cluster, index, &fixed.token, "two"))
                .then_some(())
        },
    );
}

fn visit_version(cluster: &Cluster, node: usize, token: &str, version: &str) -> bool {
    let node = cluster.node(node);
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        common::http(
            node.port(),
            "GET",
            &node.space_host(SERVICE),
            "/",
            &[("Authorization", &format!("Bearer {token}"))],
            None,
        )
    }));
    reply.is_ok_and(|reply| reply.status == 200 && reply.text().ends_with(version))
}

/// [5.2e2, G-6, C95, F16] The same failover to a server whose clock is
/// two minutes ahead, with one node stopped 20 s before it: the runs of
/// that node are not `lost` before the wait has passed on the test's own
/// clock, and are lost after it.
#[test]
fn after_a_failover_to_a_clock_two_minutes_ahead_a_stopped_nodes_runs_wait_their_time() {
    let test = "after_a_failover_to_a_clock_two_minutes_ahead";
    let Some((cluster, _types)) = cluster_of(test, Some(120)) else {
        return;
    };
    let token = started(&cluster);
    deploy_service(&cluster, "one");
    eventually(
        "an instance on every node",
        Duration::from_secs(180),
        || (instances_by_node(&cluster, SERVICE).len() == NODES).then_some(()),
    );
    deploy_quick(&cluster);
    let (lines, hold) = deploy_steady(&cluster, "stopped");
    // The node that holds the run is the one that is stopped.
    let (run, stopped) = run_going(&cluster, 1, &token, "stopped", &lines);
    let survivors: Vec<usize> = (0..NODES).filter(|n| *n != stopped).collect();
    let earlier = run_row(&cluster, &run)["node_id"]
        .as_str()
        .unwrap()
        .to_owned();
    cluster.database().add_standby(Duration::from_secs(120));
    let ahead = cluster.database().clock_ahead();
    assert!(
        ahead.abs() < 2.0,
        "the first server has the test's clock, not {ahead} s ahead"
    );
    let load = Load::start(&cluster, &token, &survivors, "ahead");

    cluster.node(stopped).power_off();
    let off = Instant::now();
    eprintln!("{test}: node {stopped} stopped");
    std::thread::sleep(Duration::from_secs(20));
    cluster.database().crash();
    std::thread::sleep(Duration::from_secs(5));
    cluster.database().promote();
    cluster.database().open_relays();
    let ahead = cluster.database().clock_ahead();
    eprintln!(
        "{test}: failed over {:?} after the stop; the server's clock is {ahead:.0} s ahead",
        off.elapsed()
    );
    assert!(
        (ahead - 120.0).abs() < 3.0,
        "the promoted server is {ahead} s ahead"
    );

    // The run is `running` until the wait has passed on the test's clock.
    let mut lost_after = None;
    while off.elapsed() < WAIT + Duration::from_secs(240) {
        let row = run_row(&cluster, &run);
        if row["state"] != "running" {
            assert_eq!(row["state"], "lost", "{row:?}");
            lost_after = Some(off.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let lost_after = lost_after.expect("the run was never recorded lost");
    eprintln!("{test}: the run was recorded lost {lost_after:?} after the node stopped");
    assert!(
        lost_after >= WAIT - Duration::from_secs(6),
        "the run of the stopped node was lost {lost_after:?} after it stopped, before the wait \
         of {WAIT:?} was over on the test's clock"
    );
    let seen = load.stop();
    let gone = cluster.database().sql(&format!(
        "SELECT state, ended_why FROM nodes WHERE id = '{earlier}'"
    ));
    assert_eq!(gone[0]["state"], "gone", "{gone:?}");
    let others: Vec<_> = members(&cluster)
        .into_iter()
        .filter(|(name, _, _)| name != cluster.node(stopped).name())
        .collect();
    // The members that still run stay active and are never declared
    // gone, whatever the new server's clock says: only the stopped node's
    // row is gone.
    assert_eq!(others.len(), NODES - 1, "{others:?}");
    assert!(
        others.iter().all(|(_, _, state)| state == "active"),
        "a surviving member is not active: {others:?}"
    );
    let gone = cluster
        .database()
        .sql("SELECT id FROM nodes WHERE state = 'gone'");
    assert!(
        gone.iter().all(|row| row["id"] == earlier.as_str()),
        "a member that still runs was declared gone: {gone:?}"
    );
    // Nothing acknowledged is missing across this failover either.
    sweep(&cluster, &seen, "ahead");
    let _ = hold;
}
