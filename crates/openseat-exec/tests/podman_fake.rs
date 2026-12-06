//! The `podman` kind (piece 4.3-F) on a fake runtime: the checks of its
//! start (C71, C100, C106), establishment and the record (C83), instances
//! and their status by C97, the address rules before an allowed network's
//! start (C92), a space's removal by ownership (C132(3)) and housekeeping.
//!
//! The fake runtime is served by this test process, on a Unix socket in a
//! directory named as the set-up names it, and answers as Podman 4.9.3 was
//! recorded to (`fixtures/podman/4.9.3`), the inspect of a container made
//! from its body (`support/assumed_inspect.rs`). It runs nothing: a probe's
//! answer is written into the log the probe mounts, as the shim would, and
//! a maintenance container ends with 0.
//!
//! The kind refuses a socket served by root (C71). The socket's peer is
//! this process, so these tests run as a user other than root; as root,
//! each says so and checks only that refusal. The Hub's user is another
//! uid than the test's (`Host::hub`), so that the peer's check tells them
//! apart; the trees are the test's own user's (`Host::as_installed` off).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openseat_exec::backend::{Backend, ExitReason, InstanceRef, Protection, Status};
use openseat_exec::conformance::test_spec;
use openseat_exec::podman::api;
use openseat_exec::podman::check::{self, Host};
use openseat_exec::podman::kind::{
    self, ALLOW_REFUSED, INSTANCE_LABEL, PodmanBackend, SPACE_LABEL, Settings, container_name,
};
use openseat_exec::podman::spec::{DATA_ROOT, HUB_LABEL, ROLE_LABEL, RUN_ROOT};
use openseat_exec::set::{MemoryRecords, Records};
use openseat_exec::{Established, LastEstablished};
use openseat_types::config::{ImageConfig, PodmanConfig};
use openseat_types::error::ErrorCode;
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::podman::{
    CONF_CANARY_KEY, CONF_CANARY_VALUE, DENIED_RANGES, HUB_GROUP, SETUP_VERSION, StoredUid, Trees,
};
use openseat_types::settings::Network;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[path = "support/assumed_inspect.rs"]
mod assumed_inspect;

/// The pid the fake gives every instance's conmon.
const CONMON: i64 = 4242;
/// The configured image's reference.
const IMAGE_REF: &str = "localhost/openseat-test:1";

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn my_gid() -> u32 {
    rustix::process::getegid().as_raw()
}

/// Root's process is refused as the socket's peer (C71): the tests that
/// need an accepted peer say so and stop.
fn as_root() -> bool {
    if me() == 0 {
        eprintln!(
            "the fake runtime's peer is this process, and the kind refuses a socket served by \
             root: run this test as another user"
        );
        return true;
    }
    false
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/podman/4.9.3")
}

fn recorded(name: &str) -> Value {
    let text = std::fs::read_to_string(fixtures().join(format!("{name}.json"))).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["response"]["body"].clone()
}

// ---------------------------------------------------------------------
// The fake runtime

/// How the fake answers; changed while a test runs.
#[derive(Clone, Debug)]
struct Knobs {
    /// The version `info` gives.
    version: String,
    /// Every request is read and never answered.
    hang: bool,
    /// `GET /images/…/json` answers 404.
    image_missing: bool,
    /// The allowed network's probe reaches its first target.
    net_reaches: bool,
}

impl Default for Knobs {
    fn default() -> Self {
        Knobs {
            version: "4.9.3".into(),
            hang: false,
            image_missing: false,
            net_reaches: false,
        }
    }
}

#[derive(Clone, Debug)]
struct Ctr {
    id: String,
    name: String,
    body: Value,
    status: String,
    exit_code: i64,
    oom: bool,
}

impl Ctr {
    fn role(&self) -> &str {
        self.body["labels"][ROLE_LABEL].as_str().unwrap_or_default()
    }
}

#[derive(Debug, Default)]
struct World {
    made: usize,
    alive: BTreeMap<String, Ctr>,
    /// What was asked: `METHOD path` without the prefix.
    calls: Vec<String>,
    /// Create bodies in order.
    bodies: Vec<Value>,
    /// The probes started, by their mode's name.
    probes_started: Vec<String>,
}

impl World {
    fn find(&self, key: &str) -> Option<String> {
        if self.alive.contains_key(key) {
            return Some(key.to_owned());
        }
        self.alive
            .values()
            .find(|c| c.name == key)
            .map(|c| c.id.clone())
    }
}

struct Fake {
    knobs: Arc<Mutex<Knobs>>,
    world: Arc<Mutex<World>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut tokio::net::UnixStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let target = first.next()?.to_owned();
    let mut length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some((method, target, body))
}

