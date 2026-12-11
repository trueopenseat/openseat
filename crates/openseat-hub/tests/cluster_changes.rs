//! Changes in a cluster (stage 5.2, piece 5.2c2): a change of version
//! under load, a secret changed on one node, and a user's own instance
//! on one node.
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `cluster-preview`, as a build without it
//! admits one member (C90), the database of the harness, and Python at
//! `/usr/local/bin/python3`. Without them each test writes one line and
//! passes. The space is a service of an operator's content type with a
//! `python_uv` environment, as the planner demands of a service (a
//! `pyproject.toml` and a `uv.lock`): a small server of Python's own
//! library on the socket the Hub names. It holds each request for half a
//! second, and answers with the version marker beside it and the value of
//! the environment variable `API_KEY`.

#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const NODES: usize = 3;
const SPACE: &str = "changing";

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

const SERVER: &str = r#"import http.server, os, socketserver, sys, time

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        time.sleep(0.5)
        here = os.path.dirname(os.path.abspath(__file__))
        with open(os.path.join(here, "version.txt")) as marker:
            version = marker.read().strip()
        body = (version + " " + os.environ.get("API_KEY", "-")).encode()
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
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The directory of the space's project.
fn project(cluster: &Cluster) -> PathBuf {
    cluster.dir().join("projects").join(SPACE)
}

/// The service, deployed through the first node with the capacity given
/// and the version marker `version`. `per_user`: one instance for each
/// signed-in user.
fn deploy(cluster: &Cluster, min: u32, max: u32, version: &str, per_user: bool) {
    let dir = project(cluster);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("serve.py"), SERVER).unwrap();
    std::fs::write(dir.join("version.txt"), version).unwrap();
    std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
    std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
    let identity = if per_user {
        "\n[session]\nidentity = \"start\"\n"
    } else {
        ""
    };
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n[space]\nname = \"{SPACE}\"\ntype = \"plainsocket\"\n\
             {identity}\n[capacity]\nmin_instances = {min}\nmax_instances = {max}\n"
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

/// The entries of the space that are of another number than its row's:
/// instances of a spec that is no longer the space's.
fn places_behind(cluster: &Cluster) -> i64 {
    cluster.database().sql(&format!(
        "SELECT count(*) AS n FROM placement_entries e \
         JOIN spaces s ON s.id = e.space_id \
         JOIN space_placement p ON p.space_id = s.id \
         WHERE s.name = '{SPACE}' AND e.wanted <> p.wanted"
    ))[0]["n"]
        .as_i64()
        .unwrap()
}

/// A request for the space to `node`: its status and its body.
fn ask(node: &cluster::Node, token: &str) -> (u16, String) {
    let bearer = format!("Bearer {token}");
    let answer = common::http(
        node.port(),
        "GET",
        &node.space_host(SPACE),
        "/",
        &[("Authorization", bearer.as_str())],
        None,
    );
    (
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    )
}

