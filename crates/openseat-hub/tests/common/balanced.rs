//! A cluster of real nodes with a space that runs on any node, for the
//! tests of the supported balancers (stage 5.2, piece 5.2e1, C161, C162):
//! the harness's balancer in its ALB-like mode and Traefik.
//!
//! The space answers with its own process number (`pid=1234`), which
//! belongs to the processes of one node's Hub, so a test learns which node
//! answered without help from the balancer ([`Setup::node_in`]). Its
//! `/ws` is a WebSocket that sends every text message back with that
//! number before it.
//!
//! Needs the feature `cluster-preview`, the database of the harness, and
//! Python at `/usr/local/bin/python3`. Without them [`start`] says so and
//! gives nothing, and the test passes.

#![allow(dead_code)]

use crate::cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use crate::{common, types_dir};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// What stands in front of the nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Front {
    /// The harness's balancer, made to behave as an ALB does.
    Alb,
    /// A balancer of the test's own (Traefik): the harness runs none, and
    /// the nodes trust this machine as a proxy.
    Proxy,
}

pub const SPACE: &str = "roam";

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
        defaults = capacity(slots_per_instance = 4),
    )
"#;

const PYPROJECT: &str = "[project]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                         requires-python = \">=3.9\"\ndependencies = []\n";

const LOCK: &str = "version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n\n\
                    [[package]]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                    source = { virtual = \".\" }\n";

const SERVER: &str = r#"import base64, hashlib, http.server, os, socketserver, sys

WHERE = "pid=%d" % os.getpid()
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        if self.headers.get("Upgrade", "").lower() == "websocket":
            return self.socket()
        body = WHERE.encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def socket(self):
        key = self.headers["Sec-WebSocket-Key"]
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.wfile.flush()
        while True:
            head = self.rfile.read(2)
            if len(head) < 2:
                return
            opcode, size = head[0] & 15, head[1] & 127
            if size == 126:
                size = int.from_bytes(self.rfile.read(2), "big")
            mask = self.rfile.read(4) if head[1] & 128 else b"\0\0\0\0"
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(self.rfile.read(size)))
            if opcode == 8:
                return
            if opcode == 1:
                out = (WHERE + ": " + data.decode()).encode()
                self.wfile.write(bytes([0x81, len(out)]) + out)
                self.wfile.flush()

    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True

Server(sys.argv[1], Handler).serve_forever()
"#;

/// Nodes, all started and confirmed, with the space's type loaded.
pub struct Setup {
    pub cluster: Cluster,
    pub token: String,
    _types: tempfile::TempDir,
}

/// `nodes` real nodes behind `front`. `None` where the test cannot run.
pub fn start(test: &str, nodes: usize, front: Front) -> Option<Setup> {
    start_with_slots(test, nodes, front, 4)
}

/// As [`start`], with `slots` slots an instance of the space has: a test
/// with many browsers on one node sets more than the default 4.
pub fn start_with_slots(test: &str, nodes: usize, front: Front, slots: u32) -> Option<Setup> {
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return None;
    }
    if !crate::cluster::can_run(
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
        nodes,
        balancer: front == Front::Alb,
        alb: front == Front::Alb,
        behind_proxy: front == Front::Proxy,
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
    let wanted = format!("slots_per_instance = {slots}");
    std::fs::write(
        types.path().join("plainsocket.star"),
        TYPE.replace("slots_per_instance = 4", &wanted),
    )
    .unwrap();
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        // `cluster.balancer_cookie` stays unset: neither balancer lets the
        // Hub choose a browser's node (C161(3)).
        std::fs::write(
            node.config_path(),
            format!(
                "{config}\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n\
                 \n[content_types]\ndir = \"{}\"\n",
                types.path().display()
            ),
        )
        .unwrap();
    }
    let token = cluster.first_admin(0);
    for index in 1..nodes {
        cluster.node(index).start();
    }
    Some(Setup {
        cluster,
        token,
        _types: types,
    })
}

impl Setup {
    /// Deploys the space [`SPACE`] through the first node, on any node.
    pub fn deploy(&self) {
        self.deploy_with(SPACE, "any");
    }

    /// Deploys the space `name` through the first node, with
    /// `capacity.nodes` as given.
    pub fn deploy_with(&self, name: &str, nodes: &str) {
        self.deploy_sized(name, nodes, 1, 4);
    }

    /// As [`Setup::deploy_with`], with the instances a node may run.
    pub fn deploy_sized(&self, name: &str, nodes: &str, min: u32, max: u32) {
        let dir: PathBuf = self.cluster.dir().join("projects").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("serve.py"), SERVER).unwrap();
        std::fs::write(dir.join("pyproject.toml"), PYPROJECT).unwrap();
        std::fs::write(dir.join("uv.lock"), LOCK).unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n[space]\nname = \"{name}\"\ntype = \"plainsocket\"\n\n\
                 [capacity]\nmin_instances = {min}\nmax_instances = {max}\nnodes = \"{nodes}\"\n"
            ),
        )
        .unwrap();
        let deployed = self.cluster.cli("admin", Some(&dir), &["deploy"], None);
        assert_eq!(deployed.code, 0, "{}", deployed.all());
    }

    /// The space's host name as a browser names it at a balancer on `port`.
    pub fn host_at(&self, port: u16) -> String {
        let own = self.cluster.node(0).space_host(SPACE);
        let (host, _) = own.rsplit_once(':').unwrap();
        format!("{host}:{port}")
    }

    /// One request for the space's page through a balancer.
    pub fn page(
        &self,
        browser: &mut crate::cluster::balancer::Browser,
        path: &str,
    ) -> common::Reply {
        let bearer = format!("Bearer {}", self.token);
        browser.request(
            "GET",
            path,
            &[
                ("Authorization", bearer.as_str()),
                ("Accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
            ],
            None,
        )
    }

    /// The node that gave an answer of the space: the one whose Hub started
    /// the process that the answer names.
    pub fn node_in(&self, text: &str) -> Option<usize> {
        let pid = pid_in(text)?;
        self.cluster
            .nodes()
            .iter()
            .position(|node| node.processes().iter().any(|process| process.pid == pid))
    }

    /// Waits until every node answers for the space when asked directly
    /// (a node builds the specification of a space it has not heard of
    /// within the poll of the nodes, and starts an instance).
    pub fn wait_until_every_node_serves(&self) {
        let bearer = format!("Bearer {}", self.token);
        let started = Instant::now();
        for node in self.cluster.nodes() {
            loop {
                let reply = common::http(
                    node.port(),
                    "GET",
                    &node.space_host(SPACE),
                    "/",
                    &[("Authorization", bearer.as_str())],
                    None,
                );
                if reply.status == 200 && pid_in(&reply.text()).is_some() {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(240),
                    "node {} does not serve the space: {} {}",
                    node.name(),
                    reply.status,
                    reply.text()
                );
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

/// The process number in an answer of the space (`pid=1234`).
pub fn pid_in(text: &str) -> Option<u32> {
    let after = text.split("pid=").nth(1)?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}