async fn answer(stream: &mut tokio::net::UnixStream, status: u16, body: Vec<u8>) {
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nLibpod-Api-Version: 4.9.3\r\n\
         Api-Version: 1.41\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.shutdown().await;
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 3 <= bytes.len()
            && let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

/// The label filter of a list: `key=value`.
fn label_filter(target: &str) -> Option<(String, String)> {
    let query = target.split_once('?')?.1;
    let filters = query
        .split('&')
        .find_map(|p| p.strip_prefix("filters="))
        .map(percent_decode)?;
    let filters: Value = serde_json::from_str(&filters).ok()?;
    let label = filters["label"][0].as_str()?;
    let (k, v) = label.split_once('=')?;
    Some((k.to_owned(), v.to_owned()))
}

/// The probe's answer as the shim would write it, and its exit status.
fn probe_answer(body: &Value, knobs: &Knobs, limits: (u64, u64)) -> (Option<Value>, i64) {
    let args: Vec<String> = body["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect();
    let mode = &args[3..];
    let refused = |errno: &str| json!({"ok": false, "errno_name": errno});
    let answer = match mode[0].as_str() {
        "limits" => json!({
            "probe": "limits",
            "open_files": {"hard": limits.0},
            "processes": {"hard": limits.1},
        }),
        "userns" => json!({"probe": "userns", "results": [refused("EPERM"), refused("EPERM")]}),
        "open" => json!({
            "probe": "open",
            "results": mode[1..].iter().map(|_| refused("ENOENT")).collect::<Vec<_>>(),
        }),
        "write" if mode.get(1).map(String::as_str) == Some("/") => {
            json!({"probe": "write", "results": [refused("EROFS")]})
        }
        "write" => json!({"probe": "write", "results": [refused("EACCES")]}),
        "ids" => {
            let user = body["user"].as_str().unwrap();
            let uid: u64 = user.split(':').next().unwrap().parse().unwrap();
            json!({"probe": "ids", "uid": uid})
        }
        "cpu" => {
            let cpu = &body["resource_limits"]["cpu"];
            json!({"probe": "cpu", "cpu_max": format!("{} {}", cpu["quota"], cpu["period"])})
        }
        // Killed for memory before it answers.
        "alloc" => return (None, 137),
        "fork" => json!({"probe": "fork", "started": 1}),
        "links" => json!({"probe": "links", "links": ["lo"]}),
        "net" => json!({
            "probe": "net",
            "results": mode[1..]
                .iter()
                .enumerate()
                .map(|(i, t)| if knobs.net_reaches && i == 0 {
                    json!({"target": t, "ok": true})
                } else {
                    json!({"target": t, "ok": false, "errno_name": "ECONNREFUSED"})
                })
                .collect::<Vec<_>>(),
        }),
        other => panic!("the fake knows no probe `{other}`"),
    };
    (Some(answer), 0)
}

impl Fake {
    fn start(socket: &Path, logs: PathBuf) -> Fake {
        let listener = UnixListener::bind(socket).unwrap();
        let knobs = Arc::new(Mutex::new(Knobs::default()));
        let world = Arc::new(Mutex::new(World::default()));
        let (k, w) = (knobs.clone(), world.clone());
        let inspected = recorded("inspect-initialized");
        let ulimit = |name: &str| {
            inspected["HostConfig"]["Ulimits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|u| u["Name"] == name)
                .unwrap()["Hard"]
                .as_u64()
                .unwrap()
        };
        let limits = (ulimit("RLIMIT_NOFILE"), ulimit("RLIMIT_NPROC"));
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (knobs, world, inspected, logs) =
                    (k.clone(), w.clone(), inspected.clone(), logs.clone());
                tokio::spawn(async move {
                    let Some((method, target, body)) = read_request(&mut stream).await else {
                        return;
                    };
                    let knobs_now = knobs.lock().unwrap().clone();
                    if knobs_now.hang {
                        tokio::time::sleep(Duration::from_secs(120)).await;
                        return;
                    }
                    let path = target
                        .split('?')
                        .next()
                        .unwrap()
                        .strip_prefix(api::PREFIX)
                        .unwrap_or_default()
                        .to_owned();
                    world.lock().unwrap().calls.push(format!("{method} {path}"));
                    let id_of = |path: &str| {
                        path.strip_prefix("/containers/")
                            .and_then(|rest| rest.split('/').next())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    let not_found = (404, br#"{"message":"no such container"}"#.to_vec());
                    let (status, out) = if path == "/_ping" {
                        (200, b"OK".to_vec())
                    } else if path == "/info" {
                        let mut info = recorded("info");
                        info["version"]["Version"] = json!(knobs_now.version);
                        (200, serde_json::to_vec(&info).unwrap())
                    } else if path == "/version" {
                        (200, serde_json::to_vec(&recorded("version")).unwrap())
                    } else if path.starts_with("/images/") {
                        if knobs_now.image_missing {
                            (404, br#"{"message":"no such image"}"#.to_vec())
                        } else {
                            (200, serde_json::to_vec(&recorded("image-inspect")).unwrap())
                        }
                    } else if path == "/containers/create" {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        let mut world = world.lock().unwrap();
                        world.made += 1;
                        let id = format!("{:064x}", world.made);
                        world.bodies.push(body.clone());
                        world.alive.insert(
                            id.clone(),
                            Ctr {
                                id: id.clone(),
                                name: body["name"].as_str().unwrap().to_owned(),
                                body,
                                status: "created".into(),
                                exit_code: 0,
                                oom: false,
                            },
                        );
                        (
                            201,
                            serde_json::to_vec(&json!({"Id": id, "Warnings": []})).unwrap(),
                        )
                    } else if path == "/containers/json" {
                        let filter = label_filter(&target);
                        let world = world.lock().unwrap();
                        let listed: Vec<Value> = world
                            .alive
                            .values()
                            .filter(|c| match &filter {
                                Some((k, v)) => c.body["labels"][k.as_str()] == v.as_str(),
                                None => true,
                            })
                            .map(|c| {
                                json!({
                                    "Id": c.id,
                                    "Names": [c.name],
                                    "Labels": c.body["labels"],
                                    "State": c.status,
                                    "Exited": c.status == "exited",
                                    "ExitCode": c.exit_code,
                                })
                            })
                            .collect();
                        (200, serde_json::to_vec(&listed).unwrap())
                    } else if method == "GET" && path.ends_with("/json") {
                        let world = world.lock().unwrap();
                        match world
                            .find(&id_of(&path))
                            .and_then(|id| world.alive.get(&id))
                        {
                            Some(c) => {
                                let mut found =
                                    assumed_inspect::assumed_inspect(&inspected, &c.body, &c.id);
                                found["Config"]["Annotations"][CONF_CANARY_KEY] =
                                    json!(CONF_CANARY_VALUE);
                                let running = c.status == "running";
                                found["State"]["Status"] = json!(c.status);
                                found["State"]["Running"] = json!(running);
                                found["State"]["ConmonPid"] = json!(CONMON);
                                found["State"]["ExitCode"] = json!(c.exit_code);
                                found["State"]["OOMKilled"] = json!(c.oom);
                                (200, serde_json::to_vec(&found).unwrap())
                            }
                            None => not_found,
                        }
                    } else if path.ends_with("/init")
                        || path.ends_with("/start")
                        || path.ends_with("/stop")
                    {
                        let mut world = world.lock().unwrap();
                        match world.find(&id_of(&path)) {
                            None => not_found,
                            Some(id) => {
                                let c = world.alive.get(&id).unwrap().clone();
                                let mut started = None;
                                let c2 = world.alive.get_mut(&id).unwrap();
                                if path.ends_with("/init") {
                                    c2.status = "initialized".into();
                                } else if path.ends_with("/stop") {
                                    c2.status = "exited".into();
                                    c2.exit_code = 143;
                                } else {
                                    match c.role() {
                                        "probe" => {
                                            let (answer, code) =
                                                probe_answer(&c.body, &knobs_now, limits);
                                            let args = c.body["command"].as_array().unwrap();
                                            let log_in = args[2].as_str().unwrap();
                                            let file = log_in
                                                .strip_prefix(&format!("{DATA_ROOT}/logs/"))
                                                .unwrap();
                                            if let Some(answer) = answer {
                                                std::fs::write(
                                                    logs.join(file),
                                                    format!("{answer}\n"),
                                                )
                                                .unwrap();
                                            }
                                            c2.status = "exited".into();
                                            c2.exit_code = code;
                                            c2.oom = code == 137;
                                            started = Some(args[3].as_str().unwrap().to_owned());
                                        }
                                        "instance" => c2.status = "running".into(),
                                        _ => {
                                            c2.status = "exited".into();
                                            c2.exit_code = 0;
                                        }
                                    }
                                }
                                world.probes_started.extend(started);
                                (204, Vec::new())
                            }
                        }
                    } else if path.ends_with("/wait") {
                        let world = world.lock().unwrap();
                        match world
                            .find(&id_of(&path))
                            .and_then(|id| world.alive.get(&id))
                        {
                            Some(c) => (200, c.exit_code.to_string().into_bytes()),
                            None => not_found,
                        }
                    } else if method == "DELETE" {
                        let mut world = world.lock().unwrap();
                        match world.find(&id_of(&path)) {
                            Some(id) => {
                                world.alive.remove(&id);
                                (200, serde_json::to_vec(&json!([{"Id": id}])).unwrap())
                            }
                            None => not_found,
                        }
                    } else {
                        (599, Vec::new())
                    };
                    answer(&mut stream, status, out).await;
                });
            }
        });
        Fake { knobs, world, task }
    }

    fn set(&self, change: impl FnOnce(&mut Knobs)) {
        change(&mut self.knobs.lock().unwrap());
    }

    fn calls(&self) -> Vec<String> {
        self.world.lock().unwrap().calls.clone()
    }

    fn bodies(&self) -> Vec<Value> {
        self.world.lock().unwrap().bodies.clone()
    }

    fn probes_started(&self) -> Vec<String> {
        self.world.lock().unwrap().probes_started.clone()
    }

    fn alive_names(&self) -> Vec<String> {
        self.world
            .lock()
            .unwrap()
            .alive
            .values()
            .map(|c| c.name.clone())
            .collect()
    }

    /// Puts a container in the fake as another party made it.
    fn plant(&self, name: &str, labels: Value, status: &str) -> String {
        let mut world = self.world.lock().unwrap();
        world.made += 1;
        let id = format!("{:064x}", world.made);
        world.alive.insert(
            id.clone(),
            Ctr {
                id: id.clone(),
                name: name.to_owned(),
                body: json!({"name": name, "labels": labels}),
                status: status.into(),
                exit_code: 0,
                oom: false,
            },
        );
        id
    }

    /// Ends a container as Podman would report it.
    fn end(&self, name: &str, code: i64) {
        let mut world = self.world.lock().unwrap();
        let id = world.find(name).unwrap();
        let c = world.alive.get_mut(&id).unwrap();
        c.status = "exited".into();
        c.exit_code = code;
    }

    fn id_of(&self, name: &str) -> Option<String> {
        self.world.lock().unwrap().find(name)
    }
}

// ---------------------------------------------------------------------
// The host under a temporary directory

/// The address rules `systemctl show` gives, by unit and property.
type Props = Arc<Mutex<BTreeMap<(String, &'static str), String>>>;

struct Place {
    root: tempfile::TempDir,
    socket_dir: PathBuf,
    trees: Trees,
    host: Host,
    settings: Settings,
    records: Arc<MemoryRecords>,
    fake: Fake,
    props: Props,
    addresses: Arc<Mutex<Vec<IpAddr>>>,
    bundle: PathBuf,
}

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
}

/// The address rules of the set-up for the runtime user `uid`, denying
/// `host` besides the fixed ranges.
fn rules(uid: u32, host: &str) -> BTreeMap<(String, &'static str), String> {
    let mut deny = DENIED_RANGES.join(" ");
    deny.push_str(&format!(" {host}"));
    BTreeMap::from([
        ((format!("user@{uid}.service"), "IPAddressDeny"), deny),
        (
            (format!("user@{uid}.service"), "Slice"),
            format!("user-{uid}.slice"),
        ),
        ((format!("user-{uid}.slice"), "Slice"), "user.slice".into()),
        (("user.slice".into(), "Slice"), "-.slice".into()),
        (
            (format!("user-{uid}.slice"), "IPAddressDeny"),
            DENIED_RANGES.join(" "),
        ),
    ])
}

impl Place {
    fn new() -> Place {
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        let socket_dir = r.join("openseat-podman");
        std::fs::create_dir(&socket_dir).unwrap();
        mode(&socket_dir, 0o750);
        let trees = Trees::at(&r.join("d"), &r.join("r"));
        for (dir, m) in [
            (r.join("d"), 0o711),
            (trees.data.clone(), 0o700),
            (trees.transfer.clone(), 0o3730),
            (trees.logs.clone(), 0o710),
            (r.join("r"), 0o710),
            (trees.run_i.clone(), 0o710),
            (trees.run_h.clone(), 0o710),
            (trees.run_b.clone(), 0o710),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
            mode(&dir, m);
        }
        let etc = r.join("etc");
        std::fs::create_dir(&etc).unwrap();
        // Only the files' text counts: the runtime user's ids are given.
        std::fs::write(
            etc.join("passwd"),
            "openseat-runtime:x:50001:50001::/nonexistent:/usr/sbin/nologin\n",
        )
        .unwrap();
        std::fs::write(
            etc.join("group"),
            format!("{HUB_GROUP}:x:50000:openseat\nopenseat-runtime:x:50001:\n"),
        )
        .unwrap();
        std::fs::write(etc.join("cron.allow"), "").unwrap();
        std::fs::write(etc.join("at.allow"), "").unwrap();
        std::fs::write(etc.join("podman-setup"), format!("{SETUP_VERSION}\n")).unwrap();
        std::fs::write(etc.join("containers.conf"), "[containers]\n").unwrap();
        std::fs::write(etc.join("mounts.conf"), "").unwrap();
        let seccomp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/seccomp.json");
        std::fs::copy(seccomp, etc.join("seccomp.json")).unwrap();
        std::fs::write(r.join("mountinfo"), "").unwrap();
        std::fs::write(r.join("route"), "Iface\tDestination\tGateway\n").unwrap();
        std::fs::create_dir_all(r.join("proc")).unwrap();
        std::fs::create_dir_all(r.join("cgroup/user.slice")).unwrap();
        std::fs::write(r.join("cgroup/user.slice/memory.swap.max"), "max\n").unwrap();
        let runtime = (me(), my_gid());
        let props: Props = Arc::new(Mutex::new(rules(runtime.0, "192.0.2.7/32")));
        let shown = props.clone();
        let addresses = Arc::new(Mutex::new(vec![
            "127.0.0.1".parse().unwrap(),
            "192.0.2.7".parse().unwrap(),
        ]));
        let listed = addresses.clone();
        let host = Host {
            trees: trees.clone(),
            run_root: r.join("r"),
            hub: (me() + 1, my_gid()),
            runtime: Some(runtime),
            as_installed: false,
            passwd: etc.join("passwd"),
            group: etc.join("group"),
            etc: etc.clone(),
            setup_file: etc.join("podman-setup"),
            containers_conf: etc.join("containers.conf"),
            mounts_file: etc.join("mounts.conf"),
            seccomp: etc.join("seccomp.json"),
            mountinfo: r.join("mountinfo"),
            meminfo: r.join("meminfo"),
            proc_root: r.join("proc"),
            cgroup_root: r.join("cgroup"),
            selinux_enforce: r.join("selinux-enforce"),
            route: r.join("route"),
            show: Arc::new(move |unit, property| {
                let found = shown
                    .lock()
                    .unwrap()
                    .get(&(unit, property))
                    .cloned()
                    .unwrap_or_default();
                Box::pin(async move { Ok(found) })
            }),
            addresses: Arc::new(move || Ok(listed.lock().unwrap().clone())),
        };
        let layout = Layout::new(r.join("hub-data"), r.join("hub-run"));
        let settings = Settings {
            name: "pod".into(),
            podman: PodmanConfig {
                socket: socket_dir.join("podman.sock"),
                api_timeout: openseat_types::units::Duration::from_secs(2),
                ..PodmanConfig::default()
            },
            images: vec![ImageConfig {
                name: "default".into(),
                reference: IMAGE_REF.into(),
                python: Vec::new(),
                r: Vec::new(),
                tools: BTreeMap::new(),
                r_platform: None,
            }],
            layout,
            bundle_limits: openseat_shim::Limits {
                max_bytes: 1 << 20,
                max_entries: 100,
                max_depth: 16,
            },
        };
        let bundle = r.join("bundle");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("app.py"), "print('hello')\n").unwrap();
        let fake = Fake::start(&settings.podman.socket, trees.logs.clone());
        Place {
            root,
            socket_dir,
            trees,
            host,
            settings,
            records: Arc::new(MemoryRecords::new()),
            fake,
            props,
            addresses,
            bundle,
        }
    }

    fn backend(&self) -> PodmanBackend {
        PodmanBackend::new(
            self.settings.clone(),
            self.host.clone(),
            self.records.clone(),
        )
    }

    /// The peer's entry in the fake `/proc`, with the start time `start`.
    fn peer_started(&self, start: u64) {
        stat(
            &self.host.proc_root,
            i64::from(std::process::id()),
            "systemd",
            start,
        );
    }

    /// An instance's spec in a new space, of the configured image.
    fn spec(&self, network: Network) -> openseat_types::spec::InstanceSpec {
        let mut spec = test_spec(
            vec![
                "/usr/bin/python3".into(),
                format!("{}/app.py", self.bundle.display()),
            ],
            BTreeMap::from([("APP_SECRET".to_owned(), "s3".to_owned())]),
        );
        let space = spec.space_id;
        self.records.add_space(space);
        spec.network = network;
        spec.image = Some(IMAGE_REF.into());
        spec.bundle_path = self.bundle.clone();
        spec.workdir = self.bundle.clone();
        spec.space_data_path = self.root.path().join("space-data");
        spec.env_path = PathBuf::new();
        spec
    }

    fn instance_dir(&self, spec: &openseat_types::spec::InstanceSpec) -> PathBuf {
        self.trees.run_i.join(spec.instance_id.as_str())
    }
}

/// `/proc/<pid>/stat` with the name `comm` and the start time `start`.
fn stat(proc_root: &Path, pid: i64, comm: &str, start: u64) {
    let d = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&d).unwrap();
    let mut fields = vec!["S".to_owned()];
    fields.extend((0..18).map(|_| "0".to_owned()));
    fields.push(start.to_string());
    std::fs::write(
        d.join("stat"),
        format!("{pid} ({comm}) {}", fields.join(" ")),
    )
    .unwrap();
}

fn all_pending(backend: &PodmanBackend) -> bool {
    backend
        .capabilities()
        .protections
        .iter()
        .all(|r| matches!(r.instances, Established::Pending { .. }))
}

// ---------------------------------------------------------------------
// Establishment

/// [4.3-F] Establishment on the fake: every protection's probe answers
/// as a protected host's would, and each protection is `Tested` but
/// `survives_hub_restart`, which is `Derived`.
#[tokio::test]
async fn establishment_probes_each_protection() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = place.backend();
    let caps = backend.establish().await.unwrap();
    for report in &caps.protections {
        if report.protection == Protection::SurvivesHubRestart {
            assert!(
                matches!(report.instances, Established::Derived { .. }),
                "{report:?}"
            );
        } else {
            assert_eq!(report.instances, Established::Tested, "{report:?}");
        }
    }
    assert!(caps.warning.is_none(), "{:?}", caps.warning);
    assert_eq!(caps.kind, "podman");
    assert!(!caps.testing_only);
    assert_eq!(
        backend.kind_version(),
        format!("podman 4.9.3; setup {SETUP_VERSION}")
    );
    let started = place.fake.probes_started();
    for probe in [
        "limits", "userns", "open", "write", "ids", "cpu", "alloc", "fork", "links", "net",
    ] {
        assert!(started.iter().any(|p| p == probe), "{probe} in {started:?}");
    }
    // Every probe container was deleted, and its directory and log too.
    assert!(
        !place
            .fake
            .alive_names()
            .iter()
            .any(|n| n.starts_with("openseat-probe-")),
        "{:?}",
        place.fake.alive_names()
    );
    assert!(
        std::fs::read_dir(&place.trees.run_i)
            .unwrap()
            .next()
            .is_none()
    );
    // The attempts are kept for `check`.
    assert!(backend.attempts().is_some_and(|a| a.len() >= 10));
}

