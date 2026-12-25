//! The content that the tests of several nodes deploy: a service that
//! says which of its instances answered, and a job whose run waits until
//! the test lets it end.
//!
//! The service is of an operator's content type with a `python_uv`
//! environment, as the planner demands of a service: a small server of
//! Python's own library on the socket the Hub names. A node reads the type
//! from the directory its `[content_types]` names, where the test writes
//! [`TYPE`].

#![allow(dead_code)]

use crate::cluster::Cluster;
use std::path::PathBuf;

pub const TYPE: &str = r#"content_type(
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

pub const PYPROJECT: &str = "[project]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                         requires-python = \">=3.9\"\ndependencies = []\n";

pub const LOCK: &str = "version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n\n\
                    [[package]]\nname = \"plainsocket\"\nversion = \"0.0.0\"\n\
                    source = { virtual = \".\" }\n";

/// `GET /` answers `pid=<process number>`; `/ws` echoes `<pid>:<text>`.
pub const SERVER: &str = r#"import base64, hashlib, http.server, os, socketserver, struct, sys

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

pub fn project_of(cluster: &Cluster, name: &str) -> PathBuf {
    cluster.dir().join("projects").join(name)
}

/// The service `name`, deployed through the first node by the profile
/// `admin`, with `capacity.nodes` set when `nodes` is not empty.
pub fn deploy_on(cluster: &Cluster, name: &str, min: u32, max: u32, nodes: &str) {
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

/// A job whose run waits while `hold` exists: the lines it writes and the
/// file that holds it.
pub fn job(cluster: &Cluster, space: &str) -> (PathBuf, PathBuf) {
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
pub fn going(cluster: &Cluster, space: &str) -> Vec<(String, String)> {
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
