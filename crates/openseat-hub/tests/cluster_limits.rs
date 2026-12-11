//! A space's limits in a cluster (stage 5.2, piece 5.2c1): where the
//! instances of a space run among the nodes of one database, and that
//! its minimum and maximum hold for the cluster as a whole.
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `cluster-preview`, as a build without it
//! admits one member (C90), the database of the harness, and Python at
//! `/usr/local/bin/python3`. Without them each test writes one line and
//! passes. The space is a service of an operator's content type with a
//! `python_uv` environment, as the planner demands of a service (a
//! `pyproject.toml` and a `uv.lock`): a small server of Python's own
//! library on the socket the Hub names.

#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const NODES: usize = 3;
const SPACE: &str = "limited";

/// A node silent for 25 s may be declared gone.
const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";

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
        defaults = capacity(slots_per_instance = 4),
    )
"#;

/// The project of the service: no dependency, so the lock needs no
/// index (a service plan must have an environment).
const PYPROJECT: &str = "[project]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                         requires-python = \">=3.9\"\ndependencies = []\n";

const LOCK: &str = "version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n\n\
                    [[package]]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                    source = { virtual = \".\" }\n";

const SERVER: &str = r#"import http.server, socketserver, sys

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

Server(sys.argv[1], Handler).serve_forever()
"#;