/// [4.3-F] A Hub start with nothing changed takes the record and starts
/// no probe container (C83); another `kind_version` probes again.
#[tokio::test]
async fn the_record_is_taken_when_nothing_changed() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let first = place.backend();
    let caps = first.establish().await.unwrap();
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: first.kind_version(),
        capabilities: caps.clone(),
    };
    drop(first);
    let before = place.fake.probes_started().len();
    let second = place.backend();
    assert!(!second.establish_needed(Some(last.clone())).await);
    let again = second.establish().await.unwrap();
    assert_eq!(again.protections, caps.protections);
    assert_eq!(
        place.fake.probes_started().len(),
        before,
        "no probe was started"
    );
    assert!(second.attempts().is_none());
    // Another set-up version, Hub version or kind: probed again.
    let mut other = last.clone();
    other.kind_version = "podman 4.9.3; setup 0".into();
    assert!(place.backend().establish_needed(Some(other)).await);
    let mut other = last.clone();
    other.hub_version = "0.0.0".into();
    assert!(place.backend().establish_needed(Some(other)).await);
    assert!(place.backend().establish_needed(None).await);
}

/// [4.3-F] A socket served by uid 0, by the Hub's uid, or in a directory
/// open to others is `backend.runtime_refused`, and every protection
/// stays `Pending`.
#[tokio::test]
async fn a_socket_served_by_root_or_the_hub_or_open_to_others_is_refused() {
    let place = Place::new();
    if me() == 0 {
        // Root serves the fake: refused as root.
        let mut host = place.host.clone();
        host.runtime = Some((0, 0));
        host.hub = (1, my_gid());
        let backend = PodmanBackend::new(place.settings.clone(), host, place.records.clone());
        let e = backend.establish().await.unwrap_err();
        assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
        assert!(e.message.contains("root"), "{e}");
        return;
    }
    // Uid 0 as C71 judges it; the fake's peer is this process.
    assert!(check::judge_peer(0, 0, me()).unwrap_err().contains("root"));
    // The Hub's own uid.
    let mut host = place.host.clone();
    host.hub = (me(), my_gid());
    let backend = PodmanBackend::new(place.settings.clone(), host, place.records.clone());
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("Hub's own user"), "{e}");
    assert!(all_pending(&backend));
    // A directory open to others.
    mode(&place.socket_dir, 0o751);
    let backend = place.backend();
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("open to others"), "{e}");
    assert!(all_pending(&backend));
    assert!(place.fake.calls().is_empty(), "{:?}", place.fake.calls());
    // Put right, it is established.
    mode(&place.socket_dir, 0o750);
    backend.establish().await.unwrap();
}