/// Visitors at the nodes: `each` threads for each node, each asking its
/// node for the space until [`Load::stop`].
struct Load {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Load {
    fn start(cluster: &Cluster, token: &str, each: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for node in cluster.nodes() {
            let (port, host) = (node.port(), node.space_host(SPACE));
            let bearer = format!("Bearer {token}");
            for _ in 0..each {
                let (stop, host, bearer) = (Arc::clone(&stop), host.clone(), bearer.clone());
                threads.push(std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        let _ = common::http(
                            port,
                            "GET",
                            &host,
                            "/",
                            &[("Authorization", bearer.as_str())],
                            None,
                        );
                    }
                }));
            }
        }
        Self { stop, threads }
    }

    fn stop(self) {
        self.stop.store(true, Ordering::SeqCst);
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

/// [5.2c2] A change of version of a space with `max_instances = 4` under
/// visitors at all three nodes: the entries never sum to more than eight
/// while it is under way, and to no more than four afterwards.
#[test]
fn a_change_of_version_under_load_never_passes_twice_the_maximum() {
    let Some((cluster, token, _types)) = three_nodes("a_change_of_version_under_load") else {
        return;
    };
    deploy(&cluster, 4, 4, "one", false);
    let load = Load::start(&cluster, &token, 4);
    eventually(
        "four places among the nodes",
        Duration::from_secs(120),
        || all_places(&cluster) == 4,
    );
    // The second version goes out through the first node while the
    // visitors come.
    let dir = project(&cluster);
    std::fs::write(dir.join("version.txt"), "two").unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    let changed = Instant::now();
    let mut behind = true;
    while changed.elapsed() < Duration::from_secs(120) {
        let held = all_places(&cluster);
        assert!(
            held <= 8,
            "the entries passed twice the maximum: {:?}",
            places(&cluster)
        );
        behind = places_behind(&cluster) > 0;
        if !behind && held <= 4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !behind,
        "instances of the first version were still held after two minutes: {:?}",
        places(&cluster)
    );
    assert!(all_places(&cluster) <= 4, "{:?}", places(&cluster));
    load.stop();
    // Every node serves the second version.
    for index in 0..NODES {
        eventually(
            "the second version to answer on the node",
            Duration::from_secs(60),
            || ask(cluster.node(index), &token).1.starts_with("two "),
        );
    }
    assert!(all_places(&cluster) <= 4, "{:?}", places(&cluster));
}

/// [5.2c2] A secret changed through one node is in the new instances of
/// every node within ten seconds.
#[test]
fn a_secret_changed_on_one_node_is_in_new_instances_on_every_node_within_ten_seconds() {
    let Some((cluster, token, _types)) = three_nodes("a_secret_changed_on_one_node") else {
        return;
    };
    deploy(&cluster, 3, 3, "one", false);
    // An instance on every node, which answers without the secret.
    for index in 0..NODES {
        let mut last = (0, String::new());
        let started = Instant::now();
        while last.1 != "one -" {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "timed out waiting for an instance on node {index}: the last answer was {} {:?}; \
                 places: {:?}",
                last.0,
                last.1.chars().take(200).collect::<String>(),
                places(&cluster)
            );
            last = ask(cluster.node(index), &token);
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    let set = cluster.cli(
        "admin",
        None,
        &["secrets", "set", "API_KEY", "--space", SPACE],
        Some("s3cr3t-value"),
    );
    assert_eq!(set.code, 0, "{}", set.all());
    let changed = Instant::now();
    for index in 0..NODES {
        eventually(
            "the new secret in a new instance of the node",
            Duration::from_secs(10).saturating_sub(changed.elapsed()),
            || ask(cluster.node(index), &token).1 == "one s3cr3t-value",
        );
    }
}

/// [5.2c2] A per-user space: the user's request at a second node is
/// answered `503` `node.session_elsewhere`, and one instance exists for
/// that user.
#[test]
fn a_user_s_own_instance_is_on_one_node_and_a_second_node_says_where() {
    let Some((cluster, token, _types)) = three_nodes("a_user_s_own_instance") else {
        return;
    };
    deploy(&cluster, 0, 4, "one", true);
    // The user opens the space at the first node.
    eventually(
        "the user's instance on the first node",
        Duration::from_secs(120),
        || ask(cluster.node(0), &token).1 == "one -",
    );
    // The same user arrives at the second node: the starting page
    // first, then `node.session_elsewhere`.
    eventually(
        "the second node to say where the session is",
        Duration::from_secs(30),
        || {
            ask(cluster.node(1), &token)
                .1
                .contains("node.session_elsewhere")
        },
    );
    let (status, body) = ask(cluster.node(1), &token);
    assert_eq!(status, 503, "{body}");
    // One instance exists for that user: one row among the nodes, on the
    // first node, and one start of an instance of the space.
    let rows = cluster.database().sql(&format!(
        "SELECT n.name AS node FROM bound_instances b \
         JOIN spaces s ON s.id = b.space_id \
         JOIN nodes n ON n.id = b.node_id \
         WHERE s.name = '{SPACE}'"
    ));
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["node"].as_str(), Some(cluster.node(0).name()));
    let starts = cluster.database().sql(&format!(
        "SELECT count(*) AS n FROM events e JOIN spaces s ON s.id = e.space_id \
         WHERE s.name = '{SPACE}' AND e.kind = 'instance.starting'"
    ));
    assert_eq!(starts[0]["n"].as_i64(), Some(1));
    // The first node goes on serving the user.
    assert_eq!(ask(cluster.node(0), &token).1, "one -");
}

/// [5.2c3, C75] A space changed to `capacity.nodes = "one"` while three
/// nodes hold instances of it: within two minutes the entries are of one
/// member, the one the change named, and the space has a holder.
#[test]
fn a_space_changed_to_one_node_is_on_one_node_within_two_minutes() {
    let Some((cluster, _token, _types)) = three_nodes("a_space_changed_to_one_node") else {
        return;
    };
    deploy(&cluster, 3, 3, "one", false);
    eventually(
        "three places held by at least two nodes",
        Duration::from_secs(120),
        || all_places(&cluster) == 3 && places(&cluster).len() >= 2,
    );
    let dir = project(&cluster);
    let file = dir.join("openseat.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        text.replace("[capacity]\n", "[capacity]\nnodes = \"one\"\n"),
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    let changed = Instant::now();
    eventually(
        "the entries to be of one member",
        Duration::from_secs(120),
        || places(&cluster).len() <= 1 && places_behind(&cluster) == 0,
    );
    assert!(changed.elapsed() < Duration::from_secs(120));
    let holder = cluster.database().sql(&format!(
        "SELECT n.name AS node FROM space_placement p \
         JOIN spaces s ON s.id = p.space_id \
         JOIN nodes n ON n.id = p.holder WHERE s.name = '{SPACE}'"
    ));
    assert_eq!(holder.len(), 1, "the space has no holder");
    let held = holder[0]["node"].as_str().unwrap();
    assert!(
        places(&cluster).keys().all(|node| node == held),
        "{:?} against the holder {held}",
        places(&cluster)
    );
}

/// [C159] A reload of definition files that were changed on every node
/// goes through the route this way: refused at first (no other node has
/// the new files), allowed with `first`, which records its event, and then
/// allowed at the next node, which matches the first.
#[test]
fn a_rolling_reload_of_the_definitions_goes_first_and_then_matches() {
    let Some((cluster, token, types)) = three_nodes("a_rolling_reload_of_the_definitions") else {
        return;
    };
    let path = types.path().join("plainsocket.star");
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("\n# a new line in the definition\n");
    std::fs::write(&path, text).unwrap();
    let reload = |node: usize, query: &str| {
        cluster.node(node).api().request(
            "POST",
            &format!("/api/v1/content-types/reload{query}"),
            Some(&token),
            None,
        )
    };
    let events = |kind: &str| -> i64 {
        cluster
            .database()
            .sql(&format!(
                "SELECT count(*) AS n FROM events WHERE kind = '{kind}'"
            ))
            .first()
            .and_then(|row| row["n"].as_i64())
            .unwrap_or(0)
    };
    // No other node has the new files: refused, and nothing is recorded.
    let refused = reload(0, "");
    assert_ne!(refused.status, 200, "{}", refused.text());
    assert!(
        refused.text().contains("node.mismatch"),
        "{}",
        refused.text()
    );
    assert!(refused.text().contains("--first"), "{}", refused.text());
    assert_eq!(events("content_types.reload_first"), 0);
    // Still refused at the second node: the first has not reloaded.
    assert_ne!(reload(1, "").status, 200);
    // The first node goes with `first`.
    let first = reload(0, "?first=true");
    assert_eq!(first.status, 200, "{}", first.text());
    eventually(
        "the event of the first reload",
        Duration::from_secs(20),
        || events("content_types.reload_first") == 1,
    );
    // The others now match the first, with no `first`.
    for node in 1..NODES {
        let plain = reload(node, "");
        assert_eq!(plain.status, 200, "node {node}: {}", plain.text());
    }
    // And the first, asked again with the same files, goes on too.
    assert_eq!(reload(0, "").status, 200);
    assert_eq!(events("content_types.reload_first"), 1);
}
