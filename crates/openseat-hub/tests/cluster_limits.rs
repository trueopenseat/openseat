//! A space's limits in a cluster (stage 5.2, piece 5.2c1): where the
//! instances of a space run among the nodes of one database, and that
//! its minimum and maximum hold for the cluster as a whole.
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `test-hooks`, the database of the harness, and Python at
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
    three_nodes_for(test, true)
}

/// [`three_nodes`]; with `without_deadline` false the nodes fail closed for
/// a space on one node on a backend that has no deadline, as a release does.
fn three_nodes_for(
    test: &str,
    without_deadline: bool,
) -> Option<(Cluster, String, tempfile::TempDir)> {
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
    if !without_deadline {
        for node in cluster.nodes() {
            node.set_env("OPENSEAT_TEST_ONE_NODE_WITHOUT_DEADLINE", "");
        }
    }
    // The comparison of every minute may fall in the middle of a rejoin:
    // here one does in each.
    for node in cluster.nodes() {
        node.set_env("OPENSEAT_TEST_COMPARE_AT_REJOIN", "1");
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
    answer_of(node, token).status
}

/// A request for the space to `node`, which is not one for a page: the
/// whole answer.
fn answer_of(node: &cluster::Node, token: &str) -> common::Reply {
    let bearer = format!("Bearer {token}");
    common::http(
        node.port(),
        "GET",
        &node.space_host(SPACE),
        "/",
        &[("Authorization", bearer.as_str())],
        None,
    )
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
    deploy_one_node_min(cluster, stamps, 1);
}

/// [`deploy_one_node`] with a minimum of `min` instances.
fn deploy_one_node_min(cluster: &Cluster, stamps: &std::path::Path, min: u32) {
    let deployed = write_and_deploy_one_node(cluster, stamps, min, "one");
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// The files of the one-node service, and the deploy's result as it is.
fn write_and_deploy_one_node(
    cluster: &Cluster,
    stamps: &std::path::Path,
    min: u32,
    nodes: &str,
) -> common::Ran {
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
             [capacity]\nmin_instances = {min}\nmax_instances = 1\nnodes = \"{nodes}\"\n"
        ),
    )
    .unwrap();
    cluster.cli("admin", Some(&dir), &["deploy"], None)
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
/// The old instance's last line comes before the new one's first. The new
/// holder then answers for the space, and the node that did not get it
/// answers `503` with the new holder's name.
///
/// What this proves and what it does not: the process backend has no
/// moving deadline, so what ends the old instance here is the power-off,
/// which kills every process of the node. The test shows the timing of the
/// janitor's wait, the freeing of the holder and the take-over by another
/// node; that the host stops an instance of a space on one node at its
/// deadline when only the Hub dies is shown by the fake-backend tests of
/// the deployer and, on a booted host, by `e2e_systemd` and the helper's
/// host tests.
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
    let last_old = lines.iter().rfind(|l| l.1 == old).unwrap().0;
    let first_new = lines.iter().find(|l| l.1 != old).unwrap().0;
    assert!(last_old < first_new, "the two instances overlapped");
    let new = holder_of_space(&cluster).expect("the space has a holder again");
    // Either of the others may be the one: each waits a random time before
    // it asks for the place of the minimum.
    let (holders, rest): (Vec<usize>, Vec<usize>) = others
        .iter()
        .partition(|index| cluster.node(**index).name() == new);
    assert_eq!((holders.len(), rest.len()), (1, 1), "{new}");
    // The new holder serves the space from its first line on. The other
    // node does not, and says who does (C98).
    let served = answer_of(cluster.node(holders[0]), &token);
    assert_eq!(served.status, 200, "{}", served.text());
    // It believes what its last claim said for two seconds, so if it asked
    // just before the space was freed it names the earlier holder until then.
    let earlier = cluster.node(held).name();
    let asked = Instant::now();
    loop {
        let elsewhere = answer_of(cluster.node(rest[0]), &token);
        assert_eq!(elsewhere.status, 503, "{}", elsewhere.text());
        assert_eq!(elsewhere.json()["code"], "node.space_elsewhere");
        let named = elsewhere.header("X-Openseat-Held-By");
        if named == Some(new.as_str()) {
            break;
        }
        assert_eq!(named, Some(earlier), "{:?}", elsewhere.headers);
        assert!(
            asked.elapsed() < Duration::from_secs(4),
            "the earlier holder is still named after {:?}",
            asked.elapsed()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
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
    let last_old = lines.iter().rfind(|l| l.1 == old).unwrap().0;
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

/// [5.2d3, H2] The holder is frozen beyond the wait with a minimum of 0
/// instances and nobody asks for the space: the janitor frees the holder
/// and it stays empty. Woken, the old node must still stop its instance of
/// the space (nobody holds it, and it is on one node), before its new
/// member is `active`.
#[test]
fn a_frozen_holder_of_an_empty_space_stops_its_instance_when_it_wakes() {
    let test = "a_frozen_holder_of_an_empty_space_stops_its_instance";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    deploy_one_node_min(&cluster, &stamps, 0);
    // The first request starts it, at the node the space is asked at.
    eventually("the space to answer", Duration::from_secs(120), || {
        ask(cluster.node(0), &token) == 200
    });
    // Its place has the space's newest number, as that of any instance that
    // ran for some seconds: what the woken node claims for it is granted
    // then, and must not keep it.
    eventually(
        "the place to have the space's number",
        Duration::from_secs(60),
        || {
            let behind = cluster.database().sql(&format!(
                "SELECT p.wanted FROM space_placement p JOIN spaces s ON s.id = p.space_id \
                 WHERE s.name = '{SPACE}' AND NOT EXISTS (SELECT 1 FROM placement_entries e \
                 WHERE e.space_id = p.space_id AND e.wanted = p.wanted AND e.count > 0)"
            ));
            behind.is_empty()
        },
    );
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
    eventually("the holder to be freed", Duration::from_secs(360), || {
        freed_events(&cluster) > 0
    });
    assert!(
        frozen.elapsed() >= WAIT - Duration::from_secs(6),
        "freed after {:?}, before the wait",
        frozen.elapsed()
    );
    // Nobody asked: the holder is empty and no other node runs the space.
    assert!(holder_of_space(&cluster).is_none());
    assert!(stamps_of(&stamps).iter().all(|(_, pid)| *pid == old));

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
    let last_old = lines.iter().rfind(|l| l.1 == old).unwrap().0;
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

/// The space with no minimum, started by a request at the first node, and
/// the index of its holder with the process id of its instance.
fn one_instance_by_request(
    cluster: &Cluster,
    token: &str,
    stamps: &std::path::Path,
) -> (usize, u32) {
    deploy_one_node_min(cluster, stamps, 0);
    eventually("the space to answer", Duration::from_secs(120), || {
        ask(cluster.node(0), token) == 200
    });
    // As in the test above: a claim for it would be granted.
    eventually(
        "the place to have the space's number",
        Duration::from_secs(60),
        || {
            let behind = cluster.database().sql(&format!(
                "SELECT p.wanted FROM space_placement p JOIN spaces s ON s.id = p.space_id \
                 WHERE s.name = '{SPACE}' AND NOT EXISTS (SELECT 1 FROM placement_entries e \
                 WHERE e.space_id = p.space_id AND e.wanted = p.wanted AND e.count > 0)"
            ));
            behind.is_empty()
        },
    );
    let held = holder_index(cluster, stamps);
    (held, stamps_of(stamps).last().unwrap().1)
}

/// [5.2d3, C75, C95] The Hub of the holder ends and its instance runs on,
/// with no deadline here. The wait passes, the space is freed and nobody
/// takes it. The Hub is started again: it stops the instance it finds
/// before it serves, and does not become the holder by it. The next
/// request starts a new one.
#[test]
fn a_hub_started_after_its_space_was_freed_stops_the_instance_it_finds() {
    let test = "a_hub_started_after_its_space_was_freed_stops";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let (held, old) = one_instance_by_request(&cluster, &token, &stamps);
    let node = cluster.node(held);
    node.kill_hub();
    eventually("the holder to be freed", Duration::from_secs(360), || {
        freed_events(&cluster) > 0
    });
    assert!(holder_of_space(&cluster).is_none());
    let before = now_epoch();
    assert!(
        before - stamps_of(&stamps).last().unwrap().0 <= 5.0,
        "the instance did not outlive its Hub: this test shows nothing"
    );

    node.start();
    let serving_at = now_epoch();
    std::thread::sleep(Duration::from_secs(10));
    let last_old = stamps_of(&stamps)
        .iter()
        .rfind(|line| line.1 == old)
        .unwrap()
        .0;
    assert!(
        last_old <= serving_at,
        "the old instance wrote {} s after its Hub served again",
        last_old - serving_at
    );
    assert!(
        holder_of_space(&cluster).is_none(),
        "the node holds the space by what it found"
    );
    eventually("the space to answer", Duration::from_secs(120), || {
        ask(node, &token) == 200
    });
    assert_ne!(stamps_of(&stamps).last().unwrap().1, old);
}

/// [G-6, C75] An ordinary restart of the holder, by a clean stop and after
/// a crash, frees nothing: the instance of the space on one node goes on,
/// and none is started beside it.
#[test]
fn an_ordinary_restart_of_the_holder_keeps_the_instance_of_a_space_on_one_node() {
    let test = "an_ordinary_restart_of_the_holder_keeps_the_instance";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let (held, old) = one_instance_by_request(&cluster, &token, &stamps);
    let node = cluster.node(held);
    for crash in [false, true] {
        if crash {
            node.kill_hub();
        } else {
            node.stop_clean();
        }
        node.start();
        let serving_at = now_epoch();
        std::thread::sleep(Duration::from_secs(10));
        let lines = stamps_of(&stamps);
        assert!(lines.iter().all(|line| line.1 == old), "crash: {crash}");
        assert!(lines.last().unwrap().0 > serving_at + 5.0, "crash: {crash}");
        assert_eq!(holder_of_space(&cluster).as_deref(), Some(node.name()));
        assert_eq!(ask(node, &token), 200, "crash: {crash}");
    }
    assert_eq!(freed_events(&cluster), 0);
}

/// Whether the node's live member holds the space.
fn held_by_the_live_member(cluster: &Cluster, name: &str) -> bool {
    !cluster
        .database()
        .sql(&format!(
            "SELECT n.id FROM space_placement p JOIN nodes n ON n.id = p.holder \
             JOIN spaces s ON s.id = p.space_id \
             WHERE s.name = '{SPACE}' AND n.name = '{name}' AND n.state = 'active'"
        ))
        .is_empty()
}

/// Waits until every member of the node is gone and cleaned: its places
/// are given up, and its spaces are not freed yet.
fn until_cleaned(cluster: &Cluster, name: &str) {
    eventually(
        "the member to be gone and cleaned",
        Duration::from_secs(120),
        || {
            cluster
                .database()
                .sql(&format!(
                    "SELECT id FROM nodes WHERE name = '{name}' AND cleaned_at IS NULL"
                ))
                .is_empty()
        },
    );
    assert_eq!(freed_events(cluster), 0, "the wait was over already");
}

/// The instance `old` runs on, alone, for ten seconds from now, and the
/// node's live member holds the space.
fn kept(cluster: &Cluster, node: &cluster::Node, stamps: &std::path::Path, old: u32) {
    let from = now_epoch();
    std::thread::sleep(Duration::from_secs(10));
    let lines = stamps_of(stamps);
    assert!(
        lines.last().unwrap().0 > from + 5.0,
        "the instance was stopped"
    );
    assert!(
        lines.iter().all(|line| line.1 == old),
        "another was started"
    );
    assert!(held_by_the_live_member(cluster, node.name()));
    assert_eq!(freed_events(cluster), 0);
}

/// [C100, C75] The holder's Hub is away for longer than
/// `cluster.node_timeout` and its member is declared gone; the wait is not
/// over. Started again, the Hub takes its spaces back and keeps the
/// instance, also once the wait of the earlier member is over.
#[test]
fn a_hub_started_within_the_wait_takes_its_space_back_and_keeps_the_instance() {
    let test = "a_hub_started_within_the_wait_takes_its_space_back";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let (held, old) = one_instance_by_request(&cluster, &token, &stamps);
    let node = cluster.node(held);
    let away = Instant::now();
    node.kill_hub();
    until_cleaned(&cluster, node.name());
    node.start();
    kept(&cluster, node, &stamps, old);
    assert_eq!(ask(node, &token), 200);
    // The janitor frees nothing of what was taken back.
    std::thread::sleep((WAIT + Duration::from_secs(40)).saturating_sub(away.elapsed()));
    kept(&cluster, node, &stamps, old);
}

/// [C100, C111] The same for a Hub that was stopped in order for longer
/// than `cluster.node_timeout`, as a slow upgrade does: its member left
/// with an instance running, and the janitor cleaned it meanwhile.
#[test]
fn an_orderly_stop_within_the_wait_keeps_the_instance_as_a_crash_does() {
    let test = "an_orderly_stop_within_the_wait_keeps_the_instance";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let (held, old) = one_instance_by_request(&cluster, &token, &stamps);
    let node = cluster.node(held);
    node.stop_clean();
    until_cleaned(&cluster, node.name());
    let ended = cluster.database().sql(&format!(
        "SELECT state, ended_why FROM nodes WHERE name = '{}'",
        node.name()
    ));
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert_eq!(ended[0]["state"], "left", "{ended:?}");
    assert_eq!(ended[0]["ended_why"], "stopped_running", "{ended:?}");
    node.start();
    kept(&cluster, node, &stamps, old);
    assert_eq!(ask(node, &token), 200);
}

/// [C92, C75] The same for a node that was frozen and wakes within the
/// wait: it rejoins, and keeps the instance.
#[test]
fn a_frozen_holder_that_wakes_within_the_wait_keeps_its_instance() {
    let test = "a_frozen_holder_that_wakes_within_the_wait_keeps";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let (held, old) = one_instance_by_request(&cluster, &token, &stamps);
    let node = cluster.node(held);
    node.freeze(cluster::Freeze::WithUnits);
    until_cleaned(&cluster, node.name());
    node.wake();
    eventually("the node to rejoin", Duration::from_secs(60), || {
        !cluster
            .database()
            .sql(&format!(
                "SELECT id FROM nodes WHERE name = '{}' AND state = 'active'",
                node.name()
            ))
            .is_empty()
    });
    kept(&cluster, node, &stamps, old);
    assert_eq!(ask(node, &token), 200);
}

/// [C100, C91] The wait is not over and the deadline is: the Hub takes its
/// space back, and stops the instance, which a backend that has deadlines
/// would have stopped.
#[test]
fn an_instance_past_its_deadline_is_not_kept_with_the_space_taken_back() {
    let test = "an_instance_past_its_deadline_is_not_kept";
    let Some((cluster, token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let (held, old) = one_instance_by_request(&cluster, &token, &stamps);
    let node = cluster.node(held);
    node.kill_hub();
    std::thread::sleep(Duration::from_secs(125));
    until_cleaned(&cluster, node.name());
    node.start();
    let serving_at = now_epoch();
    assert!(held_by_the_live_member(&cluster, node.name()));
    assert_eq!(freed_events(&cluster), 0);
    std::thread::sleep(Duration::from_secs(5));
    let last_old = stamps_of(&stamps)
        .iter()
        .rfind(|line| line.1 == old)
        .unwrap()
        .0;
    assert!(
        last_old <= serving_at,
        "the old instance wrote {} s after its Hub served again",
        last_old - serving_at
    );
    eventually("the space to answer", Duration::from_secs(60), || {
        ask(node, &token) == 200
    });
}

/// [5.2d3, M-1] The holder's node has a spec that says `"any"`, nobody
/// holds the space, and the space's setting in the database became `"one"`
/// while the node was frozen: the node cannot trust its own copy of the
/// spec. Woken, it reads the setting from the database and stops its
/// instance before its new member is `active`.
#[test]
fn a_woken_node_with_a_stale_any_spec_stops_its_instance_of_a_space_now_on_one_node() {
    let test = "a_woken_node_with_a_stale_any_spec_stops_its_instance";
    let Some((cluster, _token, _types)) = three_nodes(test) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    let deployed = write_and_deploy_one_node(&cluster, &stamps, 1, "any");
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    eventually("the space to run", Duration::from_secs(120), || {
        !stamps_of(&stamps).is_empty()
    });
    let old = stamps_of(&stamps).last().unwrap().1;
    // The node that runs it: the one with a place of the space.
    let (name, earlier) = {
        let mut found = None;
        eventually("a place of the space", Duration::from_secs(60), || {
            found = cluster
                .database()
                .sql(&format!(
                    "SELECT n.name AS name, n.id AS id FROM placement_entries e \
                     JOIN nodes n ON n.id = e.owner_id JOIN spaces s ON s.id = e.space_id \
                     WHERE s.name = '{SPACE}' AND e.count > 0 AND n.state = 'active'"
                ))
                .first()
                .map(|row| {
                    (
                        row["name"].as_str().unwrap().to_owned(),
                        row["id"].as_str().unwrap().to_owned(),
                    )
                });
            found.is_some()
        });
        found.unwrap()
    };
    let node = (0..NODES)
        .map(|index| cluster.node(index))
        .find(|node| node.name() == name)
        .unwrap();
    assert!(holder_of_space(&cluster).is_none(), "any: nobody holds it");

    node.freeze(cluster::Freeze::WithUnits);
    let frozen = Instant::now();
    // Set to one in the database, as another node's change would.
    cluster.database().sql(&format!(
        "UPDATE spaces SET settings = jsonb_set(settings::jsonb, '{{capacity,nodes}}', \
         '\"one\"')::text WHERE name = '{SPACE}'"
    ));
    eventually(
        "the node to be declared gone",
        Duration::from_secs(360),
        || {
            cluster
                .database()
                .sql(&format!(
                    "SELECT id FROM nodes WHERE id = '{earlier}' AND state = 'active'"
                ))
                .is_empty()
        },
    );
    assert!(frozen.elapsed() > Duration::from_secs(1));
    // Once the setting is "one", the poll of another node names the node
    // that has the instance, the frozen one, as the holder. That one would
    // take the space back and keep its instance, rightly (C100). Here
    // nobody holds the space when the node wakes, or another node does.
    cluster.database().sql(&format!(
        "UPDATE space_placement SET holder = NULL WHERE holder = '{earlier}'"
    ));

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
    let last_old = lines.iter().rfind(|l| l.1 == old).unwrap().0;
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

/// [5.2d3, C141(1), H1] Nodes that fail closed (as a release's do) never
/// run a space on one node on the process backend, which has no deadline:
/// no instance starts on any node, no place is claimed, no node holds the
/// space, and killing a node's Hub changes nothing. So the space cannot be
/// served from two nodes after a Hub dies alone.
#[test]
fn a_backend_without_a_deadline_serves_a_space_on_one_node_from_no_node() {
    let test = "a_backend_without_a_deadline_serves_a_space";
    let Some((cluster, token, _types)) = three_nodes_for(test, false) else {
        return;
    };
    let stamps = cluster.dir().join("stamps.txt");
    // The deployment cannot make an instance ready: it fails.
    let deployed = write_and_deploy_one_node(&cluster, &stamps, 1, "one");
    assert_ne!(deployed.code, 0, "{}", deployed.all());
    std::thread::sleep(Duration::from_secs(45));
    for index in 0..NODES {
        assert_ne!(
            ask(cluster.node(index), &token),
            200,
            "node {index} served it"
        );
    }
    assert!(stamps_of(&stamps).is_empty(), "an instance ran");
    assert!(
        holder_of_space(&cluster).is_none(),
        "a node holds the space"
    );
    assert!(all_places(&cluster) == 0, "{:?}", places(&cluster));
    cluster.node(0).kill_hub();
    std::thread::sleep(Duration::from_secs(10));
    assert!(stamps_of(&stamps).is_empty());
    assert_ne!(ask(cluster.node(1), &token), 200);
}