/// [4.3-F] Podman 4.8 and 5.4 are refused; 5.4.0 is accepted with
/// `accept_version = "5.4.0"`, with a warning.
#[tokio::test]
async fn versions_outside_the_tested_line_need_accept_version() {
    if as_root() {
        return;
    }
    let place = Place::new();
    for version in ["4.8.3", "5.4.0"] {
        place.fake.set(|k| k.version = version.into());
        let backend = place.backend();
        let e = backend.establish().await.unwrap_err();
        assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
        assert!(
            e.message.contains(version) && e.message.contains("accept_version"),
            "{e}"
        );
        assert!(all_pending(&backend));
    }
    let mut settings = place.settings.clone();
    settings.podman.accept_version = Some("5.4.0".into());
    // The checks pass, with the warning. (The fake answers as 4.9.3 does,
    // which the comparison of a container does not take from 5.4.)
    let checked = check::run(&place.host, &settings.podman).await.unwrap();
    assert_eq!(checked.info.version.version, "5.4.0");
    assert!(
        checked
            .warnings
            .iter()
            .any(|w| w.contains("accept_version")),
        "{:?}",
        checked.warnings
    );
}

/// [4.3-F] A tree of C89 with another mode is refused, naming it.
#[tokio::test]
async fn a_tree_with_another_mode_is_refused() {
    if as_root() {
        return;
    }
    let place = Place::new();
    mode(&place.trees.logs, 0o750);
    let backend = place.backend();
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(
        e.message.contains(&place.trees.logs.display().to_string()),
        "{e}"
    );
    assert!(e.message.contains("710"), "{e}");
    assert!(all_pending(&backend));
}