/// Three nodes with the short `[cluster]` times and a directory of
/// content types, all started; `None` where the test cannot run. The
/// directory of types is returned to be kept for the test's length.
fn three_nodes(test: &str) -> Option<(Cluster, String, tempfile::TempDir)> {
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return None;
    }
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return None;
    }
    if !std::path::Path::new("/usr/local/bin/python3").exists() {
        eprintln!("skipped: {test}: no Python at /usr/local/bin/python3");
        return None;
    }
    let own = NodeOptions {
        pid_namespace: false,
        runtime_dir: RuntimeDir::Own,
    };
    let cluster = Cluster::start(ClusterOptions {
        nodes: NODES,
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
    let token = cluster.first_admin(0);
    for index in 1..NODES {
        cluster.node(index).start();
    }
    Some((cluster, token, types))
}

fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// The service, deployed through the first node with the capacity given.
fn deploy(cluster: &Cluster, min: u32, max: u32) {
    let dir: PathBuf = cluster.dir().join("projects").join(SPACE);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("serve.py"), SERVER).unwrap();
    std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
    std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n[space]\nname = \"{SPACE}\"\ntype = \"plainsocket\"\n\
             [capacity]\nmin_instances = {min}\nmax_instances = {max}\n"
        ),
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// The places of the space that members which are not ended hold, by
/// node name.
fn places(cluster: &Cluster) -> BTreeMap<String, i64> {
    cluster
        .database()
        .sql(&format!(
            "SELECT n.name AS node, sum(e.count) AS places \
             FROM placement_entries e \
             JOIN nodes n ON n.id = e.owner_id AND n.ended_at IS NULL \
             JOIN spaces s ON s.id = e.space_id \
             WHERE s.name = '{SPACE}' GROUP BY n.name"
        ))
        .into_iter()
        .map(|row| {
            (
                row["node"].as_str().unwrap().to_owned(),
                row["places"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn all_places(cluster: &Cluster) -> i64 {
    places(cluster).values().sum()
}

/// A request for the space to `node`: its status.
fn ask(node: &cluster::Node, token: &str) -> u16 {
    let bearer = format!("Bearer {token}");
    common::http(
        node.port(),
        "GET",
        &node.space_host(SPACE),
        "/",
        &[("Authorization", bearer.as_str())],
        None,
    )
    .status
}

/// [5.2c1] Three nodes, a space with `min_instances = 3`: after one node
/// is stopped, requests to the other two never fail, and within 60
/// seconds three instances exist among the members.
#[test]
fn after_a_node_is_stopped_the_others_make_up_the_minimum() {
    let Some((cluster, token, _types)) = three_nodes("after_a_node_is_stopped") else {
        return;
    };
    deploy(&cluster, 3, 6);
    eventually(
        "three places among the nodes",
        Duration::from_secs(120),
        || all_places(&cluster) == 3,
    );
    // Never more than the maximum, and no more than the minimum while
    // nothing asks for more.
    assert_eq!(all_places(&cluster), 3, "{:?}", places(&cluster));

    cluster.node(2).stop_clean();
    let stopped = Instant::now();
    let mut asked = 0;
    loop {
        for index in 0..2 {
            let status = ask(cluster.node(index), &token);
            assert_eq!(status, 200, "a request to node {index} failed");
            asked += 1;
        }
        let held = places(&cluster);
        if all_places(&cluster) == 3 && !held.contains_key(cluster.node(2).name()) {
            break;
        }
        assert!(
            stopped.elapsed() < Duration::from_secs(60),
            "three places were not held by the two nodes within 60 s: {held:?} \
             after {asked} requests"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// [5.2c1] A node that was cut off from the database, declared gone and
/// reconnected rejoins; the instance it still runs has no place when the
/// others made up the maximum meanwhile, and is stopped with the event
/// `space.over_limit`.
#[test]
fn a_node_that_rejoins_keeps_only_the_instances_there_is_room_for() {
    let Some((cluster, token, _types)) = three_nodes("a_node_that_rejoins_keeps") else {
        return;
    };
    // The minimum is the maximum, so the others make up what was lost.
    deploy(&cluster, 3, 3);
    eventually(
        "three places among the nodes",
        Duration::from_secs(120),
        || all_places(&cluster) == 3,
    );
    // Each node waits a random time before it starts for the minimum, so
    // which nodes hold the three places is not known: the node that is
    // cut off is one that holds a place, and the test never skips.
    let held = places(&cluster);
    let cut = (0..NODES)
        .find(|index| held.contains_key(cluster.node(*index).name()))
        .unwrap_or_else(|| panic!("no node holds a place: {held:?}"));
    let name = cluster.node(cut).name().to_owned();
    cluster.node(cut).cut_database();
    // Declared gone by the janitor after the node timeout, and the
    // others start what is missing.
    eventually(
        "the others to hold three places without the cut node",
        Duration::from_secs(150),
        || {
            let held = places(&cluster);
            !held.contains_key(&name) && held.values().sum::<i64>() == 3
        },
    );
    cluster.node(cut).reconnect_database();
    eventually(
        "the node that rejoined to stop what has no place",
        Duration::from_secs(120),
        || {
            let over = cluster.database().sql(&format!(
                "SELECT e.id FROM events e JOIN spaces s ON s.id = e.space_id \
                 WHERE s.name = '{SPACE}' AND e.kind = 'space.over_limit'"
            ));
            !over.is_empty()
        },
    );
    // The two other nodes hold the three places at the end: a rejoin
    // that took their places off would show here. Every node that holds
    // a place of the space has an instance that answers. What a node
    // that holds none answers at the cluster's maximum is not asked
    // here.
    assert_eq!(all_places(&cluster), 3, "{:?}", places(&cluster));
    let held = places(&cluster);
    for index in 0..NODES {
        if held.contains_key(cluster.node(index).name()) {
            eventually(
                "a node that holds a place to answer",
                Duration::from_secs(30),
                || ask(cluster.node(index), &token) == 200,
            );
        }
    }
}

// ---------------------------------------------------------------------
// A space on one node whose holder is lost (stage 5.2, piece 5.2d3).

/// The wait of §4 at a grace of two minutes: the grace, ten seconds and
/// the larger of 30 s and a tenth of the grace.
const WAIT: Duration = Duration::from_secs(160);

/// A service that writes the time and its process id to a file every
/// second, as a fixture that writes the owner of its host-wide lock
/// does: two instances going at once would interleave their ids.
const STAMPING_SERVER: &str = r#"import http.server, os, socketserver, sys, threading, time

STAMPS = "@STAMPS@"

def stamp():
    while True:
        with open(STAMPS, "a") as out:
            out.write("%.3f %d\n" % (time.time(), os.getpid()))
        time.sleep(1)

threading.Thread(target=stamp, daemon=True).start()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

Server(sys.argv[1], Handler).serve_forever()
"#;

/// The service on one node, one instance, which writes `stamps`.
fn deploy_one_node(cluster: &Cluster, stamps: &std::path::Path) {
    let dir: PathBuf = cluster.dir().join("projects").join(SPACE);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("serve.py"),
        STAMPING_SERVER.replace("@STAMPS@", &stamps.display().to_string()),
    )
    .unwrap();
    std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
    std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n[space]\nname = \"{SPACE}\"\ntype = \"plainsocket\"\n\
             [capacity]\nmin_instances = 1\nmax_instances = 1\nnodes = \"one\"\n"
        ),
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// The lines of the stamps: the time and the process id.
fn stamps_of(stamps: &std::path::Path) -> Vec<(f64, u32)> {
    std::fs::read_to_string(stamps)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (time, pid) = line.split_once(' ')?;
            Some((time.parse().ok()?, pid.parse().ok()?))
        })
        .collect()
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// The name of the member that holds the space, if one does.
fn holder_of_space(cluster: &Cluster) -> Option<String> {
    cluster
        .database()
        .sql(&format!(
            "SELECT n.name AS node FROM space_placement p \
             JOIN spaces s ON s.id = p.space_id \
             JOIN nodes n ON n.id = p.holder WHERE s.name = '{SPACE}'"
        ))
        .first()
        .and_then(|row| row["node"].as_str().map(str::to_owned))
}

fn freed_events(cluster: &Cluster) -> usize {
    cluster
        .database()
        .sql("SELECT id FROM events WHERE kind = 'space.holder_freed'")
        .len()
}

/// Waits until the space holds an instance and returns the holder's index.
fn holder_index(cluster: &Cluster, stamps: &std::path::Path) -> usize {
    eventually("the space to run", Duration::from_secs(120), || {
        !stamps_of(stamps).is_empty()
    });
    let name = holder_of_space(cluster).expect("the space has a holder");
    (0..NODES)
        .find(|index| cluster.node(*index).name() == name)
        .unwrap()
}

/// [5.2d3, C95, C112] The holder of a space on one node is powered off.
/// No other node starts the space before the wait has passed, the janitor
/// frees the space, and another node starts it within 15 s after that.
/// The old instance's last line comes before the new one's first.
#[test]
fn a_space_on_one_node_is_taken_over_after_the_wait_and_not_before() {
    let test = "a_space_on_one_node_is_taken_over_after_the_wait";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    deploy_one_node(&cluster, &stamps);
    let held = holder_index(&cluster, &stamps);
    let old = stamps_of(&stamps).last().unwrap().1;

    cluster.node(held).power_off();
    let off = Instant::now();
    let others: Vec<usize> = (0..NODES).filter(|index| *index != held).collect();
    let mut freed_at = None;
    eventually(
        "another node to start the space",
        Duration::from_secs(360),
        || {
            if freed_at.is_none() && freed_events(&cluster) > 0 {
                freed_at = Some(Instant::now());
            }
            stamps_of(&stamps).iter().any(|(_, pid)| *pid != old)
        },
    );
    let started = off.elapsed();
    eprintln!("{test}: started {started:?} after the power-off");
    assert!(
        started >= WAIT - Duration::from_secs(6),
        "another node started the space after {started:?}, before the wait"
    );
    let freed_at = freed_at.expect("the event space.holder_freed was recorded");
    assert!(
        freed_at.elapsed() <= Duration::from_secs(15) + Duration::from_secs(1),
        "the take-over came {:?} after the holder was freed",
        freed_at.elapsed()
    );
    let lines = stamps_of(&stamps);
    let last_old = lines.iter().filter(|l| l.1 == old).last().unwrap().0;
    let first_new = lines.iter().find(|l| l.1 != old).unwrap().0;
    assert!(last_old < first_new, "the two instances overlapped");
    let new = holder_of_space(&cluster).expect("the space has a holder again");
    assert!(
        others
            .iter()
            .any(|index| cluster.node(*index).name() == new),
        "{new}"
    );
    assert_eq!(ask(cluster.node(others[0]), &token), 200);
}

/// [5.2d3, C95, C92] The holder is frozen with what it started, beyond
/// the wait: another node takes the space. Woken, the old node stops its
/// instance within 15 s and before its new member is `active`; the
/// old instance's lines stop with the wake.
#[test]
fn a_frozen_holder_stops_its_instance_when_it_wakes_beyond_the_wait() {
    let test = "a_frozen_holder_stops_its_instance_when_it_wakes";
    let Some((cluster, _token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    deploy_one_node(&cluster, &stamps);
    let held = holder_index(&cluster, &stamps);
    let old = stamps_of(&stamps).last().unwrap().1;
    let node = cluster.node(held);
    let earlier = cluster
        .database()
        .sql(&format!(
            "SELECT id FROM nodes WHERE name = '{}' AND state = 'active'",
            node.name()
        ))
        .first()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .expect("the holder's member");

    node.freeze(cluster::Freeze::WithUnits);
    let frozen = Instant::now();
    eventually(
        "another node to start the space",
        Duration::from_secs(360),
        || stamps_of(&stamps).iter().any(|(_, pid)| *pid != old),
    );
    assert!(
        frozen.elapsed() >= WAIT - Duration::from_secs(6),
        "taken over after {:?}, before the wait",
        frozen.elapsed()
    );
    assert!(freed_events(&cluster) > 0);

    node.wake();
    let woken_at = now_epoch();
    let mut active_at = 0.0;
    eventually("the node to rejoin", Duration::from_secs(90), || {
        let member = cluster.database().sql(&format!(
            "SELECT id FROM nodes WHERE name = '{}' AND state = 'active' AND id <> '{earlier}'",
            node.name()
        ));
        if member.is_empty() {
            return false;
        }
        active_at = now_epoch();
        true
    });
    std::thread::sleep(Duration::from_secs(5));
    let lines = stamps_of(&stamps);
    let last_old = lines.iter().filter(|l| l.1 == old).last().unwrap().0;
    assert!(
        last_old <= active_at,
        "the old instance wrote {} s after the new member was active",
        last_old - active_at
    );
    assert!(
        last_old - woken_at <= 15.0,
        "the old instance wrote for {} s after the wake",
        last_old - woken_at
    );
}
