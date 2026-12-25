//! Readiness and draining (stage 5.2, piece 5.2e1): what `/ready` and
//! `/serving` answer, and what a node does from `openseat admin nodes
//! drain` to its stop (C80, C105, C109, C117(4), C157, C162).
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`; the browsers
//! come through the harness's balancer, which keeps a browser on a node by
//! a cookie and treats `404` on `/ready` as "keep your browsers, send no
//! new ones". They need a build with the feature `test-hooks`, as a
//! build without it admits one member (C90), the database of the harness,
//! and Python at `/usr/local/bin/python3`. Without them each test writes
//! one line and passes.
//!
//! The space is a service of an operator's content type with a
//! `python_uv` environment, as the planner demands of a service: a small
//! server of Python's own library on the socket the Hub names. It answers
//! `GET` with its process number and speaks WebSocket at `/ws`, echoing
//! each message with its process number before it, so a test can tell
//! which instance answered.

#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/draining.rs"]
mod draining;
#[path = "common/types_dir.rs"]
mod types_dir;

use cluster::balancer::{Balancer, Browser, Socket, Standing};
use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use draining::{
    READY, SERVING, drain_command, eventually, instances_by_node, lease_holder, listed_node,
    rows_of, status,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A node silent for 25 s may be declared gone.
const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\nbalancer_cookie = \"openseat_node\"\n";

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
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 50),
    )
"#;

const PYPROJECT: &str = "[project]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                         requires-python = \">=3.9\"\ndependencies = []\n";

const LOCK: &str = "version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n\n\
                    [[package]]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                    source = { virtual = \".\" }\n";

/// `GET /` answers `pid=<process number>`; `/ws` echoes `<pid>:<text>`.
const SERVER: &str = r#"import base64, hashlib, http.server, os, socketserver, struct, sys

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
PID = str(os.getpid())

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        if self.headers.get("Upgrade", "").lower() == "websocket":
            return self.websocket()
        body = ("pid=" + PID).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def frame(self, opcode, payload):
        n = len(payload)
        if n < 126:
            head = bytes([0x80 | opcode, n])
        elif n < 65536:
            head = bytes([0x80 | opcode, 126]) + struct.pack(">H", n)
        else:
            head = bytes([0x80 | opcode, 127]) + struct.pack(">Q", n)
        self.wfile.write(head + payload)
        self.wfile.flush()

    def websocket(self):
        key = self.headers["Sec-WebSocket-Key"]
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.close_connection = True
        read = self.rfile.read
        while True:
            head = read(2)
            if len(head) < 2:
                return
            opcode = head[0] & 15
            n = head[1] & 127
            if n == 126:
                n = struct.unpack(">H", read(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", read(8))[0]
            mask = read(4) if head[1] & 128 else b"\0\0\0\0"
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(read(n)))
            if opcode == 8:
                self.frame(8, b"")
                return
            if opcode == 9:
                self.frame(10, data)
            elif opcode == 1:
                self.frame(1, (PID + ":" + data.decode()).encode())

    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

Server(sys.argv[1], Handler).serve_forever()
"#;

// ---------------------------------------------------------------------
// The cluster.

/// `nodes` nodes with the `[cluster]` times, a directory of content types
/// and, with `extra`, more configuration; none is started. `None` where
/// the test cannot run. `own_database`: the server is the harness's own,
/// which a test can stop.
fn cluster_of(
    test: &str,
    nodes: usize,
    balancer: bool,
    own_database: bool,
    extra: &str,
) -> Option<(Cluster, tempfile::TempDir)> {
    if !cluster::can_run(
        test,
        Needs {
            given_database: !own_database,
            own_database,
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
        nodes,
        balancer,
        own_database,
        start: StartNodes::None,
        node_options: (0..nodes)
            .map(|index| (index, own))
            .collect::<BTreeMap<_, _>>(),
        ..ClusterOptions::default()
    });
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
                "{config}{CLUSTER}{extra}\n[content_types]\ndir = \"{}\"\n",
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
    for index in 1..cluster.nodes().len() {
        cluster.node(index).start();
    }
    token
}

fn project_of(cluster: &Cluster, name: &str) -> PathBuf {
    cluster.dir().join("projects").join(name)
}

/// The service `name`, deployed through the first node.
fn deploy(cluster: &Cluster, name: &str, min: u32, max: u32) {
    deploy_on(cluster, name, min, max, "");
}

/// [`deploy`] with `capacity.nodes` set when `nodes` is not empty.
fn deploy_on(cluster: &Cluster, name: &str, min: u32, max: u32, nodes: &str) {
    let dir = project_of(cluster, name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("serve.py"), SERVER).unwrap();
    std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
    std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        format!(
            "schema_version = 1\n[space]\nname = \"{name}\"\ntype = \"plainsocket\"\n\n\
             [capacity]\nmin_instances = {min}\nmax_instances = {max}\n{}",
            if nodes.is_empty() {
                String::new()
            } else {
                format!("nodes = \"{nodes}\"\n")
            }
        ),
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
}

/// The address of the space `name` as a browser names it at the
/// balancer.
fn at_balancer(cluster: &Cluster, name: &str) -> String {
    let own = cluster.node(0).space_host(name);
    let (host, _) = own.rsplit_once(':').unwrap();
    format!("{host}:{}", cluster.balancer().port())
}

// ---------------------------------------------------------------------
// The lines.

/// [5.2e1] A draining node answers `404` on `/ready` and `200` on
/// `/serving` within 6 seconds of the command, starts nothing, gives up
/// its leases, and reports empty when it has no instance, run or build;
/// its instance goes once the others have replaced it. The other nodes
/// answer `200` on both throughout. A drain is not undone: stopped empty,
/// the row is `left`, and the next start is a new, active member.
#[test]
fn a_draining_node_answers_404_and_200_starts_nothing_and_reports_empty() {
    let Some((cluster, _types)) =
        cluster_of("a_draining_node_answers_404_and_200", 3, false, false, "")
    else {
        return;
    };
    let token = started(&cluster);
    for node in 0..3 {
        assert_eq!(status(&cluster, node, READY), Some(200), "node {node}");
        assert_eq!(status(&cluster, node, SERVING), Some(200), "node {node}");
    }
    // A minimum of three: the nodes hold one each in the end, and each
    // that drains is replaced before it stops its own.
    deploy(&cluster, "drained", 3, 4);
    deploy(&cluster, "second", 0, 2);
    let janitor = eventually("the janitor's lease", Duration::from_secs(60), || {
        lease_holder(&cluster, "janitor")
    });
    let drained = cluster
        .nodes()
        .iter()
        .position(|node| node.name() == janitor)
        .unwrap();
    let name = janitor.clone();
    eventually(
        "the node to hold an instance of the space",
        Duration::from_secs(150),
        || {
            instances_by_node(&cluster, "drained")
                .get(&name)
                .copied()
                .filter(|count| *count > 0)
        },
    );
    let at_first = instances_by_node(&cluster, "drained")[&name];

    // The command, and the answers within six seconds.
    let began = Instant::now();
    let ran = drain_command(&cluster, &name, None);
    assert_eq!(ran.code, 0, "{}", ran.all());
    eventually("404 and 200 within 6 s", Duration::from_secs(6), || {
        (status(&cluster, drained, READY) == Some(404)
            && status(&cluster, drained, SERVING) == Some(200))
        .then_some(())
    });
    assert!(
        began.elapsed() <= Duration::from_secs(6),
        "the answers changed after {:?}",
        began.elapsed()
    );
    for node in (0..3).filter(|node| *node != drained) {
        assert_eq!(status(&cluster, node, READY), Some(200), "node {node}");
        assert_eq!(status(&cluster, node, SERVING), Some(200), "node {node}");
    }
    let shown = listed_node(&cluster, &name).expect("the node is listed");
    assert_eq!(shown["state"], "draining", "{shown}");
    // Asked again, the command answers as the node stands.
    let again = drain_command(&cluster, &name, None);
    assert_eq!(again.code, 0, "{}", again.all());

    // It starts nothing: a space it has no instance of is not started
    // for a request, and its count never rises.
    let host = cluster.node(drained).space_host("second");
    let bearer = format!("Bearer {token}");
    let asked = common::http(
        cluster.node(drained).port(),
        "GET",
        &host,
        "/",
        &[("Authorization", bearer.as_str())],
        None,
    );
    assert_ne!(asked.status, 200, "{}", asked.text());
    assert_eq!(asked.status, 503, "{}", asked.text());
    assert!(
        !instances_by_node(&cluster, "second").contains_key(&name),
        "a draining node started an instance"
    );

    // It gives up its leases, and holds none again.
    eventually(
        "another node to hold the janitor's lease",
        Duration::from_secs(40),
        || lease_holder(&cluster, "janitor").filter(|holder| *holder != name),
    );

    // None of the cluster's leases is its own, and it takes none again.
    for lease in ["scheduler", "janitor", "retention"] {
        assert_ne!(
            lease_holder(&cluster, lease).as_deref(),
            Some(name.as_str()),
            "the draining node holds `{lease}`"
        );
    }

    // Its instance stays until the others hold the minimum without it,
    // and goes then; the count never rises meanwhile.
    let began = Instant::now();
    let mut peak = at_first;
    let gone_when = loop {
        let counts = instances_by_node(&cluster, "drained");
        let own = counts.get(&name).copied().unwrap_or(0);
        peak = peak.max(own);
        let others: i64 = counts
            .iter()
            .filter(|(node, _)| **node != name)
            .map(|(_, count)| *count)
            .sum();
        if own == 0 {
            break others;
        }
        assert!(
            began.elapsed() < Duration::from_secs(120),
            "the draining node still holds {own} instances; the others hold {others}"
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(peak, at_first, "the draining node's count rose");
    assert!(
        gone_when >= 3,
        "its instance went with {gone_when} held by the others: the minimum is three"
    );
    assert!(
        lease_holder(&cluster, "janitor").is_none_or(|holder| holder != name),
        "the draining node holds a lease again"
    );

    // Empty: no instance, run or build.
    let node = eventually("the node to report empty", Duration::from_secs(30), || {
        listed_node(&cluster, &name).filter(|node| node["empty"] == true)
    });
    assert_eq!(node["state"], "draining", "{node}");
    assert_eq!(status(&cluster, drained, READY), Some(404));
    assert_eq!(status(&cluster, drained, SERVING), Some(200));

    // Stopped with nothing left: `left`. Its next start is a new, active
    // member; there is no way back for the row that drained.
    cluster.node(drained).stop_clean();
    let rows = rows_of(&cluster, &name);
    assert_eq!(
        rows.last().unwrap(),
        &("left".to_owned(), Some("stopped".to_owned())),
        "{rows:?}"
    );
    cluster.node(drained).start();
    eventually("a new active member", Duration::from_secs(60), || {
        let rows = rows_of(&cluster, &name);
        (rows.len() >= 2 && rows.last().is_some_and(|row| row.0 == "active")).then_some(())
    });
    let rows = rows_of(&cluster, &name);
    assert_eq!(rows[rows.len() - 2].0, "left", "{rows:?}");
    assert_eq!(status(&cluster, drained, READY), Some(200));
    assert_eq!(status(&cluster, drained, SERVING), Some(200));
}

/// [5.2e1] A node that is not active answers `503` on both addresses;
/// the drain of such a node, and of a node that does not exist, is
/// refused.
#[test]
fn a_node_that_is_not_active_answers_503_on_both_and_cannot_be_drained() {
    let Some((cluster, _types)) = cluster_of("a_node_that_is_not_active", 2, false, false, "")
    else {
        return;
    };
    // The second node waits for the confirmation: it stays `joining`.
    let token = cluster.first_admin_unconfirmed(0);
    cluster.node(1).launch();
    let state_of = || -> Option<String> {
        cluster
            .database()
            .sql("SELECT state FROM nodes WHERE name = 'n1' AND ended_at IS NULL")
            .first()
            .and_then(|row| row["state"].as_str().map(str::to_owned))
    };
    eventually("the second node to join", Duration::from_secs(120), || {
        state_of().map(|_| ())
    });
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(state_of().as_deref(), Some("joining"));
    // A joining node does not serve: it listens only once it is active,
    // so it answers `503` or nothing, never `200`.
    for path in [READY, SERVING] {
        assert!(
            matches!(status(&cluster, 1, path), None | Some(503)),
            "a joining node answered {:?} on {path}",
            status(&cluster, 1, path)
        );
    }
    assert_eq!(status(&cluster, 0, READY), Some(200));
    assert_eq!(status(&cluster, 0, SERVING), Some(200));

    // A drain is refused for a node that is not active, and for a name
    // that is no node.
    let api = cluster.node(0).api();
    let joining = api.request(
        "POST",
        "/api/v1/admin/nodes/n1/drain",
        Some(&token),
        Some("{}"),
    );
    assert_eq!(joining.status, 409, "{}", joining.text());
    assert_eq!(joining.json()["code"], "node.not_drainable");
    let unknown = api.request(
        "POST",
        "/api/v1/admin/nodes/nowhere/drain",
        Some(&token),
        Some("{}"),
    );
    assert_eq!(unknown.status, 404, "{}", unknown.text());
    let refused = drain_command(&cluster, "n1", None);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("node.not_drainable"),
        "{}",
        refused.all()
    );
    // Nobody drains without a sign-in (`server.nodes.manage`).
    let nobody = api.request("POST", "/api/v1/admin/nodes/n0/drain", None, Some("{}"));
    assert!(matches!(nobody.status, 401 | 403), "{}", nobody.text());
    assert_eq!(status(&cluster, 0, READY), Some(200));

    // The only active node is not drained: nothing would serve (M2).
    let last = api.request(
        "POST",
        "/api/v1/admin/nodes/n0/drain",
        Some(&token),
        Some("{}"),
    );
    assert_eq!(last.status, 409, "{}", last.text());
    assert_eq!(last.json()["code"], "node.not_drainable");
    assert!(last.text().contains("only active"), "{}", last.text());
    let last = drain_command(&cluster, "n0", None);
    assert_ne!(last.code, 0, "{}", last.all());
    assert!(last.all().contains("only active"), "{}", last.all());
    assert_eq!(status(&cluster, 0, READY), Some(200));

    // Confirmed, it is active, and answers `200` on both.
    let confirmed = cluster.cli("admin", None, &["admin", "nodes", "confirm", "--yes"], None);
    assert_eq!(confirmed.code, 0, "{}", confirmed.all());
    eventually(
        "the second node to be active",
        Duration::from_secs(60),
        || (state_of().as_deref() == Some("active")).then_some(()),
    );
    eventually("200 on both", Duration::from_secs(30), || {
        (status(&cluster, 1, READY) == Some(200) && status(&cluster, 1, SERVING) == Some(200))
            .then_some(())
    });
}

/// What one browser saw while its node drained.
#[derive(Default)]
struct Saw {
    rounds: u32,
    wrong: Vec<String>,
}

/// One browser's life during a drain: a request and a message on its
/// WebSocket every 0.3 s, each answered by the instance and the node it
/// began with, until `stop`.
fn browse(
    balancer: &Balancer,
    mut browser: Browser,
    mut socket: Socket,
    home: usize,
    pid: &str,
    token: &str,
    stop: &AtomicBool,
) -> Saw {
    let bearer = format!("Bearer {token}");
    let mut saw = Saw::default();
    while !stop.load(Ordering::SeqCst) {
        let reply = browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
        let text = reply.text();
        if reply.status != 200 || text != format!("pid={pid}") {
            saw.wrong
                .push(format!("round {}: {} {text}", saw.rounds, reply.status));
        }
        if balancer.node_of(&browser) != Some(home) {
            saw.wrong.push(format!(
                "round {}: the browser is at node {:?}, not {home}",
                saw.rounds,
                balancer.node_of(&browser)
            ));
        }
        let message = format!("m{}", saw.rounds);
        match socket
            .try_send(&message)
            .and_then(|()| socket.try_receive(Duration::from_secs(5)))
        {
            Ok(echo) if echo == format!("{pid}:{message}") => {}
            Ok(echo) => saw.wrong.push(format!("round {}: echo {echo}", saw.rounds)),
            Err(why) => {
                saw.wrong
                    .push(format!("round {}: the WebSocket: {why}", saw.rounds));
                break;
            }
        }
        saw.rounds += 1;
        std::thread::sleep(Duration::from_millis(300));
    }
    saw
}

/// [5.2e1] Behind the harness's balancer, with six browsers holding a
/// WebSocket and sending a request every 0.3 s: during a drain no browser
/// of the draining node is answered by another node and no WebSocket
/// closes until its instance is stopped as idle; 30 of 30 new browsers go
/// elsewhere.
#[test]
fn six_browsers_with_a_websocket_stay_on_a_draining_node_and_thirty_new_ones_go_elsewhere() {
    let Some((cluster, _types)) = cluster_of("six_browsers_with_a_websocket", 3, true, false, "")
    else {
        return;
    };
    let token = started(&cluster);
    deploy(&cluster, "chat", 0, 3);
    let balancer = cluster.balancer();
    balancer.wait_for("every node in", Duration::from_secs(30), |view| {
        (0..3).all(|node| view.standing(node) == Standing::In)
    });
    let host = at_balancer(&cluster, "chat");
    let bearer = format!("Bearer {token}");

    // Six browsers, each with a WebSocket.
    let mut browsers = Vec::new();
    for number in 0..6 {
        let mut browser = balancer.browser_at(&host);
        let began = Instant::now();
        let reply = loop {
            let reply = browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
            if reply.status == 200 || began.elapsed() > Duration::from_secs(120) {
                break reply;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        assert_eq!(reply.status, 200, "browser {number}: {}", reply.text());
        let pid = reply.text().trim_start_matches("pid=").to_owned();
        let home = balancer
            .node_of(&browser)
            .unwrap_or_else(|| panic!("browser {number} has no node"));
        let socket = browser.websocket_with("/ws", &[("Authorization", bearer.as_str())]);
        browsers.push((browser, socket, home, pid));
    }
    let mut at = [0_usize; 3];
    for (_, _, home, _) in &browsers {
        at[*home] += 1;
    }
    // At least two of six browsers are at one node.
    let drained = (0..3).max_by_key(|node| at[*node]).unwrap();
    assert!(at[drained] >= 2, "the browsers are at {at:?}");
    let name = cluster.node(drained).name().to_owned();

    let stop = AtomicBool::new(false);
    let saws = std::thread::scope(|scope| {
        let handles: Vec<_> = browsers
            .into_iter()
            .map(|(browser, socket, home, pid)| {
                let (stop, token) = (&stop, token.as_str());
                scope.spawn(move || {
                    let saw = browse(balancer, browser, socket, home, &pid, token, stop);
                    (home, saw)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs(3));
        let ran = drain_command(&cluster, &name, None);
        assert_eq!(ran.code, 0, "{}", ran.all());
        balancer.wait_for(
            "the draining node to keep its browsers",
            Duration::from_secs(30),
            |view| view.standing(drained) == Standing::Kept,
        );
        // Thirty new browsers: none at the draining node.
        for number in 0..30 {
            let mut browser = balancer.browser_at(&host);
            let began = Instant::now();
            let reply = loop {
                let reply =
                    browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
                if reply.status == 200 || began.elapsed() > Duration::from_secs(60) {
                    break reply;
                }
                std::thread::sleep(Duration::from_millis(250));
            };
            assert_eq!(reply.status, 200, "new browser {number}: {}", reply.text());
            let node = balancer.node_of(&browser).expect("a node");
            assert_ne!(
                node, drained,
                "new browser {number} went to the draining node"
            );
        }
        // The browsers of the draining node go on for a while longer:
        // its instance is not idle, and is not stopped.
        for _ in 0..40 {
            let counts = instances_by_node(&cluster, "chat");
            assert!(
                counts.get(&name).copied().unwrap_or(0) >= 1,
                "the draining node's instance was stopped with its browsers on it: {counts:?}"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        stop.store(true, Ordering::SeqCst);
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a browser's thread ends"))
            .collect::<Vec<_>>()
    });
    for (home, saw) in &saws {
        assert!(
            saw.rounds >= 10,
            "a browser at node {home} made {} rounds",
            saw.rounds
        );
        assert!(
            saw.wrong.is_empty(),
            "a browser at node {home} was not answered by its own node's instance: {:?}",
            saw.wrong
        );
    }
    assert!(saws.iter().any(|(home, _)| *home == drained));

    // The browsers are gone, their WebSockets with them: the instance is
    // idle, is stopped, and the node reports empty.
    eventually(
        "the draining node's instance to be stopped as idle",
        Duration::from_secs(90),
        || (!instances_by_node(&cluster, "chat").contains_key(&name)).then_some(()),
    );
    eventually("the node to report empty", Duration::from_secs(30), || {
        listed_node(&cluster, &name).filter(|node| node["empty"] == true)
    });
}

/// [5.2e1] With `--deadline 30s` what is left is stopped at 30 s and the
/// node reports empty; stopped, its row is `left`, and its next start is
/// a new active member.
#[test]
fn with_a_deadline_of_thirty_seconds_what_is_left_is_stopped_at_thirty_seconds() {
    let Some((cluster, _types)) =
        cluster_of("with_a_deadline_of_thirty_seconds", 2, true, false, "")
    else {
        return;
    };
    let token = started(&cluster);
    deploy(&cluster, "chat", 0, 2);
    let balancer = cluster.balancer();
    balancer.wait_for("every node in", Duration::from_secs(30), |view| {
        (0..2).all(|node| view.standing(node) == Standing::In)
    });
    let host = at_balancer(&cluster, "chat");
    let bearer = format!("Bearer {token}");
    // A browser with a WebSocket at node 1: it keeps the instance busy
    // for ever.
    let (browser, mut socket) = loop {
        let mut browser = balancer.browser_at(&host);
        let began = Instant::now();
        let reply = loop {
            let reply = browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
            if reply.status == 200 || began.elapsed() > Duration::from_secs(120) {
                break reply;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        assert_eq!(reply.status, 200, "{}", reply.text());
        if balancer.node_of(&browser) == Some(1) {
            let socket = browser.websocket_with("/ws", &[("Authorization", bearer.as_str())]);
            break (browser, socket);
        }
    };
    let _browser = browser;
    let name = cluster.node(1).name().to_owned();
    eventually(
        "the instance to be counted",
        Duration::from_secs(30),
        || instances_by_node(&cluster, "chat").get(&name).map(|_| ()),
    );

    let began = Instant::now();
    let ran = drain_command(&cluster, &name, Some("30s"));
    assert_eq!(ran.code, 0, "{}", ran.all());
    let shown = listed_node(&cluster, &name).expect("listed");
    assert!(shown["drain_deadline"].is_string(), "{shown}");
    // Twenty seconds in: still there, its WebSocket open.
    std::thread::sleep(Duration::from_secs(20).saturating_sub(began.elapsed()));
    socket.send("still");
    let echo = socket.receive(Duration::from_secs(5));
    assert!(echo.ends_with(":still"), "{echo}");
    assert!(instances_by_node(&cluster, "chat").contains_key(&name));
    assert_ne!(
        listed_node(&cluster, &name).unwrap()["empty"],
        true,
        "the node is not empty with a WebSocket open"
    );
    // At the deadline the WebSocket is closed, the instance stopped.
    assert!(
        socket.closed_within(
            Duration::from_secs(30).saturating_sub(began.elapsed()) + Duration::from_secs(15)
        ),
        "the WebSocket was still open 45 s after the command"
    );
    let closed_after = began.elapsed();
    assert!(
        closed_after >= Duration::from_secs(25),
        "stopped after {closed_after:?}, before the deadline"
    );
    eventually("the node to report empty", Duration::from_secs(30), || {
        listed_node(&cluster, &name).filter(|node| node["empty"] == true)
    });
    assert!(!instances_by_node(&cluster, "chat").contains_key(&name));

    cluster.node(1).stop_clean();
    let rows = rows_of(&cluster, &name);
    assert_eq!(
        rows.last().unwrap(),
        &("left".to_owned(), Some("stopped".to_owned())),
        "{rows:?}"
    );
    cluster.node(1).start();
    eventually("a new active member", Duration::from_secs(60), || {
        let rows = rows_of(&cluster, &name);
        (rows.len() == 2 && rows[1].0 == "active").then_some(())
    });
    assert_eq!(status(&cluster, 1, READY), Some(200));
}

/// [5.2e1] With the database stopped for longer than `access.max_stale`:
/// `/ready` and `/serving` answer `503` on every node, a draining one
/// too; with the database back, they answer as before.
#[test]
fn with_the_database_gone_for_longer_than_max_stale_both_answer_503_on_every_node() {
    let Some((cluster, _types)) = cluster_of(
        "with_the_database_gone_for_longer_than_max_stale",
        3,
        false,
        true,
        "\n[access]\ncache_ttl = \"2s\"\nmax_stale = \"5s\"\n",
    ) else {
        return;
    };
    started(&cluster);
    let drained = 2;
    let name = cluster.node(drained).name().to_owned();
    let ran = drain_command(&cluster, &name, None);
    assert_eq!(ran.code, 0, "{}", ran.all());
    eventually("the drain to show", Duration::from_secs(10), || {
        (status(&cluster, drained, READY) == Some(404)).then_some(())
    });

    cluster.database().stop();
    eventually(
        "503 on both, on every node",
        Duration::from_secs(20),
        || {
            (0..3)
                .all(|node| {
                    status(&cluster, node, READY) == Some(503)
                        && status(&cluster, node, SERVING) == Some(503)
                })
                .then_some(())
        },
    );
    cluster.database().start();
    eventually("the answers as before", Duration::from_secs(90), || {
        (status(&cluster, 0, READY) == Some(200)
            && status(&cluster, 1, SERVING) == Some(200)
            && status(&cluster, drained, READY) == Some(404)
            && status(&cluster, drained, SERVING) == Some(200))
        .then_some(())
    });
}

/// A node drains, without a deadline, with the one instance of a space
/// whose minimum and maximum are one: another node starts the replacement
/// beside it, and the instance goes only then.
#[test]
fn a_space_whose_minimum_is_its_maximum_is_replaced_in_a_drain() {
    let Some((cluster, _types)) =
        cluster_of("a_space_whose_minimum_is_its_maximum", 2, false, false, "")
    else {
        return;
    };
    started(&cluster);
    deploy(&cluster, "single", 1, 1);
    let first = eventually("the instance", Duration::from_secs(150), || {
        let counts = instances_by_node(&cluster, "single");
        counts.into_iter().find(|(_, count)| *count > 0)
    })
    .0;
    let ran = drain_command(&cluster, &first, None);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let counts = eventually("the replacement", Duration::from_secs(120), || {
        let counts = instances_by_node(&cluster, "single");
        assert!(
            counts.values().sum::<i64>() > 0,
            "the instance went with none in its place"
        );
        (!counts.contains_key(&first)).then_some(counts)
    });
    assert_eq!(counts.values().sum::<i64>(), 1, "{counts:?}");
    eventually("the node to report empty", Duration::from_secs(60), || {
        listed_node(&cluster, &first).filter(|node| node["empty"] == true)
    });
}

/// [5.2e1, H1] A node that holds a space kept on one node, with a minimum
/// of one, drains without a deadline: its instance is retired once idle
/// though no other node can claim the space while it holds it, the holder
/// is freed with its last place, the node reports empty, and another node
/// runs the space.
#[test]
fn a_draining_holder_of_a_one_node_space_is_empty_and_another_node_runs_the_space() {
    let Some((cluster, _types)) =
        cluster_of("a_draining_holder_of_a_one_node_space", 2, false, false, "")
    else {
        return;
    };
    started(&cluster);
    deploy_on(&cluster, "solo", 1, 2, "one");
    let holder = eventually(
        "a holder with an instance",
        Duration::from_secs(150),
        || {
            let counts = instances_by_node(&cluster, "solo");
            counts
                .iter()
                .find(|(_, count)| **count > 0)
                .map(|(node, _)| node.clone())
        },
    );
    let index = cluster
        .nodes()
        .iter()
        .position(|node| node.name() == holder)
        .unwrap();
    let other = cluster.node(1 - index).name().to_owned();
    let ran = drain_command(&cluster, &holder, None);
    assert_eq!(ran.code, 0, "{}", ran.all());
    // No deadline: the node is empty on its own.
    eventually("the node to report empty", Duration::from_secs(120), || {
        listed_node(&cluster, &holder).filter(|node| node["empty"] == true)
    });
    // The other node holds and runs the space.
    eventually(
        "the other node to run the space",
        Duration::from_secs(120),
        || {
            instances_by_node(&cluster, "solo")
                .get(&other)
                .copied()
                .filter(|count| *count > 0)
        },
    );
    assert!(
        !instances_by_node(&cluster, "solo").contains_key(&holder),
        "the drained node still holds a place"
    );
    let held = cluster.database().sql(
        "SELECT n.name AS node FROM space_placement p JOIN spaces s ON s.id = p.space_id \
         JOIN nodes n ON n.id = p.holder WHERE s.name = 'solo'",
    );
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0]["node"], other.as_str());
    let freed = cluster.database().sql(
        "SELECT e.id FROM events e JOIN spaces s ON s.id = e.space_id \
         WHERE s.name = 'solo' AND e.kind = 'space.holder_freed'",
    );
    assert!(!freed.is_empty(), "the holder was freed with an event");
}

/// [5.2e1, M4] A node that was declared gone (cut from the database for
/// longer than the node timeout) answers `503` on both addresses, and
/// `200` on both again as the new member that it rejoins as.
#[test]
fn a_node_that_lost_its_place_answers_503_on_both_until_it_rejoins() {
    let Some((cluster, _types)) = cluster_of(
        "a_node_that_lost_its_place",
        2,
        false,
        false,
        "\n[access]\ncache_ttl = \"2s\"\nmax_stale = \"5s\"\n",
    ) else {
        return;
    };
    started(&cluster);
    assert_eq!(status(&cluster, 1, READY), Some(200));
    assert_eq!(status(&cluster, 1, SERVING), Some(200));
    cluster.node(1).cut_database();
    eventually(
        "the node to be declared gone",
        Duration::from_secs(120),
        || {
            rows_of(&cluster, "n1")
                .iter()
                .any(|row| row.0 == "gone")
                .then_some(())
        },
    );
    for path in [READY, SERVING] {
        assert_eq!(status(&cluster, 1, path), Some(503), "{path}");
    }
    cluster.node(1).reconnect_database();
    eventually("a new active member", Duration::from_secs(120), || {
        let rows = rows_of(&cluster, "n1");
        (rows.len() >= 2 && rows.last().is_some_and(|row| row.0 == "active")).then_some(())
    });
    eventually("200 on both", Duration::from_secs(30), || {
        (status(&cluster, 1, READY) == Some(200) && status(&cluster, 1, SERVING) == Some(200))
            .then_some(())
    });
}

/// [5.2e1, M-b] A draining node whose database is cut until it is declared
/// gone rejoins as a new member that is `draining` from the write that
/// activates it, with the deadline it had and the time it was drained: the
/// state is read from the database, the row is never `active`, and `/ready`
/// answers `404` and `/serving` `200` again.
#[test]
fn a_draining_node_declared_gone_rejoins_draining_with_its_deadline() {
    let Some((cluster, _types)) = cluster_of(
        "a_draining_node_declared_gone",
        2,
        false,
        false,
        "\n[access]\ncache_ttl = \"2s\"\nmax_stale = \"5s\"\n",
    ) else {
        return;
    };
    started(&cluster);
    let ran = drain_command(&cluster, "n1", Some("600s"));
    assert_eq!(ran.code, 0, "{}", ran.all());
    eventually("the drain to show", Duration::from_secs(10), || {
        (status(&cluster, 1, READY) == Some(404)).then_some(())
    });
    let drained = cluster
        .database()
        .sql("SELECT drain_deadline, drained_at FROM nodes WHERE name = 'n1'");
    let deadline = drained[0]["drain_deadline"].as_i64().expect("a deadline");
    let drained_at = drained[0]["drained_at"].as_i64().expect("drained_at");
    cluster.node(1).cut_database();
    eventually(
        "the node to be declared gone",
        Duration::from_secs(120),
        || {
            rows_of(&cluster, "n1")
                .iter()
                .any(|row| row.0 == "gone")
                .then_some(())
        },
    );
    // The row that is gone keeps what the drain wrote.
    let gone = cluster
        .database()
        .sql("SELECT drain_deadline, drained_at FROM nodes WHERE name = 'n1' AND state = 'gone'");
    assert_eq!(gone[0]["drain_deadline"].as_i64(), Some(deadline));
    assert_eq!(gone[0]["drained_at"].as_i64(), Some(drained_at));
    cluster.node(1).reconnect_database();
    // The new row is `draining` as soon as it is active: it is never
    // `active`, which a look every 50 ms would see.
    let mut saw_active = false;
    eventually("a new draining member", Duration::from_secs(120), || {
        let rows = rows_of(&cluster, "n1");
        if rows.len() >= 2 && rows.last().is_some_and(|row| row.0 == "active") {
            saw_active = true;
        }
        (rows.len() >= 2 && rows.last().is_some_and(|row| row.0 == "draining")).then_some(())
    });
    assert!(!saw_active, "the new member was `active` once");
    let new = cluster
        .database()
        .sql("SELECT drain_deadline, drained_at FROM nodes WHERE name = 'n1' AND ended_at IS NULL");
    assert_eq!(new[0]["drain_deadline"].as_i64(), Some(deadline));
    assert_eq!(new[0]["drained_at"].as_i64(), Some(drained_at));
    eventually(
        "404 on ready and 200 on serving",
        Duration::from_secs(30),
        || {
            (status(&cluster, 1, READY) == Some(404) && status(&cluster, 1, SERVING) == Some(200))
                .then_some(())
        },
    );
}

/// A job whose run waits while `hold` exists: the lines it writes and the
/// file that holds it.
fn job(cluster: &Cluster, space: &str) -> (PathBuf, PathBuf) {
    let dir = project_of(cluster, space);
    std::fs::create_dir_all(&dir).unwrap();
    let lines = cluster.dir().join(format!("{space}.lines"));
    let hold = cluster.dir().join(format!("{space}.hold"));
    std::fs::write(&lines, "").unwrap();
    std::fs::write(
        dir.join("main.sh"),
        format!(
            "#!/bin/bash\necho + >> '{lines}'\n\
             while [ -e '{hold}' ]; do sleep 0.1; done\necho - >> '{lines}'\n",
            lines = lines.display(),
            hold = hold.display()
        ),
    )
    .unwrap();
    let init = cluster.cli("admin", Some(&dir), &["init"], None);
    assert_eq!(init.code, 0, "{}", init.all());
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    file.entry("job")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert("concurrency".to_owned(), "allow".into());
    std::fs::write(&path, file.to_string()).unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    (lines, hold)
}

/// The runs of `space` that are going, with the name of their node.
fn going(cluster: &Cluster, space: &str) -> Vec<(String, String)> {
    cluster
        .database()
        .sql(&format!(
            "SELECT r.id, n.name AS node FROM runs r JOIN spaces s ON s.id = r.space_id \
             JOIN nodes n ON n.id = r.node_id WHERE s.name = '{space}' AND r.state = 'running'"
        ))
        .into_iter()
        .map(|row| {
            (
                row["id"].as_str().unwrap().to_owned(),
                row["node"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// [5.2e1] A draining node takes no run and no build; at the deadline the
/// runs it still has are cancelled, and it reports empty.
#[test]
fn a_draining_node_takes_no_run_or_build_and_cancels_its_runs_at_the_deadline() {
    let Some((cluster, _types)) = cluster_of("a_draining_node_takes_no_run", 2, false, false, "")
    else {
        return;
    };
    let token = started(&cluster);
    let (_lines, hold) = job(&cluster, "steady");
    std::fs::write(&hold, "").unwrap();
    let ask = || {
        let reply =
            cluster
                .node(0)
                .api()
                .request("POST", "/api/v1/spaces/steady/runs", Some(&token), None);
        assert_eq!(reply.status, 202, "{:?}", reply.json());
    };
    ask();
    let (first, name) = eventually("a run to go", Duration::from_secs(120), || {
        going(&cluster, "steady").into_iter().next()
    });
    let index = cluster
        .nodes()
        .iter()
        .position(|node| node.name() == name)
        .unwrap();
    let other = cluster.node(1 - index).name().to_owned();
    let ran = drain_command(&cluster, &name, Some("20s"));
    assert_eq!(ran.code, 0, "{}", ran.all());
    eventually("the drain to show", Duration::from_secs(10), || {
        (status(&cluster, index, READY) == Some(404)).then_some(())
    });
    // New runs go to the other node, whichever node was asked.
    for _ in 0..3 {
        ask();
    }
    // A node runs one run at a time: one of them goes on the other node,
    // and the rest wait there.
    eventually(
        "a new run on the other node",
        Duration::from_secs(120),
        || {
            going(&cluster, "steady")
                .iter()
                .any(|(run, node)| *run != first && *node == other)
                .then_some(())
        },
    );
    for (run, node) in going(&cluster, "steady") {
        assert!(
            run == first || node == other,
            "a draining node took the run {run}"
        );
    }
    // A build is not begun on it either: a deployment through it fails.
    let via = format!("via{index}");
    let signed = cluster.login(
        &cluster.node(index).url(),
        &via,
        "admin",
        common::ADMIN_PASSWORD,
        None,
        true,
    );
    assert_eq!(signed.code, 0, "{}", signed.all());
    let dir = project_of(&cluster, "steady");
    let deployed = cluster.cli(&via, Some(&dir), &["deploy"], None);
    assert_ne!(deployed.code, 0, "{}", deployed.all());
    assert!(
        deployed.all().contains("node.draining"),
        "the refusal says that the node drains: {}",
        deployed.all()
    );

    // At the deadline the first run is cancelled and the node is empty;
    // the runs of the other node go on.
    eventually("the run to be cancelled", Duration::from_secs(60), || {
        cluster
            .database()
            .sql(&format!(
                "SELECT state FROM runs WHERE id = '{first}' AND finished_at IS NOT NULL"
            ))
            .first()
            .map(|_| ())
    });
    let unfinished = || {
        cluster.database().sql(
            "SELECT 'run' AS what, node_id, state FROM runs WHERE finished_at IS NULL \
             UNION ALL SELECT 'deployment', node_id, state FROM deployments \
             WHERE state NOT IN ('succeeded', 'failed', 'cancelled')",
        )
    };
    let node = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eventually("the node to report empty", Duration::from_secs(60), || {
            listed_node(&cluster, &name).filter(|node| node["empty"] == true)
        })
    }))
    .unwrap_or_else(|_| panic!("not empty; unfinished: {:?} on {name}", unfinished()));
    assert_eq!(node["state"], "draining", "{node}");
    assert!(
        going(&cluster, "steady")
            .iter()
            .all(|(_, node)| *node == other)
    );
    std::fs::remove_file(&hold).unwrap();
}

/// GX0: a run this node left as it was at its start, since no account owns
/// its space, is a newer node's: a drain does not wait for it, and its
/// deadline does not cancel it.
#[test]
fn a_draining_node_is_empty_beside_a_run_it_left_for_a_newer_node() {
    let Some((cluster, _types)) = cluster_of("a_run_left_for_a_newer_node", 2, false, false, "")
    else {
        return;
    };
    let token = started(&cluster);
    let (_lines, hold) = job(&cluster, "steady");
    std::fs::write(&hold, "").unwrap();
    let reply =
        cluster
            .node(0)
            .api()
            .request("POST", "/api/v1/spaces/steady/runs", Some(&token), None);
    assert_eq!(reply.status, 202, "{:?}", reply.json());
    let (run, name) = eventually("a run to go", Duration::from_secs(120), || {
        going(&cluster, "steady").into_iter().next()
    });
    let index = cluster
        .nodes()
        .iter()
        .position(|node| node.name() == name)
        .unwrap();
    // The run goes on without its Hub; no account owns the space when the
    // node starts again.
    cluster.node(index).stop_clean();
    let database = cluster.database();
    database.sql("ALTER TABLE spaces ALTER COLUMN owner_id DROP NOT NULL");
    database.sql("UPDATE spaces SET owner_id = NULL WHERE name = 'steady'");
    cluster.node(index).start();
    let row = || {
        database
            .sql(&format!(
                "SELECT state, node_id, reason, revision FROM runs WHERE id = '{run}'"
            ))
            .remove(0)
    };
    assert_eq!(
        going(&cluster, "steady"),
        [(run.clone(), name.clone())],
        "the run names the node's new member"
    );
    let before = row();

    let ran = drain_command(&cluster, &name, Some("5s"));
    assert_eq!(ran.code, 0, "{}", ran.all());
    eventually("the node to report empty", Duration::from_secs(60), || {
        listed_node(&cluster, &name).filter(|node| node["empty"] == true)
    });
    // Some looks after the deadline.
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(row(), before, "the run was cancelled");
    std::fs::remove_file(&hold).unwrap();
}