/// [4.3-F] A socket that does not answer gives
/// `backend.runtime_unavailable` and `Pending` protections: no socket,
/// and one that never answers.
#[tokio::test]
async fn a_socket_that_does_not_answer_leaves_every_protection_pending() {
    if as_root() {
        return;
    }
    let place = Place::new();
    place.fake.set(|k| k.hang = true);
    let backend = place.backend();
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(all_pending(&backend));
    // Nothing starts.
    let e = backend.start(place.spec(Network::Deny)).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    std::fs::remove_file(&place.settings.podman.socket).unwrap();
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(all_pending(&backend));
}

/// [4.3-F] An allowed network that reached something at establishment
/// makes `network_policy` `Missing` and is refused at each start with
/// `allow` (C92), and the note says so.
#[tokio::test]
async fn an_allowed_network_that_reached_something_refuses_allow() {
    if as_root() {
        return;
    }
    let place = Place::new();
    place.fake.set(|k| k.net_reaches = true);
    let backend = place.backend();
    let caps = backend.establish().await.unwrap();
    assert!(
        caps.note
            .as_deref()
            .unwrap_or_default()
            .contains(ALLOW_REFUSED),
        "{:?}",
        caps.note
    );
    let policy = caps
        .protections
        .iter()
        .find(|r| r.protection == Protection::NetworkPolicy)
        .unwrap();
    assert!(
        matches!(policy.instances, Established::Missing { .. }),
        "{policy:?}"
    );
    assert!(caps.warning.is_some());
    let e = backend.start(place.spec(Network::Allow)).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    // A denied network still starts.
    backend.start(place.spec(Network::Deny)).await.unwrap();
}

// ---------------------------------------------------------------------
// Instances

async fn established(place: &Place) -> PodmanBackend {
    let backend = place.backend();
    backend.establish().await.unwrap();
    backend
}

fn instance_body(place: &Place, name: &str) -> Value {
    place
        .fake
        .bodies()
        .into_iter()
        .rev()
        .find(|b| b["name"] == name)
        .unwrap_or_else(|| panic!("no create of {name}"))
}

/// [4.3-F] The create body of an instance: its space's id, its trees at
/// the kind's paths, the Hub's paths put right in the command and the
/// environment, its labels, no network and no capability.
#[tokio::test]
async fn an_instances_container_is_made_as_planned() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let id = spec.instance_id.clone();
    let space = spec.space_id;
    backend.start(spec.clone()).await.unwrap();
    let name = container_name(&id);
    let body = instance_body(&place, &name);
    let uid = place.records.container_uid(space).await.unwrap().unwrap();
    assert_eq!(body["user"], format!("{uid}:{uid}"));
    assert_eq!(body["labels"][ROLE_LABEL], "instance");
    assert_eq!(body["labels"][SPACE_LABEL], space.to_string());
    assert_eq!(body["labels"][INSTANCE_LABEL], id.to_string());
    assert!(
        body["labels"][HUB_LABEL]
            .as_str()
            .unwrap()
            .starts_with("hub-")
    );
    assert_eq!(body["cap_add"], json!([]));
    assert_eq!(body["netns"]["nsmode"], "none");
    let bundle_in = format!("{DATA_ROOT}/data/bundles/{space}/{id}");
    let command: Vec<&str> = body["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let run = format!("{RUN_ROOT}/i/{id}");
    assert_eq!(
        command,
        [
            "exec",
            "--env",
            &format!("{run}/env"),
            "--log",
            &format!("{DATA_ROOT}/logs/{name}.log"),
            "--exit",
            &format!("{run}/exit"),
            "--",
            "/usr/bin/python3",
            &format!("{bundle_in}/app.py"),
        ]
    );
    assert_eq!(body["work_dir"], bundle_in);
    let mounts: Vec<(String, bool)> = body["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["type"] == "bind")
        .map(|m| {
            let ro = m["options"].as_array().unwrap().iter().any(|o| o == "ro");
            (m["destination"].as_str().unwrap().to_owned(), !ro)
        })
        .collect();
    for (path, writable) in [
        (run.clone(), true),
        (bundle_in.clone(), false),
        (format!("{DATA_ROOT}/data/spaces/{space}"), true),
        (format!("{DATA_ROOT}/logs/{name}.log"), true),
    ] {
        assert!(
            mounts.contains(&(path.clone(), writable)),
            "{path} in {mounts:?}"
        );
    }
    // The secret is in the environment file, not in the body.
    assert!(!body.to_string().contains("s3"));
    let env = std::fs::read_to_string(place.instance_dir(&spec).join("env")).unwrap_or_default();
    assert!(env.contains("APP_SECRET"), "{env}");
    // The log is the Hub's, reached from the Hub's own place.
    let link = openseat_exec::logs::instance_log(&place.settings.layout, &id);
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        place.trees.logs.join(format!("{name}.log"))
    );
    // The fake's conmon, alive; running once its socket is there.
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    let instance = InstanceRef::new(id.clone());
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Starting);
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    let listed = backend.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].metadata.as_ref().unwrap().space_id, space);
    // Stopped: the container, its runtime directory and its bundle are gone.
    backend
        .stop(&instance, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(place.fake.id_of(&name).is_none());
    assert!(!place.instance_dir(&spec).exists());
    assert!(backend.list().await.unwrap().is_empty());
}

/// [4.3-F] A container whose conmon is gone is deleted with force and is
/// lost only once its scope is empty or gone; until then it is not
/// decided.
#[tokio::test]
async fn a_container_whose_conmon_is_gone_is_lost_once_its_scope_is_empty() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let instance = InstanceRef::new(spec.instance_id.clone());
    let name = container_name(&spec.instance_id);
    backend.start(spec.clone()).await.unwrap();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    let id = place.fake.id_of(&name).unwrap();
    // The scope still holds a process.
    let events = openseat_exec::podman::lifetime::scope_events(&place.host.cgroup_root, me(), &id);
    std::fs::create_dir_all(events.parent().unwrap()).unwrap();
    std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
    // conmon gone: deleted with force, and not decided.
    std::fs::remove_dir_all(place.host.proc_root.join(CONMON.to_string())).unwrap();
    let e = backend.status(&instance).await.unwrap_err();
    assert!(e.message.contains("scope is not empty"), "{e}");
    assert!(place.fake.id_of(&name).is_none(), "deleted with force");
    assert!(place.fake.calls().iter().any(|c| c.starts_with("DELETE")));
    // Listed as not ready meanwhile.
    let listed = backend.list().await.unwrap();
    assert!(
        listed.is_empty() || listed[0].status == Status::Starting,
        "{listed:?}"
    );
    // Empty: lost.
    std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
    assert_eq!(
        backend.status(&instance).await.unwrap(),
        Status::Exited {
            code: None,
            reason: ExitReason::Lost
        }
    );
    // Another start time is another process: gone too.
    let spec = place.spec(Network::Deny);
    let instance = InstanceRef::new(spec.instance_id.clone());
    backend.start(spec.clone()).await.unwrap();
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    stat(&place.host.proc_root, CONMON, "conmon", 8);
    // Its scope is gone: lost at once.
    assert_eq!(
        backend.status(&instance).await.unwrap(),
        Status::Exited {
            code: None,
            reason: ExitReason::Lost
        }
    );
}

/// [4.3-F] An API that does not answer loses nothing: the status is an
/// error, nothing is deleted, and it is running again once Podman
/// answers.
#[tokio::test]
async fn an_api_that_does_not_answer_loses_nothing() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let instance = InstanceRef::new(spec.instance_id.clone());
    backend.start(spec.clone()).await.unwrap();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    place.fake.set(|k| k.hang = true);
    let e = backend.status(&instance).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(backend.list().await.is_err());
    place.fake.set(|k| k.hang = false);
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    assert!(
        place
            .fake
            .id_of(&container_name(&spec.instance_id))
            .is_some()
    );
}

/// [4.3-F] A changed start time of the socket's peer marks every instance
/// for replacement and shows the warning; each is lost once its scope is
/// empty or gone.
#[tokio::test]
async fn a_restarted_user_manager_marks_every_instance() {
    if as_root() {
        return;
    }
    let place = Place::new();
    place.peer_started(100);
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let instance = InstanceRef::new(spec.instance_id.clone());
    backend.start(spec.clone()).await.unwrap();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    // The same pid, another start time.
    place.peer_started(200);
    backend.housekeeping().await.unwrap();
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("manager restarted"), "{note}");
    assert!(note.contains(kind::RECOVER), "{note}");
    // conmon alive, yet marked: deleted with force; its scope is gone, so
    // it is lost.
    assert_eq!(
        backend.status(&instance).await.unwrap(),
        Status::Exited {
            code: None,
            reason: ExitReason::Lost
        }
    );
    assert!(
        place
            .fake
            .id_of(&container_name(&spec.instance_id))
            .is_none()
    );
}

/// [4.3-F] An address of the host missing from the rules refuses an
/// allowed network's start, before anything is made.
#[tokio::test]
async fn an_address_missing_from_the_rules_refuses_an_allowed_start() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    backend.start(place.spec(Network::Allow)).await.unwrap();
    place
        .addresses
        .lock()
        .unwrap()
        .push("198.51.100.9".parse().unwrap());
    let creates = place.fake.bodies().len();
    let e = backend.start(place.spec(Network::Allow)).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("198.51.100.9"), "{e}");
    assert_eq!(place.fake.bodies().len(), creates, "nothing was made");
    // The slice without its ranges: refused too.
    place.addresses.lock().unwrap().pop();
    place
        .props
        .lock()
        .unwrap()
        .remove(&(format!("user-{}.slice", me()), "IPAddressDeny"));
    let e = backend.start(place.spec(Network::Allow)).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
}

/// [4.3-F] An exit record that is a link, a FIFO or another owner's file
/// is ignored, and the status is taken from Podman.
#[tokio::test]
async fn an_exit_record_that_is_not_the_spaces_is_ignored() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    // A record that would claim signal 9, which Podman's 137 agrees with.
    let record = openseat_shim::exit::ExitRecord {
        status: None,
        signal: Some(9),
        oom_kills: 0,
        deadline: false,
        failed: None,
    }
    .to_text();
    for how in ["link", "fifo", "other owner"] {
        let spec = place.spec(Network::Deny);
        let instance = InstanceRef::new(spec.instance_id.clone());
        backend.start(spec.clone()).await.unwrap();
        let dir = place.instance_dir(&spec);
        let exit = dir.join("exit");
        let _ = std::fs::remove_file(&exit);
        match how {
            "link" => {
                let real = place
                    .root
                    .path()
                    .join(format!("record-{}", spec.instance_id));
                std::fs::write(&real, &record).unwrap();
                std::os::unix::fs::symlink(&real, &exit).unwrap();
            }
            "fifo" => rustix::fs::mknodat(
                rustix::fs::CWD,
                &exit,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o644),
                0,
            )
            .unwrap(),
            // The test's own file: not the space's host id.
            _ => std::fs::write(&exit, &record).unwrap(),
        }
        place.fake.end(&container_name(&spec.instance_id), 137);
        assert_eq!(
            backend.status(&instance).await.unwrap(),
            Status::Exited {
                code: Some(137),
                reason: ExitReason::Exited
            },
            "{how}"
        );
    }
}

/// [4.3-F] Housekeeping removes what a start left: a container that never
/// started, a runtime directory and a log of no container.
#[tokio::test]
async fn housekeeping_removes_leftovers() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let hub = instance_body(&place, &{
        let spec = place.spec(Network::Deny);
        backend.start(spec.clone()).await.unwrap();
        container_name(&spec.instance_id)
    })["labels"][HUB_LABEL]
        .clone();
    let left = openseat_types::id::InstanceId::new();
    let left_name = container_name(&left);
    place.fake.plant(
        &left_name,
        json!({HUB_LABEL: hub, ROLE_LABEL: "instance", INSTANCE_LABEL: left.to_string()}),
        "created",
    );
    let orphan = openseat_types::id::InstanceId::new();
    std::fs::create_dir(place.trees.run_i.join(orphan.as_str())).unwrap();
    let log = place
        .trees
        .logs
        .join(format!("{}.log", container_name(&orphan)));
    std::fs::write(&log, "old").unwrap();
    // Another Hub's container is left alone.
    place.fake.plant(
        "openseat-other",
        json!({HUB_LABEL: "hub-other", ROLE_LABEL: "instance"}),
        "created",
    );
    backend.housekeeping().await.unwrap();
    assert!(place.fake.id_of(&left_name).is_none());
    assert!(place.fake.id_of("openseat-other").is_some());
    assert!(!place.trees.run_i.join(orphan.as_str()).exists());
    assert!(!log.exists());
    // The running instance keeps everything.
    assert_eq!(backend.list().await.unwrap().len(), 1);
}

/// [4.3-F] Every id of `space_uids` held: `backend.uids_exhausted`, and
/// nothing is made.
#[tokio::test]
async fn a_start_past_the_last_space_id_is_uids_exhausted() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    place.settings.podman.space_uids = (2000, 2000);
    let backend = established(&place).await;
    backend.start(place.spec(Network::Deny)).await.unwrap();
    let creates = place.fake.bodies().len();
    let e = backend.start(place.spec(Network::Deny)).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendUidsExhausted, "{e}");
    assert_eq!(place.fake.bodies().len(), creates);
}

/// [4.3-F] A start whose image Podman does not hold is
/// `backend.image_missing`, and nothing is made.
#[tokio::test]
async fn a_missing_image_is_image_missing() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.image_missing = true);
    let e = backend.start(place.spec(Network::Deny)).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
}

/// [4.3-F] C125(2): a stored id outside `space_uids` refuses the
/// establishment.
#[tokio::test]
async fn a_stored_id_outside_the_range_refuses_establishment() {
    if as_root() {
        return;
    }
    let place = Place::new();
    place.records.set_container_uid(&StoredUid {
        space: SpaceId::new(),
        uid: 70_000,
        releasing: false,
    });
    let backend = place.backend();
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("70000"), "{e}");
    assert!(all_pending(&backend));
}

// ---------------------------------------------------------------------
// A space's removal (C132(3))

/// [4.3-F] A space's removal finds what is its by ownership: its
/// containers by its label (this Hub's only), the runtime and socket
/// directories that name its host id, and its trees by the maintenance's
/// `remove-owned`; another space's are left.
#[tokio::test]
async fn a_spaces_removal_finds_what_is_its_by_ownership() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.start(spec.clone()).await.unwrap();
    backend
        .hub_socket_dir(space, &spec.instance_id)
        .await
        .unwrap();
    let other = place.spec(Network::Deny);
    backend.start(other.clone()).await.unwrap();
    // Another Hub's container of the same space is not this Hub's.
    place.fake.plant(
        "openseat-elsewhere",
        json!({HUB_LABEL: "hub-other", SPACE_LABEL: space.to_string(), ROLE_LABEL: "instance"}),
        "running",
    );
    backend.remove_space(space).await.unwrap();
    assert!(
        place
            .fake
            .id_of(&container_name(&spec.instance_id))
            .is_none()
    );
    assert!(place.fake.id_of("openseat-elsewhere").is_some());
    assert!(
        place
            .fake
            .id_of(&container_name(&other.instance_id))
            .is_some()
    );
    assert!(!place.instance_dir(&spec).exists());
    assert!(!place.trees.run_h.join(spec.instance_id.as_str()).exists());
    assert!(place.instance_dir(&other).exists());
    let uid = place.records.container_uid(space).await.unwrap().unwrap();
    assert!(
        place.fake.bodies().iter().any(|b| {
            let words: Vec<&str> = b["command"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            words.contains(&"remove-owned") && words.contains(&uid.to_string().as_str())
        }),
        "no remove-owned of {uid}"
    );
    // A space that never had an id: nothing to do.
    backend.remove_space(SpaceId::new()).await.unwrap();
}
