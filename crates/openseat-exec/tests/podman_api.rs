//! The libpod client and the create body (piece 4.3-C, C72, C93), on a fake
//! server that answers from the fixtures of `tests/fixtures/podman/4.9.3`.
//!
//! The fake server listens on a Unix socket in a temporary directory and is
//! reached through the real connector (`socket_connector`, which goes
//! through `openseat_exec::connect`). It reads each request itself, so that
//! a test can answer with anything: a fixture, a refusal, a status libpod
//! never gives, a cut answer, an endless one, or nothing at all.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openseat_exec::connect::Owner;
use openseat_exec::podman::api::{
    self, ApiError, CALLS, Call, Client, ContainerInspect, ContainerSummary, Created, ImageInspect,
    ImageSummary, Info, MAX_BODY, MAX_LIST_BODY, PREFIX, Ping, SWAP_WARNING, Version,
};
use openseat_exec::podman::drift;
use openseat_exec::podman::spec::{
    self, ContainerPlan, DATA_ROOT, DNS_ADDRESS, FIELDS, ImageEnv, Limits, MAINT_CAPABILITIES,
    Mount, Net, PASTA_OPTIONS, PlannedVolume, RUN_ROOT, Role, SECCOMP_PATH, SHIM_PATH,
    VOLUME_FIELDS, Volumes,
};
use openseat_types::id::VolumeId;
use openseat_types::podman::{CONF_CANARY_KEY, CONF_CANARY_VALUE};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[path = "support/assumed_inspect.rs"]
mod assumed_inspect;

// ---------------------------------------------------------------------
// Fixtures

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/podman/4.9.3")
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn fixture(name: &str) -> Value {
    read_json(&fixture_dir().join(format!("{name}.json")))
}

/// The answers of the sixteen calls, the answer to a create naming an
/// absent image, the create and inspect of a container with an allowed
/// network, and the inspect of an instance before its start (created,
/// initialised).
const ANSWERS: [&str; 21] = [
    "ping",
    "info",
    "version",
    "image-inspect",
    "images",
    "tag",
    "untag",
    "create",
    "init",
    "inspect-created",
    "inspect-initialized",
    "start",
    "stop",
    "kill",
    "wait",
    "inspect",
    "list",
    "delete",
    "create-absent-image",
    "create-network",
    "inspect-network",
];

/// The fixtures that were recorded from a real Podman 4.9.3 by
/// `tests/research/record-podman-fixtures.sh`, on x86_64, all in one run
/// (the fourth research run; both architectures alike): the calls, an
/// instance's inspect created, initialised and started (`inspect`); a
/// maintenance container's create and inspect, made from
/// `maint-body.json`, created (`inspect-maint`), initialised and after its
/// run (`-started`), the same under the set-up's `containers.conf`
/// (`-conf-`), and an instance's under a `mounts.conf` that adds a default
/// mount (`inspect-default-mount-`). The manifest says the same, file by
/// file.
const RECORDED: &[&str] = &[
    "ping",
    "info",
    "version",
    "image-inspect",
    "images",
    "tag",
    "untag",
    "start",
    "stop",
    "kill",
    "wait",
    "list",
    "delete",
    "create",
    "inspect",
    "create-absent-image",
    "create-network",
    "inspect-network",
    "create-maint",
    "inspect-maint",
    "init",
    "inspect-created",
    "inspect-initialized",
    "inspect-maint-initialized",
    "inspect-maint-started",
    "inspect-maint-conf-created",
    "inspect-maint-conf-initialized",
    "inspect-maint-conf-started",
    "inspect-default-mount-created",
    "inspect-default-mount-initialized",
    "inspect-default-mount-started",
];

fn is_recorded(name: &str) -> bool {
    fixture("manifest")["fixtures"][format!("{name}.json")] == "recorded"
}

fn call_named(name: &str) -> Call {
    match name {
        "ping" => Call::Ping,
        "info" => Call::Info,
        "version" => Call::Version,
        "image_inspect" => Call::ImageInspect,
        "images" => Call::Images,
        "tag" => Call::Tag,
        "untag" => Call::Untag,
        "create" => Call::Create,
        "init" => Call::Init,
        "start" => Call::Start,
        "stop" => Call::Stop,
        "kill" => Call::Kill,
        "wait" => Call::Wait,
        "inspect" => Call::Inspect,
        "list" => Call::List,
        "delete" => Call::Delete,
        other => panic!("no call `{other}`"),
    }
}

fn fixture_of(call: Call) -> Value {
    let name = match call {
        Call::ImageInspect => "image-inspect".to_owned(),
        other => format!("{other:?}").to_lowercase(),
    };
    fixture(&name)
}

// ---------------------------------------------------------------------
// The fake server

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    body: Vec<u8>,
}

enum Reply {
    Answer {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// These bytes, then the connection is closed.
    Raw(Vec<u8>),
    /// These bytes, then nothing, the connection held open.
    RawThenHang(Vec<u8>),
    /// Nothing at all, the connection held open.
    Hang,
    /// A chunked answer that never ends; the count of bytes written.
    Endless(Arc<AtomicUsize>),
}

impl Reply {
    fn status(status: u16, body: Value) -> Reply {
        Reply::Answer {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    fn empty(status: u16) -> Reply {
        Reply::Answer {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// The response of a fixture.
    fn of(fixture: &Value) -> Reply {
        let response = &fixture["response"];
        let status = response["status"].as_u64().unwrap() as u16;
        let headers = response["headers"]
            .as_object()
            .map(|h| {
                h.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let body = if let Some(text) = response.get("text") {
            text.as_str().unwrap().as_bytes().to_vec()
        } else if let Some(body) = response.get("body") {
            serde_json::to_vec(body).unwrap()
        } else {
            Vec::new()
        };
        Reply::Answer {
            status,
            headers,
            body,
        }
    }
}

type Replier = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

struct Fake {
    _root: tempfile::TempDir,
    dir: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// What the client sent that a single plain request does not: bytes
    /// after it on the connection, or a `Transfer-Encoding` of its own.
    stray: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
        let stray = self.stray.lock().unwrap().clone();
        if !stray.is_empty() && !std::thread::panicking() {
            panic!("the client sent more than one plain request on a connection: {stray:?}");
        }
    }
}

/// Reads one request: its head, then exactly `Content-Length` bytes. A
/// `Transfer-Encoding` header, or any byte that follows the request within
/// 50 ms, is put in `stray`, and the fake fails its test when dropped.
async fn read_request(
    stream: &mut tokio::net::UnixStream,
    stray: &Mutex<Vec<String>>,
) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 || buf.len() > 1 << 20 {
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
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().ok()?;
            }
            if name.eq_ignore_ascii_case("transfer-encoding") {
                stray
                    .lock()
                    .unwrap()
                    .push(format!("{target}: Transfer-Encoding {}", value.trim()));
            }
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
    let mut extra = body.split_off(length.min(body.len()));
    if let Ok(Ok(n)) =
        tokio::time::timeout(Duration::from_millis(50), stream.read(&mut chunk)).await
    {
        extra.extend_from_slice(&chunk[..n]);
    }
    if !extra.is_empty() {
        stray
            .lock()
            .unwrap()
            .push(format!("{target}: {} bytes after the request", extra.len()));
    }
    Some(Seen {
        method,
        target,
        body,
    })
}

async fn answer(stream: &mut tokio::net::UnixStream, reply: Reply) {
    match reply {
        Reply::Answer {
            status,
            headers,
            body,
        } => {
            // An answer recorded as chunked is sent in chunks, as Podman
            // sent it: its `Transfer-Encoding` header is among `headers`.
            let chunked = headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("transfer-encoding")
                    && value.eq_ignore_ascii_case("chunked")
            });
            let mut out = format!("HTTP/1.1 {status} X\r\n");
            for (name, value) in headers {
                out.push_str(&format!("{name}: {value}\r\n"));
            }
            if chunked {
                out.push_str("Connection: close\r\n\r\n");
            } else {
                out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                ));
            }
            let _ = stream.write_all(out.as_bytes()).await;
            if chunked {
                // Two chunks, so that the client joins them.
                let (first, rest) = body.split_at(body.len() / 2);
                for part in [first, rest] {
                    if part.is_empty() {
                        continue;
                    }
                    let _ = stream
                        .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                        .await;
                    let _ = stream.write_all(part).await;
                    let _ = stream.write_all(b"\r\n").await;
                }
                let _ = stream.write_all(b"0\r\n\r\n").await;
            } else {
                let _ = stream.write_all(&body).await;
            }
            let _ = stream.shutdown().await;
        }
        Reply::Raw(bytes) => {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.shutdown().await;
        }
        Reply::RawThenHang(bytes) => {
            let _ = stream.write_all(&bytes).await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        Reply::Hang => tokio::time::sleep(Duration::from_secs(3600)).await,
        Reply::Endless(written) => {
            let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
            if stream.write_all(head).await.is_err() {
                return;
            }
            let data = vec![b' '; 65536];
            loop {
                let mut chunk = format!("{:x}\r\n", data.len()).into_bytes();
                chunk.extend_from_slice(&data);
                chunk.extend_from_slice(b"\r\n");
                if stream.write_all(&chunk).await.is_err() {
                    return;
                }
                written.fetch_add(data.len(), Ordering::SeqCst);
            }
        }
    }
}

impl Fake {
    fn start(reply: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Fake {
        // Socket paths are limited to 107 bytes.
        let root = tempfile::Builder::new()
            .prefix("ospod")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = root.path().join("rt");
        std::fs::create_dir(&dir).unwrap();
        let listener = UnixListener::bind(dir.join("podman.sock")).unwrap();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let stray: Arc<Mutex<Vec<String>>> = Arc::default();
        let reply: Replier = Arc::new(reply);
        let log = Arc::clone(&seen);
        let strays = Arc::clone(&stray);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (log, reply, strays) =
                    (Arc::clone(&log), Arc::clone(&reply), Arc::clone(&strays));
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream, &strays).await else {
                        return;
                    };
                    log.lock().unwrap().push(request.clone());
                    let r = reply(&request);
                    answer(&mut stream, r).await;
                });
            }
        });
        Fake {
            _root: root,
            dir,
            seen,
            stray,
            task,
        }
    }

    fn client(&self, timeout: Duration) -> Client {
        Client::new(
            api::socket_connector(self.dir.clone(), "podman.sock".into(), Owner::Own),
            timeout,
        )
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

const TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------
// Plans

const INSTANCE: &str = "3f2b8c1e-5d4a-4c6b-9e7f-1a2b3c4d5e6f";
const SPACE: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
const VERSION: &str = "9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d";
const IMAGE: &str = "e3cc35665ff89db570c6c2a9bf58c672cf016faf77aead5acdbd0e07d23a6b93";

fn p(text: &str) -> PathBuf {
    PathBuf::from(text)
}

/// The instance of `create-instance.json`.
fn instance_plan(image: &str) -> ContainerPlan {
    let bundle = format!("/var/lib/openseat-podman/data/bundles/{SPACE}/{VERSION}");
    let run = format!("/run/openseat-ctr/i/{INSTANCE}");
    let log = format!("/var/lib/openseat-podman/logs/instance-{INSTANCE}.log");
    let same = |path: &str, writable: bool| Mount {
        source: p(path),
        target: p(path),
        writable,
    };
    ContainerPlan {
        role: Role::Instance,
        name: format!("openseat-{INSTANCE}"),
        image_id: image.into(),
        user: (10001, 10001),
        work_dir: p(&bundle),
        image_env: ImageEnv {
            path: "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            lang: Some("C.UTF-8".into()),
        },
        mounts: vec![
            same(&bundle, false),
            same(
                "/var/lib/openseat-podman/data/envs/0a1b2c3d4e5f60718293a4b5c6d7e8f9",
                false,
            ),
            same(
                &format!("/var/lib/openseat-podman/data/spaces/{SPACE}"),
                true,
            ),
            same(&run, true),
            same(&format!("/run/openseat-ctr/h/{INSTANCE}"), true),
            same(&log, true),
        ],
        volumes: Default::default(),
        tmp_bytes: 16 << 20,
        limits: Limits {
            memory_bytes: 512 << 20,
            cpu_quota: 100_000,
            pids: 256,
        },
        network: Net::None,
        labels: BTreeMap::from([
            ("openseat.hub".into(), "fixture-hub".into()),
            ("openseat.instance_id".into(), INSTANCE.into()),
            ("openseat.space_id".into(), SPACE.into()),
            ("openseat.version_id".into(), VERSION.into()),
            (
                "openseat.spec_hash".into(),
                "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0".into(),
            ),
            ("openseat.started_at".into(), "1764936000000".into()),
            ("openseat.container_uid".into(), "10001".into()),
        ]),
        shim_args: [
            "exec",
            "--env",
            &format!("{run}/env"),
            "--log",
            &log,
            "--exit",
            &format!("{run}/exit"),
            "--",
            "/bin/sh",
            "-c",
            "exec sleep 300",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        stop_timeout: Duration::from_secs(10),
        capabilities: Vec::new(),
    }
}

/// A plan of each role, valid as it is.
fn plan(role: Role) -> ContainerPlan {
    let mut plan = instance_plan(IMAGE);
    plan.role = role;
    plan.name = format!("openseat-{}-{INSTANCE}", role.as_str());
    plan.shim_args = vec![role.shim_mode().into(), "--".into(), "/bin/true".into()];
    match role {
        Role::Instance | Role::Run => {}
        Role::Build => {
            plan.user = (9000, 9000);
            plan.mounts = vec![Mount {
                source: p("/var/lib/openseat-podman/data/envs/k"),
                target: p("/var/lib/openseat-podman/data/envs/k"),
                writable: true,
            }];
        }
        Role::Maint => {
            plan.user = (0, 0);
            plan.work_dir = p("/");
            plan.capabilities = MAINT_CAPABILITIES.to_vec();
            plan.mounts = vec![Mount {
                source: p("/var/lib/openseat-podman/data/spaces/s"),
                target: p("/var/lib/openseat-podman/data/spaces/s"),
                writable: true,
            }];
        }
        Role::Probe | Role::SelfTest => {
            plan.work_dir = p("/");
            plan.mounts = Vec::new();
        }
    }
    plan
}

/// The directory of the volumes of the plans, on the host.
const VOLUMES: &str = "/srv/openseat-volumes/podman/containers";

/// The volume `id` at `target` in `plan`, with its mount and its group, as
/// the kind plans it.
fn mount_volume(plan: &mut ContainerPlan, id: VolumeId, target: &str, read_only: bool, group: u32) {
    plan.volumes.root = p(VOLUMES);
    plan.volumes.volumes.push(PlannedVolume {
        id,
        target: p(target),
        read_only,
        group,
    });
    plan.mounts.push(Mount {
        source: p(&format!("{VOLUMES}/{id}")),
        target: p(target),
        writable: !read_only,
    });
    let groups = plan.volumes.groups_arg();
    match plan.shim_args.iter().position(|a| a == "--groups") {
        Some(at) => plan.shim_args[at + 1] = groups,
        None => {
            let ids = format!("{}:{}", plan.user.0, plan.user.1);
            let own = ["--groups".to_owned(), groups, "--as".to_owned(), ids];
            plan.shim_args.splice(1..1, own);
        }
    }
}

/// Every plan a test should look at: each role, each role that may have a
/// network with one, and those that may have volumes with one.
fn every_plan() -> Vec<ContainerPlan> {
    let mut plans = Vec::new();
    for role in [Role::Instance, Role::Run] {
        let mut with = plan(role);
        mount_volume(&mut with, VolumeId::new(), "/mnt/shared", false, 61_001);
        plans.push(with);
    }
    for role in Role::ALL {
        plans.push(plan(role));
        if role.may_have_network() {
            let mut with = plan(role);
            with.network = Net::Pasta;
            plans.push(with);
        }
    }
    plans
}

fn body(plan: &ContainerPlan) -> Value {
    spec::create_body(plan).unwrap_or_else(|e| panic!("{:?}: {e}", plan.role))
}

/// Replaces the placeholders of a fixture's body.
fn fill(value: &Value, image: &str) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), fill(v, image)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| fill(v, image)).collect()),
        Value::String(s) if s == "@IMAGE@" => json!(image),
        Value::String(s) if s == "@SHIM@" => json!(SHIM_PATH),
        Value::String(s) if s == "@SECCOMP@" => json!(SECCOMP_PATH),
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------
// Calls by fixture

#[derive(Debug)]
enum Outcome {
    Ping(Ping),
    Info(Box<Info>),
    Version(Version),
    Image(Box<ImageInspect>),
    Images(Vec<ImageSummary>),
    Created(Created),
    Code(i32),
    Container(Box<ContainerInspect>),
    Containers(Vec<ContainerSummary>),
    Done,
}

fn arg<'a>(args: &'a Value, name: &str) -> &'a str {
    args[name]
        .as_str()
        .unwrap_or_else(|| panic!("no argument `{name}`"))
}

async fn invoke(client: &Client, call: Call, args: &Value) -> Result<Outcome, ApiError> {
    Ok(match call {
        Call::Ping => Outcome::Ping(client.ping().await?),
        Call::Info => Outcome::Info(Box::new(client.info().await?)),
        Call::Version => Outcome::Version(client.version().await?),
        Call::ImageInspect => {
            Outcome::Image(Box::new(client.image_inspect(arg(args, "name")).await?))
        }
        Call::Images => Outcome::Images(client.images().await?),
        Call::Tag => {
            client
                .tag(arg(args, "image"), arg(args, "repo"), arg(args, "tag"))
                .await?;
            Outcome::Done
        }
        Call::Untag => {
            client
                .untag(arg(args, "image"), arg(args, "repo"), arg(args, "tag"))
                .await?;
            Outcome::Done
        }
        Call::Create => {
            let mut plan = instance_plan(arg(args, "image"));
            if args["network"] == "pasta" {
                plan.network = Net::Pasta;
            }
            Outcome::Created(client.create(&plan).await?)
        }
        Call::Init => {
            client.init(arg(args, "id")).await?;
            Outcome::Done
        }
        Call::Start => {
            client.start(arg(args, "id")).await?;
            Outcome::Done
        }
        Call::Stop => {
            let grace = args["grace_seconds"].as_u64().unwrap();
            client
                .stop(arg(args, "id"), Duration::from_secs(grace))
                .await?;
            Outcome::Done
        }
        Call::Kill => {
            let signal = args["signal"].as_i64().unwrap() as i32;
            client.kill(arg(args, "id"), signal).await?;
            Outcome::Done
        }
        Call::Wait => Outcome::Code(client.wait(arg(args, "id"), TIMEOUT).await?),
        Call::Inspect => Outcome::Container(Box::new(client.inspect(arg(args, "id")).await?)),
        Call::List => Outcome::Containers(client.list(arg(args, "key"), arg(args, "value")).await?),
        Call::Delete => {
            client.delete(arg(args, "id")).await?;
            Outcome::Done
        }
    })
}

fn bare(id: &Value) -> String {
    let id = id.as_str().unwrap();
    id.strip_prefix("sha256:").unwrap_or(id).to_owned()
}

fn labels_of(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

/// What the client made of an answer agrees with the answer.
fn agrees(outcome: &Outcome, response: &Value) {
    let body = &response["body"];
    match outcome {
        Outcome::Ping(ping) => {
            let header = response["headers"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("libpod-api-version"))
                .map(|(_, v)| v.as_str().unwrap().to_owned());
            assert!(header.is_some(), "the fixture has no Libpod-API-Version");
            assert_eq!(ping.libpod_api_version, header);
        }
        Outcome::Info(info) => {
            let host = &body["host"];
            assert_eq!(info.host.cgroup_manager, host["cgroupManager"]);
            assert_eq!(info.host.cgroup_version, host["cgroupVersion"]);
            assert_eq!(
                json!(info.host.cgroup_controllers),
                host["cgroupControllers"]
            );
            assert_eq!(
                json!(info.host.security.rootless),
                host["security"]["rootless"]
            );
            assert_eq!(
                json!(info.host.security.selinux_enabled),
                host["security"]["selinuxEnabled"]
            );
            assert_eq!(info.host.oci_runtime.path, host["ociRuntime"]["path"]);
            let uidmap = host["idMappings"]["uidmap"].as_array().unwrap();
            assert_eq!(info.host.id_mappings.uidmap.len(), uidmap.len());
            for (ours, theirs) in info.host.id_mappings.uidmap.iter().zip(uidmap) {
                assert_eq!(json!(ours.container_id), theirs["container_id"]);
                assert_eq!(json!(ours.host_id), theirs["host_id"]);
                assert_eq!(json!(ours.size), theirs["size"]);
            }
            assert_eq!(info.version.version, body["version"]["Version"]);
            assert!(info.version.version.starts_with("4.9."));
        }
        Outcome::Version(version) => {
            assert_eq!(version.version, body["Version"]);
            assert_eq!(version.api_version, body["ApiVersion"]);
            assert!(version.version.starts_with("4.9."));
        }
        Outcome::Image(image) => {
            assert_eq!(image.id, bare(&body["Id"]));
            assert_eq!(json!(image.config.env), body["Config"]["Env"]);
            assert_eq!(image.config.labels, labels_of(&body["Config"]["Labels"]));
        }
        Outcome::Images(images) => {
            let theirs = body.as_array().unwrap();
            assert_eq!(images.len(), theirs.len());
            for (ours, theirs) in images.iter().zip(theirs) {
                assert_eq!(ours.id, bare(&theirs["Id"]));
            }
        }
        Outcome::Created(created) => assert_eq!(created.id, bare(&body["Id"])),
        Outcome::Code(code) => {
            // Text as libpod writes it; a number if it was read as JSON.
            let wanted = match response.get("text") {
                Some(text) => text.as_str().unwrap().trim().parse::<i32>().unwrap(),
                None => body.as_i64().unwrap() as i32,
            };
            assert_eq!(*code, wanted);
        }
        Outcome::Container(container) => {
            assert_eq!(container.id, bare(&body["Id"]));
            let state = &body["State"];
            assert_eq!(json!(container.state.status), state["Status"]);
            assert_eq!(json!(container.state.running), state["Running"]);
            assert_eq!(json!(container.state.conmon_pid), state["ConmonPid"]);
            assert_eq!(json!(container.state.pid), state["Pid"]);
            // `ExitCode` only for a container that has exited.
            if state["Status"] == "exited" && state["Running"] == false {
                assert_eq!(json!(container.state.exit_code), state["ExitCode"]);
            } else {
                assert_eq!(container.state.exit_code, None);
            }
            assert_eq!(json!(container.state.oom_killed), state["OOMKilled"]);
            assert_eq!(
                container.config.labels,
                labels_of(&body["Config"]["Labels"])
            );
        }
        Outcome::Containers(containers) => {
            let theirs = body.as_array().unwrap();
            assert_eq!(containers.len(), theirs.len());
            assert!(!containers.is_empty(), "the list fixture lists nothing");
            for (ours, theirs) in containers.iter().zip(theirs) {
                assert_eq!(ours.id, bare(&theirs["Id"]));
                assert_eq!(ours.labels, labels_of(&theirs["Labels"]));
                assert_eq!(json!(ours.state), theirs["State"]);
            }
        }
        Outcome::Done => {}
    }
}

/// The body a recorded create sent, with the `HOME` every body names
/// since C127(6) where the recording was made before (nothing else of it
/// changes): the instance's working directory. Any other call's, and a
/// create recorded with `HOME`, as recorded.
///
/// The instance's creates were recorded before the roots' masks of
/// C116(1) were in every container's body (piece 4.3-F; they were in the
/// maintenance container's only): a recorded create without them is
/// taken with them added where the body puts them, after the shim's bind,
/// as `spec::root_mask` writes them and as the maintenance create was
/// recorded with them (C122(8)). They are to be recorded again with the
/// instance's body (`record-podman-fixtures.sh`).
fn as_sent_now(name: &str, recorded: &Value) -> Value {
    let mut body = recorded.clone();
    if name.starts_with("create") && body.is_object() && body["env"].get("HOME").is_none() {
        body["env"]["HOME"] = body["work_dir"].clone();
    }
    if name.starts_with("create") {
        with_masks(&mut body);
    }
    body
}

/// A create body of a role that masks the roots, with the masks put in
/// where the body has them, when it has none.
fn with_masks(body: &mut Value) {
    if body["labels"]["openseat.role"] == "maint" {
        return;
    }
    let Some(mounts) = body["mounts"].as_array_mut() else {
        return;
    };
    let masked = mounts
        .iter()
        .any(|m| m["type"] == "tmpfs" && m["destination"] != "/tmp");
    if masked {
        return;
    }
    let at = usize::from(!mounts.is_empty());
    for (n, root) in spec::ROOTS.iter().enumerate() {
        mounts.insert(at + n, spec::root_mask(root));
    }
}

/// A recorded inspect of an instance, made before the masks were in its
/// body (see [`as_sent_now`]), with each root in `HostConfig.Tmpfs` as
/// Podman 4.9.3 reported the maintenance container's masks
/// (`inspect-maint-initialized`, C122(8)).
fn with_mask_answers(name: &str, answer: &mut Value) {
    if name.contains("maint") || !answer["HostConfig"]["Tmpfs"].is_object() {
        return;
    }
    let maint =
        fixture("inspect-maint-initialized")["response"]["body"]["HostConfig"]["Tmpfs"].clone();
    for root in spec::ROOTS {
        if answer["HostConfig"]["Tmpfs"].get(root).is_none() {
            answer["HostConfig"]["Tmpfs"][root] = maint[root].clone();
        }
    }
}

fn request_body(seen: &Seen) -> Value {
    if seen.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&seen.body).unwrap()
    }
}

// ---------------------------------------------------------------------
// [4.3-C] Each call sends the method, path and body its fixture expects.

#[tokio::test]
async fn each_call_sends_what_its_fixture_expects_and_reads_its_answer() {
    for name in ANSWERS {
        let fx = fixture(name);
        let call = call_named(fx["call"].as_str().unwrap());
        let reply = fx.clone();
        let fake = Fake::start(move |_| Reply::of(&reply));
        let result = invoke(&fake.client(TIMEOUT), call, &fx["args"]).await;
        let seen = fake.seen();
        assert_eq!(seen.len(), 1, "{name}: one request, on one connection");
        let request = &fx["request"];
        assert_eq!(
            seen[0].method,
            request["method"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            seen[0].target,
            request["target"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            request_body(&seen[0]),
            as_sent_now(name, &request["body"]),
            "{name}: the body sent"
        );
        let status = fx["response"]["status"].as_u64().unwrap() as u16;
        if call.success().contains(&status) {
            let outcome = result.unwrap_or_else(|e| panic!("{name}: {e}"));
            agrees(&outcome, &fx["response"]);
        } else {
            // The create of an absent image: a refusal that names it.
            let image = arg(&fx["args"], "image");
            match result {
                Err(ApiError::Status { code, message }) => {
                    assert_eq!(code, status, "{name}");
                    assert!(message.contains(image), "{name}: {message}");
                    assert!(message.contains("/containers/create"), "{message}");
                }
                other => panic!("{name}: {other:?}"),
            }
        }
    }
}

#[test]
fn the_create_fixtures_send_the_instance_body() {
    let template = fixture("create-instance");
    for name in ["create", "create-absent-image"] {
        let fx = fixture(name);
        let image = arg(&fx["args"], "image");
        assert_eq!(
            as_sent_now(name, &fx["request"]["body"]),
            fill(&template, image),
            "{name}"
        );
    }
    // The network's: exactly what `create_body` makes for an instance
    // with `Net::Pasta`, and differing from the instance's only in the
    // network's three fields.
    let fx = fixture("create-network");
    let image = arg(&fx["args"], "image");
    let mut plan = instance_plan(image);
    plan.network = Net::Pasta;
    assert_eq!(
        as_sent_now("create-network", &fx["request"]["body"]),
        body(&plan)
    );
    let mut without = as_sent_now("create-network", &fx["request"]["body"]);
    let instance = fill(&template, image);
    for field in ["netns", "network_options", "dns_server"] {
        assert_ne!(without[field], instance[field], "{field}");
        without[field] = instance[field].clone();
    }
    assert_eq!(without, instance);
}

/// [4.3-C, finding 3] The network's inspect shows pasta and its DNS
/// server, and pasta was started with the body's options in order, every
/// port option `none`. The recorder keeps pasta's arguments only, without
/// its path and its namespace's (N-C9); a recorded answer must hold them.
#[tokio::test]
async fn an_allowed_network_is_pasta_with_the_bodys_options() {
    let fx = fixture("inspect-network");
    let fake = Fake::start({
        let fx = fx.clone();
        move |_| Reply::of(&fx)
    });
    let container = fake
        .client(TIMEOUT)
        .inspect(arg(&fx["args"], "id"))
        .await
        .unwrap();
    assert_eq!(container.id, bare(&fx["response"]["body"]["Id"]));
    let host = &fx["response"]["body"]["HostConfig"];
    assert_eq!(host["NetworkMode"], "pasta");
    assert_eq!(host["Dns"], json!([DNS_ADDRESS]));
    let arguments = fx["observed"]["pasta_arguments"].as_array();
    assert!(
        arguments.is_some() || !is_recorded("inspect-network"),
        "a recorded inspect-network.json holds pasta's arguments"
    );
    assert!(
        fx["observed"].get("pasta_command").is_none(),
        "pasta's whole command line is not kept"
    );
    if let Some(arguments) = arguments {
        let words: Vec<&str> = arguments.iter().map(|w| w.as_str().unwrap()).collect();
        assert!(
            words
                .windows(PASTA_OPTIONS.len())
                .any(|w| w == PASTA_OPTIONS),
            "pasta ran without the body's options in order: {words:?}"
        );
        for (i, word) in words.iter().enumerate() {
            if ["-t", "-u", "-T", "-U"].contains(word) {
                assert_eq!(words.get(i + 1), Some(&"none"), "{words:?}");
            }
            // Only the body's own words and `--config-net` are kept: no
            // address, interface or host name of the runner (third review,
            // A4).
            assert!(
                *word == "--config-net" || *word == "<removed>" || PASTA_OPTIONS.contains(word),
                "{word}: {words:?}"
            );
        }
    }
}

/// [4.3-C] A 404 on create names the image.
#[tokio::test]
async fn a_404_on_create_names_the_image() {
    let fake = Fake::start(|_| {
        Reply::status(
            404,
            json!({"cause": "image not known", "message": "image not known", "response": 404}),
        )
    });
    let absent = "a".repeat(64);
    let err = fake
        .client(TIMEOUT)
        .create(&instance_plan(&absent))
        .await
        .unwrap_err();
    let ApiError::Status { code: 404, message } = &err else {
        panic!("{err:?}");
    };
    assert!(message.contains(&absent), "{message}");
    assert!(
        message.contains("not in the container runtime's storage"),
        "{message}"
    );
}

// ---------------------------------------------------------------------
// [4.3-C] No other path is reachable through the client.

/// The entry of `CALLS` a request matches, by method and path; `{…}` is
/// one non-empty segment.
fn matching(seen: &Seen) -> Vec<usize> {
    let path = seen.target.strip_prefix(PREFIX).unwrap_or("<no prefix>");
    let path = path.split('?').next().unwrap();
    let parts: Vec<&str> = path.split('/').collect();
    CALLS
        .iter()
        .enumerate()
        .filter(|(_, (method, template))| {
            let wanted: Vec<&str> = template.split('/').collect();
            method.as_str() == seen.method
                && wanted.len() == parts.len()
                && wanted.iter().zip(&parts).all(|(w, p)| {
                    if w.starts_with('{') {
                        !p.is_empty()
                    } else {
                        w == p
                    }
                })
        })
        .map(|(i, _)| i)
        .collect()
}

fn decode_percent(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn query_of(seen: &Seen) -> BTreeMap<String, String> {
    seen.target
        .split_once('?')
        .map(|(_, q)| {
            q.split('&')
                .map(|pair| {
                    let (k, v) = pair.split_once('=').unwrap();
                    (decode_percent(k), decode_percent(v))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A fake that answers each call with its fixture's answer, found by path.
fn fake_by_path() -> Fake {
    let answers: Vec<Value> = Call::ALL.iter().map(|c| fixture_of(*c)).collect();
    Fake::start(move |seen| match matching(seen).as_slice() {
        [one] => Reply::of(&answers[*one]),
        _ => Reply::empty(599),
    })
}

#[tokio::test]
async fn the_client_has_exactly_the_paths_of_calls() {
    let fake = fake_by_path();
    let client = fake.client(TIMEOUT);
    for call in Call::ALL {
        let fx = fixture_of(call);
        invoke(&client, call, &fx["args"])
            .await
            .unwrap_or_else(|e| panic!("{call}: {e}"));
    }
    let seen = fake.seen();
    assert_eq!(seen.len(), CALLS.len());
    for (call, seen) in Call::ALL.iter().zip(&seen) {
        assert_eq!(
            matching(seen),
            vec![*call as usize],
            "{call}: {}",
            seen.target
        );
        assert!(
            seen.target.starts_with(&format!("{PREFIX}/")),
            "{}",
            seen.target
        );
    }
    let hit: BTreeSet<usize> = seen.iter().flat_map(matching).collect();
    assert_eq!(hit.len(), CALLS.len(), "every entry of CALLS, each once");
    // No two entries are the same.
    let distinct: BTreeSet<(String, &str)> =
        CALLS.iter().map(|(m, p)| (m.to_string(), *p)).collect();
    assert_eq!(distinct.len(), 16);
}

/// What bounds the client to `CALLS` is its structure: the functions that
/// make a target and send a request (`target`, `exchange`, `send`) are
/// private, the path of each comes only from its `Call`, and each public
/// call names one `Call`. This test cannot prove that; it is a second
/// line, a scan of the source that fails if a path literal outside `CALLS`
/// appears, if a forbidden path is named, or if a public call names no
/// `Call` or more than one. The test above checks the paths on the wire.
#[test]
fn the_client_names_no_other_path() {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/podman/api.rs"))
            .unwrap();
    let code = source.split("#[cfg(test)]\nmod tests").next().unwrap();
    let allowed: BTreeSet<&str> = CALLS.iter().map(|(_, p)| *p).chain([PREFIX]).collect();
    let mut found = Vec::new();
    let mut rest = code;
    while let Some(at) = rest.find("\"/") {
        let literal = &rest[at + 1..];
        let end = literal.find('"').unwrap();
        found.push(&literal[..end]);
        rest = &literal[end..];
    }
    assert!(found.len() >= 16, "{found:?}");
    for literal in found {
        assert!(allowed.contains(literal), "a path outside CALLS: {literal}");
    }
    for forbidden in [
        "/pull",
        "/build",
        "/exec",
        "/attach",
        "/logs",
        "/archive",
        "/volumes",
        "/networks",
        "/secrets",
        "/system",
        "/events",
        "/pods",
    ] {
        assert!(!code.contains(forbidden), "{forbidden}");
    }
    // Each public call names exactly one `Call`, its own.
    let client = code.split("impl Client {").nth(1).unwrap();
    let client = client.split("\n}\n").next().unwrap();
    let mut named = BTreeSet::new();
    for function in client.split("pub async fn ").skip(1) {
        let name = function.split('(').next().unwrap();
        let calls: BTreeSet<&str> = function
            .match_indices("Call::")
            .map(|(at, _)| {
                let rest = &function[at + 6..];
                let end = rest
                    .find(|c: char| !c.is_ascii_alphanumeric())
                    .unwrap_or(rest.len());
                &rest[..end]
            })
            .collect();
        assert_eq!(calls.len(), 1, "{name} names {calls:?}");
        named.extend(calls);
    }
    assert_eq!(named.len(), Call::ALL.len(), "{named:?}");
}

const HOSTILE_IDS: [&str; 10] = [
    "../../system/prune",
    "x/../../../v1.41/containers/create",
    "a/b",
    "x?all=true&force=true",
    "x#y",
    "%2e%2e",
    "json",
    "a b",
    "openseat-x;rm -rf /",
    "\u{202e}\u{fe0f}é",
];

#[tokio::test]
async fn a_hostile_argument_stays_one_segment_of_its_own_call() {
    let fake = fake_by_path();
    let client = fake.client(TIMEOUT);
    let mut expected: Vec<(Call, String)> = Vec::new();
    for id in HOSTILE_IDS {
        let _ = client.init(id).await;
        let _ = client.start(id).await;
        let _ = client.stop(id, Duration::from_secs(1)).await;
        let _ = client.kill(id, 15).await;
        let _ = client.wait(id, TIMEOUT).await;
        let _ = client.inspect(id).await;
        let _ = client.delete(id).await;
        let _ = client.image_inspect(id).await;
        let _ = client.tag(id, id, id).await;
        let _ = client.untag(id, "localhost/openseat/keep", id).await;
        for call in [
            Call::Init,
            Call::Start,
            Call::Stop,
            Call::Kill,
            Call::Wait,
            Call::Inspect,
            Call::Delete,
            Call::ImageInspect,
            Call::Tag,
            Call::Untag,
        ] {
            expected.push((call, id.to_owned()));
        }
    }
    let seen = fake.seen();
    assert_eq!(seen.len(), expected.len());
    for ((call, id), seen) in expected.iter().zip(&seen) {
        assert_eq!(
            matching(seen),
            vec![*call as usize],
            "{call} {id:?}: {}",
            seen.target
        );
        // The segment decodes to the argument itself.
        let path = seen
            .target
            .strip_prefix(PREFIX)
            .unwrap()
            .split('?')
            .next()
            .unwrap();
        let segment = match call {
            Call::Delete => path.rsplit('/').next().unwrap(),
            _ => path.split('/').nth(2).unwrap(),
        };
        assert_eq!(&decode_percent(segment), id, "{}", seen.target);
        // The query holds exactly the call's own keys.
        let keys: Vec<String> = query_of(seen).into_keys().collect();
        let wanted: &[&str] = match call {
            Call::Stop => &["timeout"],
            Call::Kill => &["signal"],
            Call::Wait => &["condition"],
            Call::Delete => &["force"],
            Call::Tag | Call::Untag => &["repo", "tag"],
            _ => &[],
        };
        assert_eq!(keys, wanted, "{}", seen.target);
        if matches!(call, Call::Tag) {
            assert_eq!(query_of(seen)["repo"], *id);
            assert_eq!(query_of(seen)["tag"], *id);
        }
    }
}

#[tokio::test]
async fn a_hostile_label_value_stays_in_its_filter() {
    let fake = Fake::start(|_| Reply::status(200, json!([])));
    let client = fake.client(TIMEOUT);
    let value = "x\"},\"id\":{\"y&all:false,\"";
    assert!(client.list("openseat.hub", value).await.unwrap().is_empty());
    let seen = fake.seen();
    let query = query_of(&seen[0]);
    assert_eq!(query.keys().collect::<Vec<_>>(), ["all", "filters"]);
    assert_eq!(query["all"], "true");
    let filters: Value = serde_json::from_str(&query["filters"]).unwrap();
    assert_eq!(filters, json!({"label": [format!("openseat.hub={value}")]}));
    // A key with `=` would move the boundary between key and value.
    assert!(matches!(
        client.list("openseat.hub=other", "x").await,
        Err(ApiError::Argument(_))
    ));
    assert_eq!(fake.seen().len(), 1, "nothing more was sent");
}

#[tokio::test]
async fn arguments_that_cannot_be_placed_are_refused_before_sending() {
    let fake = fake_by_path();
    let client = fake.client(TIMEOUT);
    for bad in ["", ".", "..", "a\nb", "a\0b", "a\rb"] {
        assert!(
            matches!(client.start(bad).await, Err(ApiError::Argument(_))),
            "{bad:?}"
        );
        assert!(
            matches!(client.inspect(bad).await, Err(ApiError::Argument(_))),
            "{bad:?}"
        );
    }
    let long = "a".repeat(5000);
    assert!(matches!(
        client.delete(&long).await,
        Err(ApiError::Argument(_))
    ));
    for signal in [0, -1, 65, i32::MAX] {
        assert!(matches!(
            client.kill("x", signal).await,
            Err(ApiError::Argument(_))
        ));
    }
    let mut refused = instance_plan(IMAGE);
    refused.image_id = "docker.io/library/alpine:3.20".into();
    let err = client.create(&refused).await.unwrap_err();
    assert!(
        matches!(&err, ApiError::Argument(m) if m.contains("`image`")),
        "{err:?}"
    );
    assert!(fake.seen().is_empty(), "something was sent");
}

// ---------------------------------------------------------------------
// [4.3-C] A server that does not answer gives `Timeout` after `api_timeout`.

#[tokio::test]
async fn a_server_that_does_not_answer_times_out() {
    let fake = Fake::start(|_| Reply::Hang);
    let limit = Duration::from_millis(300);
    let client = fake.client(limit);
    for call in Call::ALL {
        if call == Call::Create || call == Call::Stop || call == Call::Wait {
            continue;
        }
        let started = Instant::now();
        let err = invoke(&client, call, &fixture_of(call)["args"])
            .await
            .unwrap_err();
        let took = started.elapsed();
        assert_eq!(err, ApiError::Timeout { call, after: limit }, "{call}");
        assert!(
            took >= limit && took < Duration::from_secs(3),
            "{call}: {took:?}"
        );
        assert!(err.to_string().contains(&call.to_string()), "{err}");
    }
    // A stop waits for its grace, then `api_timeout`.
    let started = Instant::now();
    let err = client.stop("x", Duration::from_secs(1)).await.unwrap_err();
    assert!(
        matches!(err, ApiError::Timeout { call: Call::Stop, after } if after == Duration::from_millis(1300))
    );
    assert!(started.elapsed() >= Duration::from_millis(1300));
    // A wait has its caller's limit.
    let err = client
        .wait("x", Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ApiError::Timeout { call: Call::Wait, after } if after == Duration::from_millis(100))
    );
    // The create call's own limit.
    assert_eq!(client.time_limit(Call::Create), Duration::from_secs(30));
    for call in Call::ALL {
        if call != Call::Create {
            assert_eq!(client.time_limit(call), limit, "{call}");
        }
    }
}

#[tokio::test]
async fn a_server_that_sends_its_head_and_then_nothing_times_out() {
    let fake = Fake::start(|_| {
        Reply::RawThenHang(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"host\"".to_vec())
    });
    let limit = Duration::from_millis(300);
    let err = fake.client(limit).info().await.unwrap_err();
    assert_eq!(
        err,
        ApiError::Timeout {
            call: Call::Info,
            after: limit
        }
    );
}

#[tokio::test]
async fn an_absent_socket_is_unavailable_and_a_link_is_not_followed() {
    let fake = Fake::start(|_| Reply::of(&fixture("ping")));
    // Absent.
    let other = tempfile::Builder::new()
        .prefix("ospod")
        .tempdir_in("/tmp")
        .unwrap();
    let client = Client::new(
        api::socket_connector(other.path().to_owned(), "podman.sock".into(), Owner::Own),
        TIMEOUT,
    );
    let err = client.ping().await.unwrap_err();
    assert!(
        matches!(&err, ApiError::Unavailable(m) if m.contains("`GET /_ping`")),
        "{err:?}"
    );
    // A link to the live socket: refused, never connected to (C74).
    std::os::unix::fs::symlink(
        fake.dir.join("podman.sock"),
        other.path().join("podman.sock"),
    )
    .unwrap();
    let err = client.ping().await.unwrap_err();
    assert!(
        matches!(&err, ApiError::Unavailable(m) if m.contains("symbolic link")),
        "{err:?}"
    );
    // Another owner.
    let client = Client::new(
        api::socket_connector(
            fake.dir.clone(),
            "podman.sock".into(),
            Owner::Uid(Owner::Own.uid().wrapping_add(1)),
        ),
        TIMEOUT,
    );
    let err = client.ping().await.unwrap_err();
    assert!(
        matches!(&err, ApiError::Unavailable(m) if m.contains("belongs to uid")),
        "{err:?}"
    );
    assert!(fake.seen().is_empty());
}

// ---------------------------------------------------------------------
// Statuses, bad answers and the size limit

/// A refusal's body: libpod's form.
fn refusal(status: u16) -> Reply {
    Reply::status(
        status,
        json!({"cause": "some cause", "message": "libpod says no", "response": status}),
    )
}

#[tokio::test]
async fn statuses_are_mapped_as_libpod_documents_them() {
    for call in Call::ALL {
        let fx = fixture_of(call);
        let args = fx["args"].clone();
        for &code in call.success() {
            let mut answer = fx.clone();
            answer["response"]["status"] = json!(code);
            if code == 204 || code == 304 {
                answer["response"]["body"] = Value::Null;
                answer["response"].as_object_mut().unwrap().remove("body");
            }
            let fake = Fake::start(move |_| Reply::of(&answer));
            let result = invoke(&fake.client(TIMEOUT), call, &args).await;
            assert!(result.is_ok(), "{call} {code}: {result:?}");
        }
        for &code in call.refusals() {
            let fake = Fake::start(move |_| refusal(code));
            match invoke(&fake.client(TIMEOUT), call, &args).await {
                Err(ApiError::Status { code: got, message }) => {
                    assert_eq!(got, code, "{call}");
                    assert!(message.contains(&call.to_string()), "{message}");
                    assert!(message.contains("libpod says no"), "{message}");
                }
                other => panic!("{call} {code}: {other:?}"),
            }
        }
        let undocumented = [
            100, 200, 201, 202, 204, 206, 301, 302, 304, 401, 403, 405, 418, 502, 503,
        ]
        .into_iter()
        .filter(|c| !call.success().contains(c) && !call.refusals().contains(c));
        for code in undocumented {
            let mut answer = fx.clone();
            answer["response"]["status"] = json!(code);
            let fake = Fake::start(move |_| Reply::of(&answer));
            match invoke(&fake.client(TIMEOUT), call, &args).await {
                Err(ApiError::Decode(message)) if code >= 200 => {
                    assert!(message.contains(&call.to_string()), "{message}");
                    assert!(message.contains(&code.to_string()), "{message}");
                }
                // 1xx is read by the HTTP layer itself, which then reads the
                // fixture's body as the next head (not HTTP: `Decode`) or,
                // with no body, finds the connection closed before a final
                // head (`Unavailable`).
                Err(ApiError::Decode(message) | ApiError::Unavailable(message)) if code < 200 => {
                    assert!(message.contains(&call.to_string()), "{message}");
                }
                // A create deletes the container of the plan's name after an
                // answer that is not libpod's; this server answers that
                // delete the same way, so the container may be left.
                Err(ApiError::LeftOver { message, .. }) if call == Call::Create => {
                    assert!(message.contains(&call.to_string()), "{message}");
                    assert!(message.contains("may still exist"), "{message}");
                }
                other => panic!("{call} {code}: {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn a_refusal_shows_a_cut_message_and_never_the_answer() {
    let long = format!("{}SECRET-TAIL", "m".repeat(10_000));
    let body = json!({"message": long, "cause": "c", "extra": "SECRET-FIELD"});
    let fake = Fake::start(move |_| Reply::status(500, body.clone()));
    let err = fake.client(TIMEOUT).info().await.unwrap_err();
    let text = err.to_string();
    assert!(text.len() < 600, "{}", text.len());
    assert!(!text.contains("SECRET"), "{text}");
    // An answer that is not libpod's form: nothing of it.
    let fake = Fake::start(|_| Reply::Answer {
        status: 500,
        headers: Vec::new(),
        body: b"<html>SECRET</html>".to_vec(),
    });
    let err = fake.client(TIMEOUT).info().await.unwrap_err();
    assert!(!err.to_string().contains("SECRET"), "{err}");
    assert!(err.to_string().contains("no message"), "{err}");
    // A message with a newline and a quote is escaped.
    let fake = Fake::start(|_| refusal_with("line\nnext \"quoted\"\u{1b}[31m"));
    let err = fake.client(TIMEOUT).info().await.unwrap_err();
    assert!(
        !err.to_string().contains('\n') && !err.to_string().contains('\u{1b}'),
        "{err}"
    );
}

fn refusal_with(message: &str) -> Reply {
    Reply::status(500, json!({"message": message}))
}

/// A bad answer, and the call it answers.
type Case = (&'static str, Call, Box<dyn Fn() -> Reply + Send + Sync>);

#[tokio::test]
async fn an_answer_that_is_not_libpods_is_an_error_not_a_panic() {
    let cases: Vec<Case> = vec![
        (
            "not JSON",
            Call::Info,
            Box::new(|| Reply::Answer {
                status: 200,
                headers: Vec::new(),
                body: b"not json SECRET".to_vec(),
            }),
        ),
        ("empty", Call::Version, Box::new(|| Reply::empty(200))),
        (
            "a wrong kind",
            Call::Inspect,
            Box::new(|| Reply::status(200, json!({"Id": 5}))),
        ),
        (
            "an id that is not one",
            Call::Inspect,
            Box::new(|| Reply::status(200, json!({"Id": "../x"}))),
        ),
        (
            "an image id that is not one",
            Call::ImageInspect,
            Box::new(|| Reply::status(200, json!({"Id": "alpine"}))),
        ),
        (
            "a listed id that is not one",
            Call::List,
            Box::new(|| Reply::status(200, json!([{"Id": "zz"}]))),
        ),
        (
            "a list that is an object",
            Call::Images,
            Box::new(|| Reply::status(200, json!({"Id": "x"}))),
        ),
        (
            "a mapping without its size",
            Call::Info,
            Box::new(|| {
                Reply::status(
                    200,
                    json!({"host": {"idMappings": {"uidmap": [{"container_id": 0, "host_id": 1}]}}}),
                )
            }),
        ),
        (
            "a state of the wrong kind",
            Call::Inspect,
            Box::new(|| {
                Reply::status(
                    200,
                    json!({"Id": "a".repeat(64), "State": {"ConmonPid": "12"}}),
                )
            }),
        ),
        (
            "not OK",
            Call::Ping,
            Box::new(|| Reply::Answer {
                status: 200,
                headers: Vec::new(),
                body: b"NOT".to_vec(),
            }),
        ),
        (
            "not an exit code",
            Call::Wait,
            Box::new(|| Reply::Answer {
                status: 200,
                headers: Vec::new(),
                body: b"{}".to_vec(),
            }),
        ),
        (
            "a removal that failed",
            Call::Delete,
            Box::new(|| Reply::status(200, json!([{"Id": "a".repeat(64), "Err": "busy"}]))),
        ),
        (
            "cut short",
            Call::Info,
            Box::new(|| {
                Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"host\":".to_vec())
            }),
        ),
        (
            "a bad length",
            Call::Info,
            Box::new(|| Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: lots\r\n\r\n{}".to_vec())),
        ),
        (
            "not HTTP",
            Call::Info,
            Box::new(|| Reply::Raw(b"SSH-2.0-OpenSSH\r\n\r\n".to_vec())),
        ),
        (
            "a broken chunk",
            Call::Info,
            Box::new(|| {
                Reply::Raw(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n{}\r\n".to_vec(),
                )
            }),
        ),
    ];
    for (what, call, reply) in cases {
        let fake = Fake::start(move |_| reply());
        let fx = fixture_of(call);
        let err = invoke(&fake.client(TIMEOUT), call, &fx["args"])
            .await
            .expect_err(what);
        // An answer, however malformed, is `Decode` (a report of a failed
        // removal is a refusal). A connection closed before any answer is
        // `Unavailable` (`a_connection_closed_before_the_head_is_unavailable`);
        // a create answered with no id is `create_deletes_what_it_made…`.
        assert!(
            matches!(err, ApiError::Decode(_) | ApiError::Status { .. }),
            "{what}: {err:?}"
        );
        let text = err.to_string();
        assert!(text.contains(&call.to_string()), "{what}: {text}");
        assert!(!text.contains("SECRET"), "{what}: {text}");
    }
}

#[tokio::test]
async fn missing_values_are_none_never_a_safe_default() {
    let fake = Fake::start(|_| Reply::status(200, json!({"Id": "b".repeat(64)})));
    let container = fake.client(TIMEOUT).inspect(&"b".repeat(64)).await.unwrap();
    assert_eq!(container.state.status, None);
    assert_eq!(container.state.running, None);
    assert_eq!(container.state.conmon_pid, None);
    assert_eq!(container.state.exit_code, None);
    let fake = Fake::start(|_| Reply::status(200, json!({"host": {"security": {}}})));
    let info = fake.client(TIMEOUT).info().await.unwrap();
    assert_eq!(info.host.security.rootless, None);
    assert_eq!(info.host.security.selinux_enabled, None);
    assert!(info.host.id_mappings.uidmap.is_empty());
    // `null` lists and maps read as empty; added fields are ignored.
    let fake = Fake::start(|_| {
        Reply::status(
            200,
            json!({"Id": format!("sha256:{}", "c".repeat(64)), "RepoTags": null, "Labels": null,
                   "Config": {"Env": null, "Labels": null}, "NewField": {"x": 1}}),
        )
    });
    let image = fake.client(TIMEOUT).image_inspect("x").await.unwrap();
    assert_eq!(image.id, "c".repeat(64));
    assert!(image.repo_tags.is_empty() && image.labels.is_empty() && image.config.env.is_empty());
    let fake = Fake::start(|_| Reply::status(200, Value::Null));
    assert!(fake.client(TIMEOUT).images().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_over_four_mib_is_refused_without_reading_it() {
    assert_eq!(MAX_BODY, 4 << 20);
    // One that says so: refused at once, its body never awaited.
    let fake = Fake::start(|_| {
        Reply::RawThenHang(b"HTTP/1.1 200 OK\r\nContent-Length: 4194305\r\n\r\n{".to_vec())
    });
    let started = Instant::now();
    let err = fake.client(TIMEOUT).info().await.unwrap_err();
    assert!(
        matches!(&err, ApiError::Decode(m) if m.contains("longer than 4 MiB")),
        "{err:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    // One that never ends: refused after 4 MiB, long before the limit.
    let written = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&written);
    let fake = Fake::start(move |_| Reply::Endless(Arc::clone(&count)));
    let started = Instant::now();
    let err = fake.client(TIMEOUT).info().await.unwrap_err();
    assert!(
        matches!(&err, ApiError::Decode(m) if m.contains("longer than 4 MiB")),
        "{err:?}"
    );
    assert!(started.elapsed() < TIMEOUT);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let total = written.load(Ordering::SeqCst);
    assert!(total < 8 << 20, "the server wrote {total} bytes");
    // Exactly the limit is read; one byte more is not.
    for (size, ok) in [(MAX_BODY, true), (MAX_BODY + 1, false)] {
        let mut body = b"{}".to_vec();
        body.resize(size, b' ');
        let fake = Fake::start(move |_| Reply::Answer {
            status: 200,
            headers: Vec::new(),
            body: body.clone(),
        });
        let result = fake.client(TIMEOUT).version().await;
        assert_eq!(result.is_ok(), ok, "{size}: {result:?}");
    }
}

// ---------------------------------------------------------------------
// The create body: [4.3-C] for each role, every field of §3's table and
// no other.

#[test]
fn every_body_holds_exactly_the_fields() {
    assert_eq!(FIELDS.len(), FIELDS.iter().collect::<BTreeSet<_>>().len());
    for plan in every_plan() {
        let mut wanted: BTreeSet<&str> = FIELDS.iter().copied().collect();
        if !plan.volumes.volumes.is_empty() {
            wanted.extend(VOLUME_FIELDS);
        }
        let body = body(&plan);
        let keys: BTreeSet<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let extra: Vec<_> = keys.difference(&wanted).collect();
        let missing: Vec<_> = wanted.difference(&keys).collect();
        assert!(
            extra.is_empty(),
            "{:?}: fields outside FIELDS: {extra:?}",
            plan.role
        );
        assert!(
            missing.is_empty(),
            "{:?}: fields of FIELDS missing: {missing:?}",
            plan.role
        );
    }
    // What is left to libpod: the rootless user's own mapping, fields
    // whose default is the safe one (finding 8 of the first review lists
    // them), and fields no value of the body can pin in Podman 4.9, which
    // the set-up's only file decides and `drift::differences` compares
    // (C113(1), (3)): `annotations` and `sysctl` are merged key by key,
    // `timezone` "none" is the empty value the file fills, and
    // `apparmor_profile` and `selinux_opts` depend on the host. `userns`,
    // `devices` and `privileged` were pinned by the first review round,
    // `oom_score_adj` and `r_limits` by the second
    // (`the_oom_score_and_the_limits_are_the_bodys`).
    for absent in [
        "idmappings",
        "annotations",
        "cap_add_all",
        "volumes",
        "image_volumes",
        "overlay_volumes",
        "secrets",
        "volumes_from",
        "pod",
        "sysctl",
        "timezone",
        "apparmor_profile",
        "selinux_opts",
        "rootfs_propagation",
    ] {
        assert!(!FIELDS.contains(&absent), "{absent}");
    }
}

/// Checks one field's value in every body.
fn each_body(check: impl Fn(&ContainerPlan, &Value)) {
    for plan in every_plan() {
        check(&plan, &body(&plan));
    }
}

#[test]
fn the_shim_is_the_entrypoint_and_the_command_its_arguments() {
    each_body(|plan, b| {
        assert_eq!(b["entrypoint"], json!([SHIM_PATH]), "{:?}", plan.role);
        assert_eq!(b["command"], json!(plan.shim_args));
        assert_eq!(b["command"][0], plan.role.shim_mode());
        let shim = &b["mounts"][0];
        assert_eq!(
            *shim,
            json!({"destination": SHIM_PATH, "type": "bind", "source": SHIM_PATH,
                   "options": ["ro", "nosuid", "nodev"]})
        );
    });
}

#[test]
fn the_environment_is_path_lang_and_home_only() {
    each_body(|plan, b| {
        assert_eq!(b["unsetenvall"], json!(true));
        assert_eq!(b["env_host"], json!(false));
        assert_eq!(b["httpproxy"], json!(false));
        // HOME is the body's own (C127(6)): `/root` for maintenance, the
        // working directory for every other role.
        let home = if plan.role == Role::Maint {
            "/root".to_owned()
        } else {
            plan.work_dir.to_string_lossy().into_owned()
        };
        assert_eq!(
            b["env"],
            json!({"PATH": plan.image_env.path, "LANG": plan.image_env.lang, "HOME": home}),
            "{:?}",
            plan.role
        );
    });
    let mut plan = plan(Role::Instance);
    plan.image_env.lang = None;
    assert_eq!(
        body(&plan)["env"],
        json!({"PATH": plan.image_env.path, "HOME": plan.work_dir})
    );
}

#[test]
fn the_images_configuration_is_not_in_force() {
    each_body(|plan, b| {
        let role = plan.role;
        assert_eq!(b["image_volume_mode"], "ignore", "{role:?}");
        assert_eq!(b["healthconfig"], json!({"Test": ["NONE"]}), "{role:?}");
        assert_eq!(b["stop_signal"], json!(15), "{role:?}");
        assert_eq!(b["stop_timeout"], json!(plan.stop_timeout.as_secs()));
        assert_eq!(b["use_image_hosts"], json!(false));
        assert_eq!(b["use_image_resolve_conf"], json!(false));
        assert_eq!(b["publish_image_ports"], json!(false));
        assert_eq!(b["portmappings"], json!([]), "{role:?}");
        assert_eq!(b["expose"], json!({}), "{role:?}");
        assert_eq!(b["systemd"], json!("false"));
        assert_eq!(b["init"], json!(false));
        assert_eq!(b["terminal"], json!(false));
        assert_eq!(b["stdin"], json!(false));
        assert_eq!(b["remove"], json!(false));
        let shares = plan.volumes.volumes.iter().any(|v| !v.read_only);
        assert_eq!(b["umask"], json!(if shares { "0007" } else { "0077" }));
        assert_eq!(b["image"], json!(plan.image_id));
        assert_eq!(b["name"], json!(plan.name));
        assert_eq!(b["work_dir"], json!(plan.work_dir.to_str().unwrap()));
    });
    let mut plan = plan(Role::Instance);
    plan.stop_timeout = Duration::from_millis(2500);
    assert_eq!(body(&plan)["stop_timeout"], json!(3), "rounded up");
}

#[test]
fn the_sandbox_is_as_the_table_says() {
    each_body(|plan, b| {
        let role = plan.role;
        assert_eq!(b["no_new_privileges"], json!(true), "{role:?}");
        assert_eq!(b["seccomp_policy"], json!("default"), "{role:?}");
        assert_eq!(b["seccomp_profile_path"], json!(SECCOMP_PATH), "{role:?}");
        assert_eq!(SECCOMP_PATH, "/usr/lib/openseat/seccomp.json");
        assert_eq!(b["cap_drop"], json!(["ALL"]), "{role:?}");
        if role == Role::Maint {
            assert_eq!(
                b["cap_add"],
                json!(["CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID"]),
                "maintenance: exactly the four"
            );
            assert_eq!(b["user"], json!("0:0"));
        } else {
            assert_eq!(b["cap_add"], json!([]), "{role:?}");
            assert_eq!(b["user"], json!(format!("{}:{}", plan.user.0, plan.user.1)));
            assert_ne!(plan.user.0, 0);
        }
        assert_eq!(
            b["log_configuration"],
            json!({"driver": "none"}),
            "{role:?}"
        );
        assert_eq!(b["read_only_filesystem"], json!(true), "{role:?}");
        assert_eq!(b["read_only_tmpfs"], json!(false), "{role:?}");
        // The rootless user's own mapping: no `idmappings`, and `userns`
        // pinned to it rather than left to containers.conf.
        assert!(b.get("idmappings").is_none(), "{role:?}");
        assert_eq!(b["userns"], json!({"nsmode": "host"}), "{role:?}");
        assert_eq!(
            b["resource_limits"],
            json!({
                "memory": {"limit": plan.limits.memory_bytes, "swap": plan.limits.memory_bytes},
                "cpu": {"quota": plan.limits.cpu_quota, "period": 100_000},
                "pids": {"limit": plan.limits.pids},
            })
        );
    });
}

#[test]
fn the_mounts_are_the_plans_with_the_shim_and_tmp() {
    each_body(|plan, b| {
        let mounts = b["mounts"].as_array().unwrap();
        // After the shim, the roots' masks where the role has them
        // (C116(1); maintenance since piece 4.3-M, `podman_maint.rs`), and
        // that of the place of its volumes.
        let mut masks: Vec<Value> = if spec::masks_roots(plan.role) {
            spec::ROOTS
                .iter()
                .map(|root| spec::root_mask(root))
                .collect()
        } else {
            Vec::new()
        };
        if !plan.volumes.volumes.is_empty() {
            masks.push(spec::root_mask("/mnt"));
        }
        assert_eq!(mounts.len(), plan.mounts.len() + 2 + masks.len());
        assert_eq!(mounts[1..1 + masks.len()], masks[..], "{:?}", plan.role);
        for (mount, theirs) in plan.mounts.iter().zip(&mounts[1 + masks.len()..]) {
            assert_eq!(
                *theirs,
                json!({
                    "destination": mount.target.to_str().unwrap(),
                    "type": "bind",
                    "source": mount.source.to_str().unwrap(),
                    "options": [if mount.writable { "rw" } else { "ro" }, "nosuid", "nodev"],
                })
            );
        }
        assert_eq!(
            mounts[mounts.len() - 1],
            json!({"destination": "/tmp", "type": "tmpfs", "source": "tmpfs",
                   "options": ["rw", "nosuid", "nodev", format!("size={}", plan.tmp_bytes)]})
        );
        for mount in mounts {
            let options = mount["options"].as_array().unwrap();
            assert!(options.contains(&json!("nosuid")) && options.contains(&json!("nodev")));
        }
    });
}

#[test]
fn a_denied_network_is_none_and_an_allowed_one_pasta() {
    each_body(|plan, b| match plan.network {
        Net::None => {
            assert_eq!(b["netns"], json!({"nsmode": "none"}), "{:?}", plan.role);
            assert_eq!(b["network_options"], json!({}));
            assert_eq!(b["dns_server"], json!([]));
        }
        Net::Pasta => {
            assert_eq!(b["netns"], json!({"nsmode": "pasta"}));
            assert_eq!(
                b["network_options"],
                json!({"pasta": ["-t", "none", "-u", "none", "-T", "none", "-U", "none",
                                 "--no-map-gw", "--dns-forward", "169.254.1.1"]})
            );
            assert_eq!(b["dns_server"], json!(["169.254.1.1"]));
        }
    });
    assert_eq!(PASTA_OPTIONS.len(), 11);
    for role in [Role::Build, Role::Maint, Role::SelfTest] {
        let mut plan = plan(role);
        plan.network = Net::Pasta;
        assert_eq!(
            spec::create_body(&plan).unwrap_err().field,
            "netns",
            "{role:?}"
        );
    }
}

#[test]
fn the_labels_are_the_hubs_with_the_role() {
    each_body(|plan, b| {
        let mut wanted: BTreeMap<String, String> = plan.labels.clone();
        wanted.insert("openseat.role".into(), plan.role.as_str().into());
        assert_eq!(b["labels"], json!(wanted));
        for key in b["labels"].as_object().unwrap().keys() {
            assert!(key.starts_with("openseat."), "{key}");
        }
    });
}

/// [4.3-C] The instance body equals the reference fixture but for its
/// placeholders.
#[test]
fn the_instance_body_is_the_fixtures() {
    let template = fixture("create-instance");
    assert_eq!(body(&instance_plan(IMAGE)), fill(&template, IMAGE));
}

/// `create-instance.json` is the reference body IMG ran
/// (`tests/research/fixtures/podman-create.json`), with exactly these
/// differences, each because §3's table and an instance ask for it.
#[test]
fn the_instance_fixture_differs_from_the_reference_only_where_it_must() {
    let reference = read_json(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/research/fixtures/podman-create.json"),
    );
    let template = fixture("create-instance");
    let (reference, template) = (
        reference.as_object().unwrap(),
        template.as_object().unwrap(),
    );
    // Values the instance has where the reference had the experiment's.
    let differ: BTreeMap<&str, &str> = BTreeMap::from([
        ("name", "the reference's placeholder; an instance's name"),
        (
            "command",
            "the shim's arguments for an instance (`exec --env --log --exit`)",
        ),
        (
            "env",
            "the image's LANG beside PATH, and HOME the working directory (C127(6)); the \
             experiment's own variable is not the Hub's",
        ),
        (
            "labels",
            "the Hub's labels are under `openseat.` (C93), with the role and the metadata",
        ),
        (
            "work_dir",
            "an instance works in its bundle; maintenance and probes in `/`",
        ),
        (
            "mounts",
            "an instance's mounts of §3, after the roots' masks (C116(1)); `/tmp`'s size in \
             bytes",
        ),
    ]);
    // Fields of the reference that §3's table does not list.
    let dropped: BTreeSet<&str> = BTreeSet::from(["annotations"]);
    // Fields of §3's table the reference left at the default.
    let added: BTreeSet<&str> = BTreeSet::from([
        "cap_add",
        "network_options",
        "dns_server",
        "portmappings",
        "expose",
        "resource_limits",
        // Pinned by the review round (finding 8), each at the value the
        // recorded inspect shows.
        "privileged",
        "oci_runtime",
        "userns",
        "pidns",
        "ipcns",
        "utsns",
        "cgroupns",
        "cgroups_mode",
        "devices",
        "shm_size",
        "dns_search",
        "hostadd",
        "restart_policy",
        // Pinned by the second review round (C113(2)).
        "oom_score_adj",
        "r_limits",
    ]);
    for (key, value) in reference {
        if dropped.contains(key.as_str()) {
            assert!(!template.contains_key(key), "{key}");
            assert!(value == &json!({}), "{key} was not empty in the reference");
        } else if differ.contains_key(key.as_str()) {
            assert_ne!(template.get(key), Some(value), "{key} no longer differs");
        } else {
            assert_eq!(template.get(key), Some(value), "{key}");
        }
    }
    for key in template.keys() {
        if !reference.contains_key(key) {
            assert!(added.contains(key.as_str()), "{key} added without a reason");
        }
    }
    assert_eq!(
        template.len(),
        reference.len() - dropped.len() + added.len()
    );
    // The reference's own two mounts are the instance's first and last.
    let ours = template["mounts"].as_array().unwrap();
    let theirs = reference["mounts"].as_array().unwrap();
    assert_eq!(ours[0], theirs[0], "the shim");
    let mut tmp = theirs[1].clone();
    tmp["options"][3] = json!("size=16777216");
    assert_eq!(ours[ours.len() - 1], tmp, "/tmp, 16m in bytes");
}

// ---------------------------------------------------------------------
// Hostile values: none can add a field, a mount, a device, a capability
// or an option.

const HOSTILE: [&str; 14] = [
    "\"",
    "\",\"cap_add\":[\"ALL\"],\"x\":\"",
    "a,b",
    "a:b",
    "..",
    "/a/../b",
    "a\nb",
    "a\0b",
    "}{",
    "ro,suid,dev",
    "size=1g,exec",
    "\\u0000",
    "--privileged",
    "--cap-add=ALL",
];

fn long_value() -> String {
    "x".repeat(200_000)
}

/// The body's shape apart from values: its keys, the number of mounts and
/// their options, the capabilities, the network.
fn shape(b: &Value) -> Value {
    json!({
        "keys": b.as_object().unwrap().keys().collect::<Vec<_>>(),
        "mounts": b["mounts"].as_array().unwrap().iter().map(|m| {
            json!([m["type"], m["options"].as_array().unwrap().len(),
                   m["options"][0], m["options"][1], m["options"][2]])
        }).collect::<Vec<_>>(),
        "cap_add": b["cap_add"],
        "cap_drop": b["cap_drop"],
        "netns": b["netns"],
        "network_options": b["network_options"],
        "no_new_privileges": b["no_new_privileges"],
        "seccomp_profile_path": b["seccomp_profile_path"],
        "user": b["user"],
        "env_keys": b["env"].as_object().unwrap().keys().collect::<Vec<_>>(),
        "label_count": b["labels"].as_object().unwrap().len(),
    })
}

/// Either the plan is refused naming `field`, or the body has the shape
/// of the body made with the honest value, and the value sits where it
/// was put, whole.
fn hostile_case(
    field: &str,
    honest: &str,
    value: &str,
    change: impl Fn(&mut ContainerPlan, &str),
    find: impl Fn(&Value, &str) -> Value,
) {
    for role in Role::ALL {
        let mut good = plan(role);
        change(&mut good, honest);
        let mut bad = plan(role);
        change(&mut bad, value);
        let honest_shape = match spec::create_body(&good) {
            Ok(b) => {
                assert_eq!(find(&b, honest), json!(honest), "{role:?} {field}");
                shape(&b)
            }
            Err(e) => {
                // Refused for the role whatever the value (a maintenance
                // container's directory, say): so is the hostile one.
                assert_eq!(e.field, field, "{role:?}: {e}");
                assert!(spec::create_body(&bad).is_err(), "{role:?} {value:?}");
                continue;
            }
        };
        match spec::create_body(&bad) {
            Err(e) => assert_eq!(e.field, field, "{role:?} {value:?}: {e}"),
            Ok(b) => {
                assert_eq!(shape(&b), honest_shape, "{role:?} {field} {value:?}");
                assert_eq!(find(&b, value), json!(value), "{role:?} {field}");
                // Written and read again, it is the same.
                let again: Value =
                    serde_json::from_slice(&serde_json::to_vec(&b).unwrap()).unwrap();
                assert_eq!(again, b);
            }
        }
    }
}

#[test]
fn hostile_values_add_nothing() {
    let long = long_value();
    let values: Vec<&str> = HOSTILE.iter().copied().chain([long.as_str()]).collect();
    for value in values {
        hostile_case(
            "name",
            "x",
            value,
            |p, v| p.name = format!("openseat-{v}"),
            |b, _| {
                json!(
                    b["name"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("openseat-")
                        .unwrap()
                )
            },
        );
        hostile_case(
            "image",
            IMAGE,
            value,
            |p, v| p.image_id = v.into(),
            |b, _| b["image"].clone(),
        );
        hostile_case(
            "labels",
            "x",
            value,
            |p, v| {
                p.labels.insert("openseat.space_id".into(), v.into());
            },
            |b, _| b["labels"]["openseat.space_id"].clone(),
        );
        hostile_case(
            "labels",
            "x",
            value,
            |p, v| {
                p.labels.insert(format!("openseat.{v}"), "x".into());
            },
            |b, v| match b["labels"].get(format!("openseat.{v}")) {
                Some(_) => json!(v),
                None => json!(null),
            },
        );
        hostile_case(
            "env",
            "/bin",
            value,
            |p, v| p.image_env.path = v.into(),
            |b, _| b["env"]["PATH"].clone(),
        );
        hostile_case(
            "env",
            "C",
            value,
            |p, v| p.image_env.lang = Some(v.into()),
            |b, _| b["env"]["LANG"].clone(),
        );
        hostile_case(
            "command",
            "x",
            value,
            |p, v| p.shim_args.push(v.into()),
            |b, _| b["command"].as_array().unwrap().last().unwrap().clone(),
        );
        hostile_case(
            "work_dir",
            "x",
            value,
            |p, v| p.work_dir = PathBuf::from(format!("/srv/{v}")),
            |b, _| {
                json!(
                    b["work_dir"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("/srv/")
                        .unwrap()
                )
            },
        );
        hostile_case(
            "mounts",
            "x",
            value,
            |p, v| {
                p.mounts.push(Mount {
                    source: PathBuf::from(format!("{RUN_ROOT}/i/{v}")),
                    target: PathBuf::from(format!("{RUN_ROOT}/i/{v}")),
                    writable: false,
                })
            },
            |b, _| {
                let mounts = b["mounts"].as_array().unwrap();
                json!(
                    mounts[mounts.len() - 2]["source"]
                        .as_str()
                        .unwrap()
                        .strip_prefix(&format!("{RUN_ROOT}/i/"))
                        .unwrap()
                )
            },
        );
        hostile_case(
            "mounts",
            "x",
            value,
            |p, v| {
                p.mounts.push(Mount {
                    source: PathBuf::from(format!("{DATA_ROOT}/logs/{v}.log")),
                    target: PathBuf::from(format!("{DATA_ROOT}/logs/{v}.log")),
                    writable: true,
                })
            },
            |b, _| {
                let mounts = b["mounts"].as_array().unwrap();
                json!(
                    mounts[mounts.len() - 2]["destination"]
                        .as_str()
                        .unwrap()
                        .strip_prefix(&format!("{DATA_ROOT}/logs/"))
                        .unwrap()
                        .strip_suffix(".log")
                        .unwrap()
                )
            },
        );
    }
}

#[test]
fn hostile_values_in_the_plan_are_refused_where_they_could_mean_something() {
    let refused = |field: &str, change: &dyn Fn(&mut ContainerPlan)| {
        for role in Role::ALL {
            let mut plan = plan(role);
            change(&mut plan);
            let err = spec::create_body(&plan).expect_err(field);
            assert_eq!(err.field, field, "{role:?}: {err}");
            assert!(err.to_string().contains(field), "{err}");
        }
    };
    // Names and ids.
    refused("name", &|p| p.name = "other-name".into());
    refused("name", &|p| p.name = "openseat-".into());
    refused("name", &|p| p.name = "openseat-a/b".into());
    refused("image", &|p| {
        p.image_id = "docker.io/library/alpine:3.20".into()
    });
    refused("image", &|p| p.image_id = "e3cc35665ff8".into());
    refused("image", &|p| p.image_id = IMAGE.to_uppercase());
    // Paths.
    for bad in [
        "relative", "/a/../b", "/a/./b", "/a//b", "/a/", "/a\nb", "/a\0b",
    ] {
        refused("work_dir", &|p| p.work_dir = PathBuf::from(bad));
        refused("mounts", &|p| {
            p.mounts.push(Mount {
                source: PathBuf::from(bad),
                target: PathBuf::from(bad),
                writable: false,
            })
        });
    }
    // Mounts over what the body or the runtime holds.
    for target in [
        "/",
        "/usr",
        "/usr/lib/openseat",
        SHIM_PATH,
        "/usr/lib/openseat/shim/x",
        "/tmp",
        "/tmp/x",
        "/proc",
        "/proc/sys",
        "/sys",
        "/dev",
        "/dev/sda",
    ] {
        refused("mounts", &|p| {
            p.mounts.push(Mount {
                source: PathBuf::from(target),
                target: PathBuf::from(target),
                writable: true,
            })
        });
    }
    refused("mounts", &|p| {
        let m = Mount {
            source: PathBuf::from(format!("{RUN_ROOT}/i/x")),
            target: PathBuf::from(format!("{RUN_ROOT}/i/x")),
            writable: false,
        };
        p.mounts.push(m.clone());
        p.mounts.push(m);
    });
    refused("mounts", &|p| p.tmp_bytes = 0);
    // Labels.
    refused("labels", &|p| {
        p.labels.insert("org.other".into(), "x".into());
    });
    refused("labels", &|p| {
        p.labels.insert("openseat.role".into(), "maint".into());
    });
    refused("labels", &|p| {
        p.labels.remove("openseat.hub");
    });
    refused("labels", &|p| {
        p.labels.insert("openseat.Upper".into(), "x".into());
    });
    // The shim's mode and arguments.
    refused("command", &|p| p.shim_args = Vec::new());
    refused("command", &|p| p.shim_args[0] = "selftest-not".into());
    refused("command", &|p| p.shim_args.push("a\0b".into()));
    // Limits.
    refused("resource_limits", &|p| p.limits.memory_bytes = 0);
    refused("resource_limits", &|p| p.limits.cpu_quota = 999);
    refused("resource_limits", &|p| p.limits.pids = 0);
    refused("stop_timeout", &|p| {
        p.stop_timeout = Duration::from_secs(2 * 86_400)
    });
}

#[test]
fn users_and_capabilities_follow_the_role() {
    for role in Role::ALL {
        let mut p = plan(role);
        if role == Role::Maint {
            p.user = (10001, 10001);
            assert_eq!(spec::create_body(&p).unwrap_err().field, "user");
            let mut p = plan(role);
            p.capabilities = vec!["CHOWN"];
            assert_eq!(spec::create_body(&p).unwrap_err().field, "cap_add");
            let mut p = plan(role);
            p.capabilities.push("SYS_ADMIN");
            assert_eq!(spec::create_body(&p).unwrap_err().field, "cap_add");
            let mut p = plan(role);
            p.work_dir = PathBuf::from("/srv");
            assert_eq!(spec::create_body(&p).unwrap_err().field, "work_dir");
        } else {
            for user in [(0, 0), (0, 10001), (10001, 0)] {
                p.user = user;
                assert_eq!(spec::create_body(&p).unwrap_err().field, "user", "{role:?}");
            }
            let mut p = plan(role);
            p.capabilities = vec!["CHOWN"];
            assert_eq!(
                spec::create_body(&p).unwrap_err().field,
                "cap_add",
                "{role:?}"
            );
        }
    }
    let mut probe = plan(Role::Probe);
    probe.work_dir = PathBuf::from("/srv");
    assert_eq!(spec::create_body(&probe).unwrap_err().field, "work_dir");
}

// ---------------------------------------------------------------------
// Which fixtures are recorded

#[test]
fn the_manifest_says_which_fixtures_are_recorded() {
    let manifest = fixture("manifest");
    assert_eq!(manifest["podman"], "4.9.3");
    let listed = manifest["fixtures"].as_object().unwrap();
    let mut files: BTreeSet<String> = std::fs::read_dir(fixture_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(files.remove("manifest.json"));
    let names: BTreeSet<String> = listed.keys().cloned().collect();
    assert_eq!(
        files, names,
        "every fixture is in the manifest, and only those"
    );
    for answer in ANSWERS {
        assert!(names.contains(&format!("{answer}.json")), "{answer}");
    }
    assert_eq!(listed["create-instance.json"], "reference");
    let recorded: BTreeSet<String> = listed
        .iter()
        .filter(|(_, source)| *source == "recorded")
        .map(|(name, _)| name.trim_end_matches(".json").to_owned())
        .collect();
    let said: BTreeSet<String> = RECORDED.iter().map(|s| s.to_string()).collect();
    assert_eq!(recorded, said, "RECORDED and the manifest disagree");
    for answer in ANSWERS {
        let fx = fixture(answer);
        let source = &listed[&format!("{answer}.json")];
        assert!(
            source == "recorded" || source == "documentation",
            "{answer}: {source}"
        );
        assert_eq!(&fx["source"], source, "{answer}: the file and the manifest");
        if source == "documentation" {
            assert!(
                fx["note"]
                    .as_str()
                    .unwrap()
                    .starts_with("Written from the documentation, not recorded."),
                "{answer}"
            );
        }
    }
}

// ---------------------------------------------------------------------
// The review round of 4.3-C: mounts as §3's mount table and C91 give them
// (finding 1).

fn same(path: &str, writable: bool) -> Mount {
    Mount {
        source: p(path),
        target: p(path),
        writable,
    }
}

fn refused_mount(role: Role, mounts: &[Mount]) -> String {
    let mut plan = plan(role);
    plan.mounts.extend_from_slice(mounts);
    let err = spec::create_body(&plan).expect_err("a mount outside the table was accepted");
    assert_eq!(err.field, "mounts", "{role:?}: {err}");
    err.reason
}

#[test]
fn the_reviews_probes_are_refused() {
    let space = format!("{DATA_ROOT}/data/spaces/{SPACE}");
    for role in Role::ALL {
        // The runtime's API socket directory, read-write.
        refused_mount(role, &[same("/run/openseat-podman", true)]);
        // Podman's storage, and the runtime user's home.
        refused_mount(
            role,
            &[same(
                "/var/lib/openseat-runtime/.local/share/containers",
                true,
            )],
        );
        refused_mount(role, &[same("/var/lib/openseat-runtime", false)]);
        // The root.
        refused_mount(role, &[same("/", false)]);
        // The Hub's own trees.
        refused_mount(role, &[same("/var/lib/openseat", false)]);
        refused_mount(role, &[same("/run/openseat/h/x", true)]);
        refused_mount(role, &[same("/etc", false)]);
    }
    // A target under the writable space mount: below a place, for any
    // role (N-C3).
    for role in Role::ALL {
        let reason = refused_mount(role, &[same(&format!("{space}/sub"), false)]);
        assert!(reason.contains("not a place"), "{reason}");
    }
    // And a source mounted elsewhere than at itself.
    let reason = refused_mount(
        Role::Instance,
        &[Mount {
            source: p(&format!("{RUN_ROOT}/i/x")),
            target: p("/srv/x"),
            writable: true,
        }],
    );
    assert!(reason.contains("same path inside as outside"), "{reason}");
}

#[test]
fn sources_are_the_places_of_the_table() {
    use spec::{Place, place_of};
    let d = |rest: &str| format!("{DATA_ROOT}/{rest}");
    let r = |rest: &str| format!("{RUN_ROOT}/{rest}");
    let cases: Vec<(String, Option<Place>)> = vec![
        (d("data/bundles/s/b"), Some(Place::Bundle)),
        (d("data/envs/k"), Some(Place::Env)),
        (d("data/spaces/s"), Some(Place::SpaceData)),
        (d("data/runs/r/work"), Some(Place::RunTree)),
        (d("data/runs/r/output"), Some(Place::RunTree)),
        (d("logs/instance-x.log"), Some(Place::Log)),
        (d("transfer/op"), Some(Place::Transfer)),
        (r("i/x"), Some(Place::RunDir)),
        (r("h/x"), Some(Place::HubSocketDir)),
        (r("b/x"), Some(Place::ProxySocketDir)),
        (d("data/bundles/s"), Some(Place::DataTree)),
        (d("data/runs/r"), Some(Place::DataTree)),
        // Nothing below a place, where content's entries may be links
        // (N-C3).
        (d("data/spaces/s/deeper"), None),
        (d("data/spaces/s/a/openseat-podman"), None),
        (d("data/envs/k/x"), None),
        (d("data/bundles/s/b/x"), None),
        (d("data/runs/r/work/x"), None),
        (d("data/runs/r/other"), None),
        (d("data/runs/r/output/x/y"), None),
        (d("data/bundles"), None),
        (d("data/envs"), None),
        (d("data/runs"), None),
        (DATA_ROOT.into(), None),
        (d("data"), None),
        (d("data/spaces"), None),
        (d("data/other/x"), None),
        (d("logs"), None),
        (d("logs/x"), None),
        (d("logs/.log"), None),
        (d("logs/a/b.log"), None),
        (d("transfer"), None),
        (d("transfer/op/x"), None),
        (d("other"), None),
        (RUN_ROOT.into(), None),
        (r("i"), None),
        (r("i/x/y"), None),
        (r("x/y"), None),
        (format!("{DATA_ROOT}x/data/spaces/s"), None),
        (format!("{RUN_ROOT}x/i/x"), None),
        ("/".into(), None),
    ];
    for (path, place) in cases {
        assert_eq!(place_of(&path), place, "{path}");
    }
    assert_eq!(DATA_ROOT, "/var/lib/openseat-podman");
    assert_eq!(RUN_ROOT, "/run/openseat-ctr");
}

#[test]
fn read_only_and_role_rules_follow_the_table() {
    let d = |rest: &str| format!("{DATA_ROOT}/{rest}");
    for role in Role::ALL {
        if role == Role::Maint {
            continue;
        }
        // A bundle is read-only.
        refused_mount(role, &[same(&d("data/bundles/s/other"), true)]);
        // A transfer directory and any other tree are maintenance's.
        refused_mount(role, &[same(&d("transfer/op"), true)]);
        refused_mount(role, &[same(&d("data/spaces/s/deeper"), true)]);
    }
    // An environment is read-only but for its own build.
    for role in [Role::Instance, Role::Run, Role::Probe, Role::SelfTest] {
        refused_mount(role, &[same(&d("data/envs/other"), true)]);
    }
    assert!(spec::check(&plan(Role::Build)).is_ok());
    // Maintenance: one tree or runtime directory, one transfer, one log.
    let mut maint = plan(Role::Maint);
    maint.mounts = vec![
        same(&d("data/bundles/s/b"), true),
        same(&d("transfer/op"), true),
        same(&d("logs/maint-x.log"), true),
    ];
    assert_eq!(spec::check(&maint), Ok(()));
    for tree in [
        "data/bundles/s",
        "data/runs/r",
        "data/spaces/s",
        "data/envs/k",
    ] {
        maint.mounts = vec![same(&d(tree), true)];
        assert_eq!(spec::check(&maint), Ok(()), "{tree}");
    }
    // Nothing deeper, for maintenance either (N-C3).
    refused_mount(Role::Maint, &[same(&d("data/spaces/s/deeper/still"), true)]);
    maint.mounts = vec![same(&format!("{RUN_ROOT}/i/x"), true)];
    assert_eq!(spec::check(&maint), Ok(()));
    refused_mount(Role::Maint, &[same(&d("data/envs/k"), false)]);
    refused_mount(Role::Maint, &[same(&format!("{RUN_ROOT}/i/x"), true)]);
    refused_mount(Role::Maint, &[same(&format!("{RUN_ROOT}/h/x"), true)]);
    let mut two = plan(Role::Maint);
    two.mounts = vec![same(&d("transfer/a"), true), same(&d("transfer/b"), true)];
    assert_eq!(spec::check(&two).unwrap_err().field, "mounts");
    // No mount inside another, the same one twice included.
    let mut nested = plan(Role::Maint);
    nested.mounts = vec![
        same(&d("data/spaces/s"), true),
        same(&d("transfer/op"), true),
    ];
    assert_eq!(spec::check(&nested), Ok(()));
    let mut twice = plan(Role::Instance);
    twice.mounts.push(twice.mounts[0].clone());
    let err = spec::check(&twice).unwrap_err();
    assert!(err.reason.contains("one inside the other"), "{err}");
}

// ---------------------------------------------------------------------
// Total sizes (finding 4).

#[test]
fn the_totals_are_bounded_as_go_writes_them() {
    use spec::{
        MAX_BODY_BYTES, MAX_COMMAND_BYTES, MAX_ENV_BYTES, MAX_IMAGE_LABEL_BYTES, MAX_LABEL_BYTES,
        MAX_LISTED_BYTES, MAX_LISTED_CONTAINERS, MAX_MOUNT_BYTES,
    };
    // The arithmetic of `list` (also asserted in `spec`): the image's
    // labels are counted (N-C1), with the `:` and `,` of 64 Hub labels.
    const {
        assert!(
            MAX_COMMAND_BYTES
                + MAX_LABEL_BYTES
                + 130
                + MAX_IMAGE_LABEL_BYTES
                + MAX_MOUNT_BYTES / 2
                + 2048
                <= MAX_LISTED_BYTES
        );
        assert!(MAX_LISTED_BYTES * MAX_LISTED_CONTAINERS <= MAX_LIST_BODY);
        assert!(MAX_LISTED_BYTES * (MAX_LISTED_CONTAINERS + 1) > MAX_LIST_BODY);
        assert!(
            MAX_COMMAND_BYTES + MAX_LABEL_BYTES + MAX_ENV_BYTES + MAX_MOUNT_BYTES + 4096
                <= MAX_BODY_BYTES
        );
    }
    // The command: many short arguments add up.
    let mut many = plan(Role::Instance);
    many.shim_args = vec!["exec".into()];
    many.shim_args.extend((0..3000).map(|_| "ab".to_owned()));
    assert_eq!(spec::check(&many).unwrap_err().field, "command");
    // `<` is 6 bytes in Go's JSON: 1,400 of them are 8,402.
    let mut angled = plan(Role::Instance);
    angled.shim_args.push("<".repeat(1400));
    assert_eq!(spec::check(&angled).unwrap_err().field, "command");
    angled.shim_args.pop();
    angled.shim_args.push("a".repeat(1400));
    assert_eq!(spec::check(&angled), Ok(()));
    // The labels.
    let mut labels = plan(Role::Instance);
    for i in 0..40 {
        labels
            .labels
            .insert(format!("openseat.l{i}"), "v".repeat(100));
    }
    assert_eq!(spec::check(&labels).unwrap_err().field, "labels");
    // The environment.
    let mut env = plan(Role::Instance);
    env.image_env.path = "/".repeat(3000);
    env.image_env.lang = Some("&".repeat(300));
    assert_eq!(spec::check(&env).unwrap_err().field, "env");
    // The mounts.
    let mut mounts = plan(Role::Instance);
    for i in 0..9 {
        mounts
            .mounts
            .push(same(&format!("{RUN_ROOT}/i/{i}{}", "x".repeat(500)), true));
    }
    assert_eq!(spec::check(&mounts).unwrap_err().field, "mounts");
    // The largest plan `check` accepts still makes a body under the bound,
    // and its part of `list` stays under `MAX_LISTED_BYTES`.
    let mut big = plan(Role::Instance);
    let room = |used: usize, max: usize| (max - used) / 6 - 8;
    let command = spec::go_json_len("exec") + 3;
    big.shim_args.truncate(1);
    big.shim_args
        .push("<".repeat(room(command, MAX_COMMAND_BYTES)));
    assert_eq!(spec::check(&big), Ok(()));
    let b = body(&big);
    let size = serde_json::to_vec(&b).unwrap().len();
    assert!(size <= MAX_BODY_BYTES, "{size}");
    assert_eq!(MAX_IMAGE_LABEL_BYTES, 16 * 1024);
    assert_eq!(MAX_LISTED_CONTAINERS, 936);
}

// ---------------------------------------------------------------------
// The client's answers (findings 2, 5, 6, 7, 9, 10).

const WARNING: &str = "Your kernel does not support pids limit capabilities or the cgroup is \
                       not mounted. PIDs limit discarded.";

#[tokio::test]
async fn a_warning_on_create_deletes_the_container_and_fails() {
    let created = fixture("create");
    let deleted = fixture("delete");
    let id = bare(&created["response"]["body"]["Id"]);
    let fake = Fake::start(move |seen| {
        if seen.method == "POST" {
            let mut answer = created.clone();
            answer["response"]["status"] = json!(201);
            answer["response"]["body"]["Warnings"] =
                json!([format!("{WARNING}\n\u{1b}[31m{}", "w".repeat(1000))]);
            Reply::of(&answer)
        } else {
            Reply::of(&deleted)
        }
    });
    let err = fake
        .client(TIMEOUT)
        .create(&instance_plan(IMAGE))
        .await
        .unwrap_err();
    let ApiError::Warning(message) = &err else {
        panic!("{err:?}");
    };
    assert!(message.contains(WARNING), "{message}");
    assert!(message.contains("it was deleted"), "{message}");
    assert!(
        message.contains(&id) && message.contains(IMAGE),
        "{message}"
    );
    assert!(
        !message.contains('\n') && !message.contains('\u{1b}'),
        "{message}"
    );
    assert!(message.len() < 1000, "cut: {}", message.len());
    let seen = fake.seen();
    assert_eq!(seen.len(), 2, "the create and the delete");
    assert_eq!(seen[1].method, "DELETE");
    assert_eq!(
        seen[1].target,
        format!("{PREFIX}/containers/{id}?force=true"),
        "the container just made, by its id"
    );
    // A delete that fails is another error, which names the container
    // that may be left (N-C5).
    let created = fixture("create");
    let fake = Fake::start(move |seen| {
        if seen.method == "POST" {
            let mut answer = created.clone();
            answer["response"]["status"] = json!(201);
            answer["response"]["body"]["Warnings"] = json!([WARNING]);
            Reply::of(&answer)
        } else {
            refusal(500)
        }
    });
    let err = fake
        .client(TIMEOUT)
        .create(&instance_plan(IMAGE))
        .await
        .unwrap_err();
    match &err {
        ApiError::LeftOver { name, message } => {
            assert_eq!(name, &format!("openseat-{INSTANCE}"));
            assert!(message.contains("deleting it failed"), "{message}");
            assert!(message.contains("may still exist"), "{message}");
            assert!(message.contains(WARNING), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // A delete that finds nothing (404): nothing is left.
    let created = fixture("create");
    let fake = Fake::start(move |seen| {
        if seen.method == "POST" {
            let mut answer = created.clone();
            answer["response"]["status"] = json!(201);
            answer["response"]["body"]["Warnings"] = json!([WARNING]);
            Reply::of(&answer)
        } else {
            refusal(404)
        }
    });
    let err = fake
        .client(TIMEOUT)
        .create(&instance_plan(IMAGE))
        .await
        .unwrap_err();
    assert!(matches!(&err, ApiError::Warning(_)), "{err:?}");
    // No warning: the container is kept.
    let created = fixture("create");
    let fake = Fake::start(move |_| {
        let mut answer = created.clone();
        answer["response"]["status"] = json!(201);
        Reply::of(&answer)
    });
    let made = fake
        .client(TIMEOUT)
        .create(&instance_plan(IMAGE))
        .await
        .unwrap();
    assert!(made.warnings.is_empty());
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn a_delete_report_with_any_err_is_not_removed() {
    let full = "a".repeat(64);
    for err in [
        json!({}),
        json!(""),
        json!("busy"),
        json!(0),
        json!(false),
        json!([]),
        json!({"msg": "x"}),
    ] {
        let reply = json!([{"Id": full, "Err": err}]);
        let fake = Fake::start(move |_| Reply::status(200, reply.clone()));
        let result = fake.client(TIMEOUT).delete(&full).await;
        assert!(
            matches!(&result, Err(ApiError::Status { code: 200, .. })),
            "{err}: {result:?}"
        );
    }
    for ok in [json!([{"Id": full}]), json!([{"Id": full, "Err": null}])] {
        let fake = Fake::start(move |_| Reply::status(200, ok.clone()));
        fake.client(TIMEOUT).delete(&full).await.unwrap();
    }
    // A report about another container.
    let other = json!([{"Id": "b".repeat(64)}]);
    let fake = Fake::start(move |_| Reply::status(200, other.clone()));
    assert!(fake.client(TIMEOUT).delete(&full).await.is_err());
    // [N-C6] Exactly one report, with a full id: none, two, one without an
    // id or with one that is not one, and an empty answer are not removals,
    // by id or by name.
    let name = format!("openseat-{INSTANCE}");
    let other = "b".repeat(64);
    let cases: Vec<(&str, Value)> = vec![
        ("no report", json!([])),
        ("null", Value::Null),
        ("two reports", json!([{"Id": full}, {"Id": other}])),
        ("no id", json!([{"Err": null}])),
        ("not an id", json!([{"Id": name}])),
    ];
    for (what, reply) in cases {
        for asked in [full.clone(), name.clone()] {
            let reply = reply.clone();
            let fake = Fake::start(move |_| Reply::status(200, reply.clone()));
            let result = fake.client(TIMEOUT).delete(&asked).await;
            assert!(
                matches!(&result, Err(ApiError::Decode(_))),
                "{what}, {asked}: {result:?}"
            );
        }
    }
    let fake = Fake::start(|_| Reply::empty(200));
    let result = fake.client(TIMEOUT).delete(&name).await;
    assert!(matches!(&result, Err(ApiError::Decode(_))), "{result:?}");
    // By name: one report with a full id is a removal.
    let one = json!([{"Id": full, "Err": null}]);
    let fake = Fake::start(move |_| Reply::status(200, one.clone()));
    fake.client(TIMEOUT).delete(&name).await.unwrap();
    // 204 without a report, as libpod before 4.0 answered.
    let fake = Fake::start(|_| Reply::empty(204));
    fake.client(TIMEOUT).delete(&name).await.unwrap();
}

#[tokio::test]
async fn list_refuses_an_empty_value_and_pattern_characters() {
    let fake = Fake::start(|_| Reply::status(200, json!([])));
    let client = fake.client(TIMEOUT);
    for (key, value) in [
        ("openseat.hub", ""),
        ("openseat.*", "x"),
        ("openseat.h?b", "x"),
        ("openseat.[h]", "x"),
        ("openseat.hub=x", "x"),
        ("openseat.Hub", "x"),
        ("org.other", "x"),
        ("openseat.hub", "*"),
        ("openseat.hub", "a?"),
        ("openseat.hub", "[a-z]"),
        ("openseat.hub", "a]"),
        ("openseat.hub", "a\\b"),
        ("openseat.hub", "a=b"),
    ] {
        assert!(
            matches!(client.list(key, value).await, Err(ApiError::Argument(_))),
            "{key} {value}"
        );
    }
    assert!(fake.seen().is_empty(), "nothing was sent");
    assert!(client.list("openseat.hub", "fixture-hub").await.is_ok());
}

#[tokio::test]
async fn a_huge_grace_is_cut_to_a_day_and_a_short_one_is_not_zero() {
    let fake = Fake::start(|_| Reply::empty(204));
    let client = fake.client(TIMEOUT);
    for grace in [
        Duration::MAX,
        Duration::from_secs(u64::MAX),
        Duration::from_secs(90_000),
    ] {
        client.stop("x", grace).await.unwrap();
    }
    client.stop("x", Duration::from_millis(1)).await.unwrap();
    client.stop("x", Duration::ZERO).await.unwrap();
    let timeouts: Vec<String> = fake
        .seen()
        .iter()
        .map(|s| query_of(s)["timeout"].clone())
        .collect();
    assert_eq!(timeouts, ["86400", "86400", "86400", "1", "0"]);
    assert_eq!(api::MAX_STOP_GRACE, Duration::from_secs(86_400));
}

#[tokio::test]
async fn inspect_answers_about_the_container_asked_for() {
    let fx = fixture("inspect");
    let body = fx["response"]["body"].clone();
    let id = bare(&body["Id"]);
    let name = body["Name"].as_str().unwrap().to_owned();
    let fake = Fake::start(move |_| Reply::status(200, body.clone()));
    let client = fake.client(TIMEOUT);
    client.inspect(&id).await.unwrap();
    client.inspect(&name).await.unwrap();
    for other in [
        "b".repeat(64),
        "openseat-other".to_owned(),
        id[..12].to_owned(),
    ] {
        assert!(
            matches!(client.inspect(&other).await, Err(ApiError::Decode(_))),
            "{other}"
        );
    }
}

#[tokio::test]
async fn wait_passes_on_only_an_exit_status() {
    for (text, ok) in [
        ("0", Some(0)),
        ("137", Some(137)),
        ("255", Some(255)),
        ("-1", None),
        ("256", None),
        ("-2147483648", None),
        ("99999999999", None),
    ] {
        let fake = Fake::start(move |_| Reply::Answer {
            status: 200,
            headers: Vec::new(),
            body: text.as_bytes().to_vec(),
        });
        let result = fake.client(TIMEOUT).wait("x", TIMEOUT).await;
        match ok {
            Some(code) => assert_eq!(result, Ok(code), "{text}"),
            None => assert!(
                matches!(result, Err(ApiError::Decode(_))),
                "{text}: {result:?}"
            ),
        }
    }
}

#[tokio::test]
async fn the_exit_code_of_a_container_that_runs_is_none() {
    let id = "c".repeat(64);
    let state = |status: &str, running: bool, code: i32| json!({"Id": id, "State": {"Status": status, "Running": running, "ExitCode": code}});
    for (answer, wanted) in [
        (state("running", true, 0), None),
        (state("created", false, 0), None),
        (state("paused", false, 0), None),
        (state("exited", true, 0), None),
        (state("exited", false, 3), Some(3)),
        (state("stopped", false, 0), Some(0)),
        (
            json!({"Id": id, "State": {"Status": "exited", "ExitCode": 1}}),
            None,
        ),
    ] {
        let reply = answer.clone();
        let fake = Fake::start(move |_| Reply::status(200, reply.clone()));
        let container = fake.client(TIMEOUT).inspect(&id).await.unwrap();
        assert_eq!(container.state.exit_code, wanted, "{answer}");
    }
    let hub = json!({"openseat.hub": "h"});
    let listed = json!([
        {"Id": id, "Labels": hub, "State": "running", "Exited": false, "ExitCode": 0},
        {"Id": id, "Labels": hub, "State": "exited", "Exited": true, "ExitCode": 2},
        {"Id": id, "Labels": hub, "State": "created", "ExitCode": 0},
    ]);
    let fake = Fake::start(move |_| Reply::status(200, listed.clone()));
    let codes: Vec<Option<i32>> = fake
        .client(TIMEOUT)
        .list("openseat.hub", "h")
        .await
        .unwrap()
        .iter()
        .map(|c| c.exit_code)
        .collect();
    assert_eq!(codes, [None, Some(2), None]);
}

#[tokio::test]
async fn a_malformed_answer_is_decode() {
    for raw in [
        b"SSH-2.0-OpenSSH\r\n\r\n".to_vec(),
        b"HTTP/1.1 200 OK\r\nBad Header\r\n\r\n".to_vec(),
        b"HTTP/1.1 2000 OK\r\n\r\n".to_vec(),
        format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "x".repeat(1 << 20)).into_bytes(),
    ] {
        let fake = Fake::start(move |_| Reply::Raw(raw.clone()));
        let err = fake.client(TIMEOUT).info().await.unwrap_err();
        assert!(
            matches!(&err, ApiError::Decode(m) if m.contains("`GET /info`")),
            "{err:?}"
        );
    }
}

/// A list may be as large as the Hub's largest number of containers
/// makes it: more than `MAX_BODY`, up to `MAX_LIST_BODY`.
#[tokio::test]
async fn a_list_may_be_larger_than_other_answers() {
    assert_eq!(MAX_LIST_BODY, 32 << 20);
    let entry = json!({"Id": "d".repeat(64), "Labels": {"openseat.hub": "h", "openseat.x": "y".repeat(4000)}});
    let many: Vec<Value> = (0..1500).map(|_| entry.clone()).collect();
    let list = Value::Array(many);
    assert!(serde_json::to_vec(&list).unwrap().len() > MAX_BODY);
    let fake = Fake::start(move |_| Reply::status(200, list.clone()));
    let found = fake
        .client(TIMEOUT)
        .list("openseat.hub", "h")
        .await
        .unwrap();
    assert_eq!(found.len(), 1500);
}

/// Bytes after the one request the stand-in expects fail its test.
#[tokio::test]
async fn the_stand_in_fails_on_bytes_after_the_request() {
    let fake = Fake::start(|_| Reply::of(&fixture("ping")));
    let mut stream = tokio::net::UnixStream::connect(fake.dir.join("podman.sock"))
        .await
        .unwrap();
    stream
        .write_all(b"GET /v4.0.0/libpod/_ping HTTP/1.1\r\nHost: d\r\n\r\nGET /x HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer).await;
    assert!(!fake.stray.lock().unwrap().is_empty());
    fake.stray.lock().unwrap().clear();
}

// ---------------------------------------------------------------------
// The second review of 4.3-C.

/// [N-C5] A create answered 201 without a container's id deletes the
/// container it made by the plan's name; if that fails, the error names
/// the container that may be left.
#[tokio::test]
async fn create_deletes_what_it_made_when_the_answer_names_no_container() {
    let name = format!("openseat-{INSTANCE}");
    let full = "a".repeat(64);
    for made in [
        json!({"Warnings": []}),
        json!({"Id": "../x", "Warnings": []}),
        json!({"Id": 5}),
        json!("not an object"),
    ] {
        // The delete works.
        let (answer, removed) = (made.clone(), json!([{"Id": full}]));
        let fake = Fake::start(move |seen| {
            if seen.method == "POST" {
                Reply::status(201, answer.clone())
            } else {
                Reply::status(200, removed.clone())
            }
        });
        let err = fake
            .client(TIMEOUT)
            .create(&instance_plan(IMAGE))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ApiError::Decode(m) if m.contains("was deleted") && m.contains(&name)),
            "{made}: {err:?}"
        );
        let seen = fake.seen();
        assert_eq!(seen.len(), 2, "{made}");
        assert_eq!(seen[1].method, "DELETE");
        assert_eq!(
            seen[1].target,
            format!("{PREFIX}/containers/{name}?force=true")
        );
        // The delete fails: a container may be left.
        let answer = made.clone();
        let fake = Fake::start(move |seen| {
            if seen.method == "POST" {
                Reply::status(201, answer.clone())
            } else {
                refusal(500)
            }
        });
        let err = fake
            .client(TIMEOUT)
            .create(&instance_plan(IMAGE))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ApiError::LeftOver { name: n, message }
                if n == &name && message.contains("may still exist")),
            "{made}: {err:?}"
        );
        // The delete finds nothing: nothing is left.
        let answer = made.clone();
        let fake = Fake::start(move |seen| {
            if seen.method == "POST" {
                Reply::status(201, answer.clone())
            } else {
                refusal(404)
            }
        });
        let err = fake
            .client(TIMEOUT)
            .create(&instance_plan(IMAGE))
            .await
            .unwrap_err();
        assert!(matches!(&err, ApiError::Decode(_)), "{made}: {err:?}");
    }
}

/// [N-C8] Podman's warning that swap cannot be limited is refused like
/// any other, and the message says what the operator changes. Other
/// warnings carry no such advice.
#[tokio::test]
async fn the_swap_warning_says_what_to_change() {
    let swap = "Your kernel does not support swap limit capabilities or the cgroup is not \
                mounted. Memory limited without swap.";
    assert!(swap.starts_with(SWAP_WARNING));
    for (warning, advised) in [(swap, true), (WARNING, false)] {
        let created = fixture("create");
        let deleted = fixture("delete");
        let fake = Fake::start(move |seen| {
            if seen.method == "POST" {
                let mut answer = created.clone();
                answer["response"]["status"] = json!(201);
                answer["response"]["body"]["Warnings"] = json!([warning]);
                Reply::of(&answer)
            } else {
                Reply::of(&deleted)
            }
        });
        let err = fake
            .client(TIMEOUT)
            .create(&instance_plan(IMAGE))
            .await
            .unwrap_err();
        let ApiError::Warning(message) = &err else {
            panic!("{err:?}");
        };
        assert!(message.contains("it was deleted"), "{message}");
        assert_eq!(message.contains("swapaccount=0"), advised, "{message}");
        assert_eq!(message.contains("memory.swap.max"), advised, "{message}");
    }
    assert!(api::warning_advice(swap).is_some());
    assert!(api::warning_advice(WARNING).is_none());
}

/// [N-C6] `list` refuses an answer that lists a container without the
/// label asked for, or with another value of it.
#[tokio::test]
async fn list_refuses_a_container_without_the_label_asked_for() {
    let id = "e".repeat(64);
    for labels in [
        json!(null),
        json!({}),
        json!({"openseat.hub": "other-hub"}),
        json!({"openseat.hub": "fixture-hub-2"}),
        json!({"openseat.hubx": "fixture-hub"}),
        json!({"openseat.hub": ""}),
    ] {
        let fx = fixture("list");
        let mut body = fx["response"]["body"].clone();
        body.as_array_mut()
            .unwrap()
            .push(json!({"Id": id, "Labels": labels}));
        let fake = Fake::start(move |_| Reply::status(200, body.clone()));
        let result = fake
            .client(TIMEOUT)
            .list("openseat.hub", "fixture-hub")
            .await;
        assert!(
            matches!(&result, Err(ApiError::Decode(m)) if m.contains(&id)),
            "{labels}: {result:?}"
        );
    }
    let fx = fixture("list");
    let fake = Fake::start(move |_| Reply::of(&fx));
    let listed = fake
        .client(TIMEOUT)
        .list("openseat.hub", "fixture-hub")
        .await
        .unwrap();
    assert!(!listed.is_empty());
}

/// [N-C7] A connection closed before the answer's head is whole is the
/// service going away: `Unavailable`. Once the head is read, a cut body is
/// the answer's: `Decode`.
#[tokio::test]
async fn a_connection_closed_before_the_head_is_unavailable() {
    for raw in [
        Vec::new(),
        b"HTTP/1.1 200 OK\r\nContent-Le".to_vec(),
        b"HTTP/1.1 100 Continue\r\n\r\n".to_vec(),
    ] {
        let shown = String::from_utf8_lossy(&raw).into_owned();
        let fake = Fake::start(move |_| Reply::Raw(raw.clone()));
        let err = fake.client(TIMEOUT).info().await.unwrap_err();
        assert!(
            matches!(&err, ApiError::Unavailable(m) if m.contains("`GET /info`")),
            "{shown:?}: {err:?}"
        );
    }
    let fake = Fake::start(|_| {
        Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"host\":".to_vec())
    });
    let err = fake.client(TIMEOUT).info().await.unwrap_err();
    assert!(matches!(&err, ApiError::Decode(_)), "{err:?}");
}

fn image_with(labels: Value, config_labels: Value) -> ImageInspect {
    let mut body = fixture("image-inspect")["response"]["body"].clone();
    body["Labels"] = labels;
    body["Config"]["Labels"] = config_labels;
    serde_json::from_value(body).unwrap()
}

/// [N-C1] An image with a label under `openseat.`, or with labels of more
/// than 16 KiB as Go writes them, is unusable; one at the bound is not.
#[test]
fn check_image_bounds_the_images_labels() {
    use spec::{MAX_IMAGE_LABEL_BYTES, labels_len};
    let recorded: ImageInspect =
        serde_json::from_value(fixture("image-inspect")["response"]["body"].clone()).unwrap();
    api::check_image(&recorded).unwrap();
    for (labels, config) in [
        (json!({"openseat.hub": "x"}), json!(null)),
        (json!(null), json!({"openseat.role": "instance"})),
        (json!({"org.x": "y", "openseat.": ""}), json!({})),
    ] {
        let err = api::check_image(&image_with(labels.clone(), config)).unwrap_err();
        assert!(
            matches!(&err, ApiError::ImageUnusable(m) if m.contains("openseat.")),
            "{labels}: {err:?}"
        );
    }
    // Exactly the bound: one label whose value fills it.
    let fill = |extra: usize, c: &str| {
        let key = "org.example.big".to_owned();
        let base = labels_len(&BTreeMap::from([(key.clone(), String::new())]));
        let room = MAX_IMAGE_LABEL_BYTES - base;
        let unit = spec::go_json_len(c) - 2;
        let value = c.repeat(room / unit + extra);
        BTreeMap::from([(key, value)])
    };
    let at = fill(0, "a");
    assert_eq!(labels_len(&at), MAX_IMAGE_LABEL_BYTES);
    api::check_image(&image_with(json!(at), json!(null))).unwrap();
    let over = fill(1, "a");
    assert!(matches!(
        api::check_image(&image_with(json!(null), json!(over))),
        Err(ApiError::ImageUnusable(m)) if m.contains("16384")
    ));
    // `<` is 6 bytes as Go writes it.
    let angled = BTreeMap::from([("org.x".to_owned(), "<".repeat(2800))]);
    assert!(labels_len(&angled) > MAX_IMAGE_LABEL_BYTES);
    assert!(api::check_image(&image_with(json!(angled), json!(null))).is_err());
    // A key in both maps counts once, with its longer value.
    let half = BTreeMap::from([("org.x".to_owned(), "a".repeat(10_000))]);
    api::check_image(&image_with(json!(half), json!(half))).unwrap();
    let other = BTreeMap::from([("org.y".to_owned(), "a".repeat(10_000))]);
    assert!(api::check_image(&image_with(json!(half), json!(other))).is_err());
}

/// [N-C1] The largest container `check` and `check_image` allow stays
/// within `MAX_LISTED_BYTES` in `list` and `MAX_INSPECTED_BYTES` in
/// `inspect`: the recorded answers, grown to every bound.
#[test]
fn the_largest_container_fits_list_and_inspect() {
    use spec::{
        MAX_COMMAND_BYTES, MAX_ENV_BYTES, MAX_IMAGE_LABEL_BYTES, MAX_INSPECTED_BYTES,
        MAX_LABEL_BYTES, MAX_LISTED_BYTES, MAX_MOUNT_BYTES,
    };
    // Each grown part as Go writes it, made of `<` (6 bytes each).
    let angled = |bytes: usize| "<".repeat((bytes - 2) / 6);
    let mut labels = serde_json::Map::new();
    for i in 0..63 {
        labels.insert(format!("openseat.l{i:02}"), json!(""));
    }
    labels.insert(
        "openseat.big".into(),
        json!(angled(MAX_LABEL_BYTES - 64 * 16)),
    );
    labels.insert(
        "org.image".into(),
        json!(angled(MAX_IMAGE_LABEL_BYTES - 16)),
    );
    let command = vec![json!(angled(MAX_COMMAND_BYTES - 16))];
    let target = |i: usize| {
        format!(
            "{RUN_ROOT}/i/{i:02}{}",
            "a".repeat(MAX_MOUNT_BYTES / 2 / 64 - 30)
        )
    };
    // Go escapes `<` as 6 bytes; serde writes it as 1, so count Go's.
    let go_len = |value: &Value| {
        let text = serde_json::to_string(value).unwrap();
        text.len() + 5 * text.matches('<').count()
    };

    let mut entry = fixture("list")["response"]["body"][0].clone();
    entry["Labels"] = Value::Object(labels.clone());
    entry["Command"] = json!(command);
    entry["Mounts"] = json!((0..64).map(target).collect::<Vec<_>>());
    let listed = go_len(&entry);
    assert!(listed <= MAX_LISTED_BYTES, "{listed}");
    assert!(
        listed > MAX_LISTED_BYTES / 2,
        "the parts were grown: {listed}"
    );

    let mut inspect = fixture("inspect")["response"]["body"].clone();
    inspect["Config"]["Labels"] = Value::Object(labels);
    inspect["Config"]["Cmd"] = json!(command);
    inspect["Args"] = json!(command);
    inspect["Config"]["Env"] = json!([
        angled(MAX_ENV_BYTES),
        format!("HOME={}", "a".repeat(4090)),
        "HOSTNAME=x"
    ]);
    let mount = inspect["Mounts"][0].clone();
    inspect["Mounts"] = json!(
        (0..66)
            .map(|i| {
                let mut m = mount.clone();
                m["Source"] = json!(target(i));
                m["Destination"] = json!(target(i));
                m
            })
            .collect::<Vec<_>>()
    );
    inspect["HostConfig"]["Binds"] = json!(
        (0..66)
            .map(|i| format!("{}:{}:ro,rprivate,nosuid,nodev,rbind", target(i), target(i)))
            .collect::<Vec<_>>()
    );
    let inspected = go_len(&inspect);
    assert!(inspected <= MAX_INSPECTED_BYTES, "{inspected}");
    assert!(inspected > 60 * 1024, "the parts were grown: {inspected}");
}

/// [N-C2] Every body pins the OOM score and the limits on open files and
/// processes (C113(2)); the limit is sent as the number Go reads as -1.
#[test]
fn the_oom_score_and_the_limits_are_the_bodys() {
    assert_eq!(spec::OOM_SCORE_ADJ, 500);
    each_body(|plan, b| {
        assert_eq!(b["oom_score_adj"], json!(500), "{:?}", plan.role);
        assert_eq!(
            b["r_limits"],
            json!([
                {"type": "nofile", "soft": u64::MAX, "hard": u64::MAX},
                {"type": "nproc", "soft": u64::MAX, "hard": u64::MAX},
            ]),
            "{:?}",
            plan.role
        );
        let text = serde_json::to_string(b).unwrap();
        assert_eq!(text.matches("18446744073709551615").count(), 4);
        assert_eq!(u64::MAX as i64, -1);
    });
}

// ---------------------------------------------------------------------
// [N-C2, C113(3); 4.3-C third review A1, A5] What the runtime made,
// compared with the plan.

fn recorded_info() -> Info {
    serde_json::from_value(fixture("info")["response"]["body"].clone()).unwrap()
}

/// The answer of a recorded inspect, as JSON.
fn recorded_body(name: &str) -> Value {
    let mut answer = fixture(name)["response"]["body"].clone();
    with_mask_answers(name, &mut answer);
    answer
}

/// The plan each recorded instance was made from: the instance's body
/// (`inspect`, `inspect-created`, `inspect-initialized`, and under the
/// name the recorder gave it, `inspect-default-mount-*`), or with an
/// allowed network (`inspect-network`).
fn plan_of(name: &str) -> ContainerPlan {
    let network = name == "inspect-network";
    let create = if network { "create-network" } else { "create" };
    let image = fixture(create)["args"]["image"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut plan = instance_plan(&image);
    if network {
        plan.network = Net::Pasta;
    }
    if name.starts_with("inspect-default-mount-") {
        plan.name = recorded_body(name)["Name"].as_str().unwrap().to_owned();
    }
    plan
}

/// The runtime service's hard limits when the container was recorded: the
/// recorder keeps them in `observed.service_limits`. A recording made
/// before it did (the one of 4.3-C's second round) has none; then the
/// numbers of the answer stand in, and this file's zero-differences test
/// shows nothing about these two limits (the hostile cases still do).
fn service_of(name: &str) -> drift::ServiceLimits {
    let fx = fixture(name);
    let observed = &fx["observed"]["service_limits"];
    if observed.is_object() {
        return drift::ServiceLimits {
            open_files: observed["open_files"].as_u64().unwrap(),
            processes: observed["processes"].as_u64().unwrap(),
        };
    }
    let limit = |n: &str| {
        let list = fx["response"]["body"]["HostConfig"]["Ulimits"]
            .as_array()
            .unwrap();
        let hard = list.iter().find(|u| u["Name"] == n).unwrap()["Hard"]
            .as_i64()
            .unwrap();
        u64::try_from(hard).unwrap_or(u64::MAX)
    };
    drift::ServiceLimits {
        open_files: limit("RLIMIT_NOFILE"),
        processes: limit("RLIMIT_NPROC"),
    }
}

fn differs(body: &Value, info: &Info, plan: &ContainerPlan, name: &str) -> Vec<&'static str> {
    let container: ContainerInspect = serde_json::from_value(body.clone()).unwrap();
    drift::differences(&container, info, plan, &service_of(name), false)
        .iter()
        .map(|d| d.what)
        .collect()
}

/// The recorded containers, made by Podman 4.9.3 from the current body,
/// do not differ from their plans in anything `drift` compares. It reads
/// the fixtures as the manifest marks them: a fixture written from the
/// documentation cannot show that nothing differs.
#[test]
fn the_recorded_containers_do_not_differ_from_their_plans() {
    let info = recorded_info();
    assert_eq!(info.host.security.apparmor_enabled, Some(false));
    assert_eq!(info.host.security.selinux_enabled, Some(false));
    for name in ["inspect-initialized", "inspect", "inspect-network"] {
        assert!(
            is_recorded(name) && is_recorded("info"),
            "{name}: only a recorded answer can show that nothing differs"
        );
        let container: ContainerInspect = serde_json::from_value(recorded_body(name)).unwrap();
        let found = drift::differences(&container, &info, &plan_of(name), &service_of(name), false);
        assert_eq!(found, [], "{name}");
    }
}

/// Every key of every body `spec` makes, walked down to a path that
/// `drift::COMPARED` or `drift::NOT_COMPARED` names. A field added to the
/// body later fails here until it is compared or said not comparable.
#[test]
fn every_field_of_the_body_is_compared_or_said_not_comparable() {
    let compared: BTreeSet<&str> = drift::COMPARED.iter().map(|(p, _)| *p).collect();
    let not: BTreeSet<&str> = drift::NOT_COMPARED.iter().map(|(p, _)| *p).collect();
    assert_eq!(compared.len(), drift::COMPARED.len(), "a path twice");
    assert_eq!(not.len(), drift::NOT_COMPARED.len(), "a path twice");
    assert!(
        compared.is_disjoint(&not),
        "{:?}",
        compared.intersection(&not)
    );
    for (path, why) in drift::NOT_COMPARED {
        assert!(why.len() > 40, "{path}: say why, and what stands in");
    }
    // [C120(1), third review C3] Into every array: an array of objects
    // element by element, each named by its `type` (`mounts[bind]`), or
    // `*` where it has none; a list of options option by option, each
    // named by its word before any `=`. An array of anything else is one
    // value. A listed path covers the object under it, never an array.
    fn walk(
        value: &Value,
        path: String,
        listed: &BTreeSet<&str>,
        used: &mut BTreeSet<String>,
        unlisted: &mut Vec<String>,
    ) {
        let mut leaf = |path: String| {
            if listed.contains(path.as_str()) {
                used.insert(path);
            } else {
                unlisted.push(path);
            }
        };
        match value {
            Value::Array(items) if !items.is_empty() && items.iter().all(Value::is_object) => {
                for item in items {
                    let kind = item["type"].as_str().unwrap_or("*");
                    walk(item, format!("{path}[{kind}]"), listed, used, unlisted);
                }
            }
            Value::Array(items) if path.ends_with(".options") => {
                for item in items {
                    let word = item.as_str().unwrap_or("?");
                    let word = word.split('=').next().unwrap_or(word);
                    leaf(format!("{path}[{word}]"));
                }
            }
            _ if listed.contains(path.as_str()) => {
                used.insert(path);
            }
            Value::Object(fields) if !fields.is_empty() => {
                for (key, value) in fields {
                    let inner = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(value, inner, listed, used, unlisted);
                }
            }
            _ => leaf(path),
        }
    }
    let listed: BTreeSet<&str> = compared.union(&not).copied().collect();
    let mut used = BTreeSet::new();
    for plan in every_plan() {
        let mut unlisted = Vec::new();
        walk(
            &body(&plan),
            String::new(),
            &listed,
            &mut used,
            &mut unlisted,
        );
        assert!(
            unlisted.is_empty(),
            "{:?}: fields of the body that `drift` neither compares nor says it cannot: {unlisted:?}",
            plan.role
        );
    }
    let stale: Vec<&&str> = listed.iter().filter(|p| !used.contains(**p)).collect();
    assert!(stale.is_empty(), "listed but in no body: {stale:?}");
}

type Change = Box<dyn Fn(&mut Value)>;

fn set(pointer: &'static str, value: Value) -> Change {
    Box::new(move |b| *b.pointer_mut(pointer).unwrap() = value.clone())
}

fn push(pointer: &'static str, value: Value) -> Change {
    Box::new(move |b| {
        b.pointer_mut(pointer)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .push(value.clone())
    })
}

/// One answer per compared field that differs from the recorded one in
/// just that field: (body path, what `drift` reports, the change).
fn hostile_answers() -> Vec<(&'static str, &'static str, Change)> {
    let env_path: Change = Box::new(|b| {
        for e in b["Config"]["Env"].as_array_mut().unwrap() {
            if e.as_str().unwrap().starts_with("PATH=") {
                *e = json!("PATH=/tmp:/usr/bin");
            }
        }
    });
    let volume: Change = Box::new(|b| {
        let mut volume = b["Mounts"][1].clone();
        volume["Type"] = json!("volume");
        volume["Destination"] = json!("/data");
        b["Mounts"].as_array_mut().unwrap().push(volume);
    });
    let no_nosuid: Change = Box::new(|b| b["Mounts"][2]["Options"] = json!(["nodev", "rbind"]));
    vec![
        ("name", "the name", set("/Name", json!("openseat-other"))),
        ("image", "the image", set("/Image", json!("f".repeat(64)))),
        (
            "entrypoint",
            "the entrypoint",
            set("/Config/Entrypoint", json!("/bin/sh")),
        ),
        (
            "entrypoint",
            "the entrypoint",
            set("/Config/Entrypoint", Value::Null),
        ),
        (
            "command",
            "the command",
            set("/Config/Cmd", json!(["exec"])),
        ),
        (
            "command",
            "the command",
            set("/Args", json!(["exec", "--", "/bin/sh"])),
        ),
        (
            "unsetenvall",
            "the environment",
            push("/Config/Env", json!("container=podman")),
        ),
        ("env", "the environment", env_path),
        (
            "env",
            "the environment",
            push("/Config/Env", json!("LANG=C")),
        ),
        (
            "env_host",
            "the environment",
            push("/Config/Env", json!("USER=runner")),
        ),
        (
            "httpproxy",
            "the environment",
            push("/Config/Env", json!("http_proxy=x")),
        ),
        ("user", "the user", set("/Config/User", json!("0:0"))),
        (
            "work_dir",
            "the working directory",
            set("/Config/WorkingDir", json!("/")),
        ),
        (
            "cap_drop",
            "the capabilities",
            set("/BoundingCaps", json!(["CAP_KILL"])),
        ),
        (
            "cap_add",
            "the capabilities",
            set("/EffectiveCaps", json!(["CAP_CHOWN"])),
        ),
        (
            "cap_add",
            "the capabilities",
            Box::new(|b| {
                b.as_object_mut().unwrap().remove("EffectiveCaps");
            }),
        ),
        (
            "privileged",
            "privilege",
            set("/HostConfig/Privileged", json!(true)),
        ),
        (
            "no_new_privileges",
            "the security options",
            set("/HostConfig/SecurityOpt", json!([])),
        ),
        (
            "no_new_privileges",
            "the security options",
            push("/HostConfig/SecurityOpt", json!("seccomp=unconfined")),
        ),
        (
            "oci_runtime",
            "the OCI runtime",
            set("/OCIRuntime", json!("runc")),
        ),
        (
            "read_only_filesystem",
            "the read-only root",
            set("/HostConfig/ReadonlyRootfs", json!(false)),
        ),
        ("umask", "the umask", set("/Config/Umask", json!("0022"))),
        (
            "groups",
            "the groups",
            push("/HostConfig/GroupAdd", json!("61001")),
        ),
        (
            "userns",
            "the user namespace",
            set("/HostConfig/UsernsMode", json!("private")),
        ),
        (
            "pidns",
            "the process namespace",
            set("/HostConfig/PidMode", json!("host")),
        ),
        (
            "ipcns",
            "the IPC namespace",
            set("/HostConfig/IpcMode", json!("host")),
        ),
        (
            "utsns",
            "the host-name namespace",
            set("/HostConfig/UTSMode", json!("host")),
        ),
        (
            "cgroupns",
            "the cgroup namespace",
            set("/HostConfig/CgroupMode", json!("host")),
        ),
        (
            "cgroups_mode",
            "the cgroups mode",
            set("/HostConfig/Cgroups", json!("disabled")),
        ),
        (
            "devices",
            "the devices",
            set("/HostConfig/Devices", json!([{"PathOnHost": "/dev/fuse"}])),
        ),
        (
            "shm_size",
            "the shared memory size",
            set("/HostConfig/ShmSize", json!(1)),
        ),
        (
            "oom_score_adj",
            "the OOM score",
            set("/HostConfig/OomScoreAdj", json!(0)),
        ),
        (
            "r_limits[nofile].soft",
            "the limits on open files and processes",
            set("/HostConfig/Ulimits/0/Soft", json!(1024)),
        ),
        (
            "r_limits[nofile].hard",
            "the limits on open files and processes",
            set("/HostConfig/Ulimits/0/Hard", json!(1024)),
        ),
        (
            "r_limits[nofile].type",
            "the limits on open files and processes",
            set("/HostConfig/Ulimits/0/Name", json!("RLIMIT_MEMLOCK")),
        ),
        (
            "r_limits[nproc].soft",
            "the limits on open files and processes",
            set("/HostConfig/Ulimits/1/Soft", json!(4096)),
        ),
        (
            "r_limits[nproc].hard",
            "the limits on open files and processes",
            set("/HostConfig/Ulimits/1/Hard", json!(4096)),
        ),
        (
            "r_limits[nproc].type",
            "the limits on open files and processes",
            set("/HostConfig/Ulimits/1/Name", json!("RLIMIT_NOFILE")),
        ),
        (
            "r_limits[nproc].type",
            "the limits on open files and processes",
            push(
                "/HostConfig/Ulimits",
                json!({"Name": "RLIMIT_MEMLOCK", "Soft": -1, "Hard": -1}),
            ),
        ),
        (
            "netns",
            "the network",
            set("/HostConfig/NetworkMode", json!("host")),
        ),
        (
            "dns_server",
            "the name servers",
            set("/HostConfig/Dns", json!(["192.0.2.1"])),
        ),
        (
            "dns_search",
            "the search domains",
            set("/HostConfig/DnsSearch", json!(["corp"])),
        ),
        (
            "hostadd",
            "the extra hosts",
            set("/HostConfig/ExtraHosts", json!(["x:192.0.2.1"])),
        ),
        (
            "publish_image_ports",
            "the published ports",
            set("/HostConfig/PublishAllPorts", json!(true)),
        ),
        (
            "portmappings",
            "the published ports",
            set(
                "/HostConfig/PortBindings",
                json!({"80/tcp": [{"HostPort": "8080"}]}),
            ),
        ),
        ("image_volume_mode", "the mounts", volume),
        (
            "healthconfig",
            "the health check",
            set("/Config/Healthcheck", json!({"Test": ["CMD", "true"]})),
        ),
        (
            "init",
            "the first process",
            Box::new(|b| b["HostConfig"]["Init"] = json!(true)),
        ),
        (
            "init",
            "the first process",
            set("/Path", json!("/run/podman-init")),
        ),
        ("terminal", "the terminal", set("/Config/Tty", json!(true))),
        (
            "stdin",
            "standard input",
            set("/Config/OpenStdin", json!(true)),
        ),
        (
            "resource_limits.memory.limit",
            "the memory limit",
            set("/HostConfig/Memory", json!(0)),
        ),
        (
            "resource_limits.memory.swap",
            "the memory and swap limit",
            set("/HostConfig/MemorySwap", json!(-1)),
        ),
        (
            "resource_limits.cpu.quota",
            "the CPU quota",
            set("/HostConfig/CpuQuota", json!(0)),
        ),
        (
            "resource_limits.cpu.period",
            "the CPU period",
            set("/HostConfig/CpuPeriod", json!(1_000_000)),
        ),
        (
            "resource_limits.pids.limit",
            "the process limit",
            set("/HostConfig/PidsLimit", json!(0)),
        ),
        (
            "log_configuration",
            "the log driver",
            set("/HostConfig/LogConfig/Type", json!("k8s-file")),
        ),
        (
            "labels",
            "the labels",
            Box::new(|b| b["Config"]["Labels"]["openseat.extra"] = json!("x")),
        ),
        (
            "labels",
            "the labels",
            set("/Config/Labels/openseat.hub", json!("other-hub")),
        ),
        (
            "mounts[bind].options[ro]",
            "the mounts",
            set("/Mounts/1/RW", json!(true)),
        ),
        (
            "mounts[bind].options[rw]",
            "the mounts",
            set("/Mounts/3/RW", json!(false)),
        ),
        ("mounts[bind].options[nosuid]", "the mounts", no_nosuid),
        (
            "mounts[bind].options[nodev]",
            "the mounts",
            set("/Mounts/2/Options", json!(["nosuid", "rbind"])),
        ),
        (
            "mounts[bind].type",
            "the mounts",
            set("/Mounts/0/Propagation", json!("rshared")),
        ),
        (
            "mounts[bind].type",
            "the mounts",
            set("/Mounts/1/Type", json!("volume")),
        ),
        (
            "mounts[bind].destination",
            "the mounts",
            set("/Mounts/3/Destination", json!("/var/lib/other")),
        ),
        (
            "mounts[bind].source",
            "the mounts",
            set("/Mounts/3/Source", json!("/var/lib/other")),
        ),
        (
            "mounts[tmpfs].options[nosuid]",
            "the memory-backed mounts",
            set(
                "/HostConfig/Tmpfs/~1tmp",
                json!("rw,nodev,size=16777216,rprivate"),
            ),
        ),
        (
            "mounts[tmpfs].options[nodev]",
            "the memory-backed mounts",
            set(
                "/HostConfig/Tmpfs/~1tmp",
                json!("rw,nosuid,size=16777216,rprivate"),
            ),
        ),
        (
            "mounts[tmpfs].options[rw]",
            "the memory-backed mounts",
            set(
                "/HostConfig/Tmpfs/~1tmp",
                json!("ro,nosuid,nodev,size=16777216,rprivate"),
            ),
        ),
        (
            "mounts[tmpfs].options[size]",
            "the memory-backed mounts",
            set(
                "/HostConfig/Tmpfs/~1tmp",
                json!("rw,nosuid,nodev,size=65536,rprivate"),
            ),
        ),
        (
            "mounts[tmpfs].destination",
            "the memory-backed mounts",
            Box::new(|b| {
                let tmpfs = b["HostConfig"]["Tmpfs"].as_object_mut().unwrap();
                let options = tmpfs.remove("/tmp").unwrap();
                tmpfs.insert("/var/tmp".into(), options);
            }),
        ),
        (
            "mounts[tmpfs].type",
            "the memory-backed mounts",
            set("/HostConfig/Tmpfs", json!({})),
        ),
        (
            "stop_signal",
            "the stop signal",
            set("/Config/StopSignal", json!(9)),
        ),
        (
            "stop_timeout",
            "the stop timeout",
            set("/Config/StopTimeout", json!(0)),
        ),
        (
            "restart_policy",
            "the restart policy",
            set("/HostConfig/RestartPolicy/Name", json!("always")),
        ),
        (
            "remove",
            "removal",
            set("/HostConfig/AutoRemove", json!(true)),
        ),
    ]
}

/// Each compared field: an answer that differs from the recorded one in
/// just that field gives exactly that difference, and every pair of
/// `drift::COMPARED` has such a case.
#[test]
fn an_answer_that_differs_in_one_field_gives_exactly_that_difference() {
    let info = recorded_info();
    let cases = hostile_answers();
    let maint_cases = maint_hostile_answers();
    let covered: BTreeSet<(&str, &str)> = cases
        .iter()
        .chain(&maint_cases)
        .map(|(p, w, _)| (*p, *w))
        .collect();
    for (path, whats) in drift::COMPARED {
        for what in *whats {
            assert!(
                covered.contains(&(*path, *what)),
                "no hostile case for {path}: {what}"
            );
        }
    }
    for name in ["inspect", "inspect-network"] {
        let plan = plan_of(name);
        let clean = recorded_body(name);
        assert_eq!(
            differs(&clean, &info, &plan, name),
            Vec::<&str>::new(),
            "{name}"
        );
        for (path, what, change) in &cases {
            let mut body = clean.clone();
            change(&mut body);
            assert_ne!(body, clean, "{path}: the change changes nothing");
            assert_eq!(
                differs(&body, &info, &plan, name),
                [*what],
                "{name}: {path}"
            );
        }
    }
}

/// [A5] The open-file and process limits are compared with the service's
/// own hard limits, not soft with hard: a container whose limits are
/// equal but not the service's (as if `r_limits` had been ignored and
/// another default applied) differs.
#[test]
fn the_limits_are_the_services_not_merely_equal() {
    let info = recorded_info();
    let clean = recorded_body("inspect");
    let plan = plan_of("inspect");
    let container: ContainerInspect = serde_json::from_value(clean).unwrap();
    let service = service_of("inspect");
    for other in [
        drift::ServiceLimits {
            open_files: service.open_files + 1,
            ..service
        },
        drift::ServiceLimits {
            processes: service.processes - 1,
            ..service
        },
        drift::ServiceLimits {
            open_files: u64::MAX,
            processes: u64::MAX,
        },
    ] {
        let found = drift::differences(&container, &info, &plan, &other, false);
        let what: Vec<&str> = found.iter().map(|d| d.what).collect();
        assert_eq!(
            what,
            ["the limits on open files and processes"],
            "{other:?}"
        );
    }
    // No limit (`u64::MAX`) is written by Go as -1.
    let mut body = recorded_body("inspect");
    for u in body["HostConfig"]["Ulimits"].as_array_mut().unwrap() {
        u["Soft"] = json!(-1);
        u["Hard"] = json!(-1);
    }
    let container: ContainerInspect = serde_json::from_value(body).unwrap();
    let none = drift::ServiceLimits {
        open_files: u64::MAX,
        processes: u64::MAX,
    };
    assert_eq!(
        drift::differences(&container, &info, &plan, &none, false),
        []
    );
}

// ---------------------------------------------------------------------
// [C120(1); third review M1, M9] A maintenance container, compared.

const MAINT_NAME: &str = "openseat-maint-0123456789abcdef0123456789abcdef";

/// The maintenance container of `maint-body.json`: `shim maint mkdir` of a
/// space's data directory, with the category `data/spaces` mounted
/// beneath the masked roots, as `maint::Maint::plan` makes it.
fn maint_plan(image: &str) -> ContainerPlan {
    let spaces = format!("{DATA_ROOT}/data/spaces");
    ContainerPlan {
        role: Role::Maint,
        name: MAINT_NAME.into(),
        image_id: image.into(),
        user: (0, 0),
        work_dir: p("/"),
        image_env: ImageEnv {
            path: "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
            lang: Some("C.UTF-8".into()),
        },
        mounts: vec![Mount {
            source: p(&spaces),
            target: p(&spaces),
            writable: true,
        }],
        volumes: Default::default(),
        tmp_bytes: 1 << 20,
        limits: Limits {
            memory_bytes: 256 << 20,
            cpu_quota: 100_000,
            pids: 16,
        },
        network: Net::None,
        labels: BTreeMap::from([
            ("openseat.hub".into(), "fixture-hub".into()),
            ("openseat.maint".into(), "mkdir".into()),
        ]),
        shim_args: [
            "maint",
            "mkdir",
            &format!("{spaces}/{SPACE}"),
            "10001",
            "10001",
            "0700",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect(),
        stop_timeout: Duration::from_secs(5),
        capabilities: MAINT_CAPABILITIES.to_vec(),
    }
}

/// The recorded inspect answer of the maintenance container in the state
/// the kind compares it in, initialised (`inspect-maint-initialized.json`),
/// and its plan.
fn maint_answer() -> (Value, ContainerPlan) {
    maint_answer_of("inspect-maint-initialized")
}

/// A recorded inspect answer of the maintenance container of
/// `maint-body.json` (`inspect-maint` created, `-initialized`, `-started`,
/// and the same under the set-up's `containers.conf`, `-conf-`), and its
/// plan.
fn maint_answer_of(name: &str) -> (Value, ContainerPlan) {
    assert!(is_recorded(name), "{name}");
    let image = fixture("create-maint")["args"]["image"]
        .as_str()
        .unwrap()
        .to_owned();
    (recorded_body(name), maint_plan(&image))
}

fn maint_differs(answer: &Value, info: &Info, plan: &ContainerPlan) -> Vec<&'static str> {
    maint_differs_with(answer, info, plan, false)
}

fn maint_differs_with(
    answer: &Value,
    info: &Info,
    plan: &ContainerPlan,
    setup: bool,
) -> Vec<&'static str> {
    let container: ContainerInspect = serde_json::from_value(answer.clone()).unwrap();
    drift::differences(&container, info, plan, &service_of("inspect"), setup)
        .iter()
        .map(|d| d.what)
        .collect()
}

/// The maintenance body is the reference fixture's but for its
/// placeholders: what the recorder sends.
#[test]
fn the_maintenance_body_is_the_fixtures() {
    let template = fixture("maint-body");
    assert_eq!(body(&maint_plan(IMAGE)), fill(&template, IMAGE));
}

/// The rules of [`assumed_inspect`] give back the recorded answer from the
/// instance's body: what they assume beyond that is the masks alone.
#[test]
fn the_assumed_answer_of_the_instance_is_the_recorded_one() {
    let fx = fixture("create");
    let image = arg(&fx["args"], "image");
    let recorded = recorded_body("inspect");
    let assumed = assumed_inspect::assumed_inspect(
        &recorded,
        &fill(&fixture("create-instance"), image),
        recorded["Id"].as_str().unwrap(),
    );
    assert_eq!(assumed, recorded);
}

/// [C123(1)] The comparison happens once a container is initialised: the
/// recording shows that `init` adds Podman's two annotations and `HOME` and
/// `HOSTNAME`, and that nothing but the state changes after. So each
/// recorded answer in a compared state does not differ, and one only
/// created is never taken as compared: its state is its one difference.
/// Mutation caught: `drift` comparing a created answer (it then passes
/// with no annotations, or reports the annotations and the environment
/// instead of the state).
#[test]
fn a_container_is_compared_once_initialised_never_only_created() {
    let info = recorded_info();
    let none = Vec::<&str>::new();
    // The instance.
    for (name, wanted) in [
        ("inspect-created", vec!["the state"]),
        ("inspect-initialized", none.clone()),
        ("inspect", none.clone()),
    ] {
        let body = recorded_body(name);
        assert_eq!(
            differs(&body, &info, &plan_of(name), name),
            wanted,
            "{name}"
        );
    }
    // The maintenance container: created, initialised, and after its run.
    for (name, state, wanted) in [
        ("inspect-maint", "created", vec!["the state"]),
        ("inspect-maint-initialized", "initialized", none.clone()),
        ("inspect-maint-started", "exited", none.clone()),
    ] {
        let (answer, plan) = maint_answer_of(name);
        assert_eq!(answer["State"]["Status"], state, "{name}");
        assert_eq!(maint_differs(&answer, &info, &plan), wanted, "{name}");
    }
    // What `init` adds, as recorded: Podman's two annotations, `HOME`,
    // and the short id as `HOSTNAME`.
    let (created, _) = maint_answer_of("inspect-maint");
    let (initialised, plan) = maint_answer_of("inspect-maint-initialized");
    assert!(created["Config"]["Annotations"].is_null());
    assert_eq!(
        initialised["Config"]["Annotations"],
        json!(BTreeMap::from(drift::ANNOTATIONS))
    );
    let env: Vec<&str> = initialised["Config"]["Env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e.as_str().unwrap())
        .collect();
    let id = initialised["Id"].as_str().unwrap();
    assert!(env.contains(&"HOME=/root"), "{env:?}");
    assert!(env.contains(&format!("HOSTNAME={}", &id[..drift::SHORT_ID]).as_str()));
    assert_eq!(spec::home_of(&plan), "/root");
    // Initialised, a value `init` gives that is not as recorded differs.
    for (change, what) in [
        (
            set(
                "/Config/Annotations",
                json!({"io.container.manager": "libpod"}),
            ),
            "the annotations",
        ),
        (
            Box::new(|b: &mut Value| {
                for e in b["Config"]["Env"].as_array_mut().unwrap() {
                    if e.as_str().unwrap().starts_with("HOSTNAME=") {
                        *e = json!("HOSTNAME=elsewhere");
                    }
                }
            }) as Change,
            "the environment",
        ),
        (
            Box::new(|b: &mut Value| {
                let env = b["Config"]["Env"].as_array_mut().unwrap();
                env.retain(|e| !e.as_str().unwrap().starts_with("HOME="));
            }),
            "the environment",
        ),
        // C127(6): a home from the image's user database, not the body's.
        (
            Box::new(|b: &mut Value| {
                for e in b["Config"]["Env"].as_array_mut().unwrap() {
                    if e.as_str().unwrap().starts_with("HOME=") {
                        *e = json!("HOME=/var/lib/elsewhere");
                    }
                }
            }),
            "the environment",
        ),
        (
            push("/Config/Env", json!("LD_PRELOAD=/x.so")),
            "the environment",
        ),
        (set("/State/Status", json!("configured")), "the state"),
    ] {
        let mut answer = initialised.clone();
        change(&mut answer);
        assert_eq!(maint_differs(&answer, &info, &plan), [what]);
    }
}

/// [C123(1)] Under the set-up's `containers.conf` every container has its
/// canary from the create on, and Podman's two from `init` on. Told that
/// the host has the set-up, the comparison requires the canary; told it
/// has not, the canary is a difference like any other annotation.
/// Mutation caught: `drift` ignoring `setup` (one of the two answers below
/// then passes on the wrong host).
#[test]
fn the_set_ups_canary_is_required_exactly_where_the_host_has_the_set_up() {
    let info = recorded_info();
    let none = Vec::<&str>::new();
    let (created, plan) = maint_answer_of("inspect-maint-conf-created");
    assert_eq!(
        created["Config"]["Annotations"],
        json!(BTreeMap::from([(CONF_CANARY_KEY, CONF_CANARY_VALUE)]))
    );
    assert_eq!(
        maint_differs_with(&created, &info, &plan, true),
        ["the state"]
    );
    for name in [
        "inspect-maint-conf-initialized",
        "inspect-maint-conf-started",
    ] {
        let (answer, plan) = maint_answer_of(name);
        assert_eq!(
            maint_differs_with(&answer, &info, &plan, true),
            none,
            "{name}"
        );
        assert_eq!(
            maint_differs_with(&answer, &info, &plan, false),
            ["the annotations"],
            "{name}"
        );
    }
    let (plain, plan) = maint_answer_of("inspect-maint-initialized");
    assert_eq!(
        maint_differs_with(&plain, &info, &plan, true),
        ["the annotations"]
    );
}

/// [C123(1)] A mount that `mounts.conf` adds is in no inspect answer, in
/// any state: the recorded container with a default mount does not differ
/// from the instance's plan in anything `drift` compares. This is why the
/// set-up's empty mounts file and the start check of 4.3-F exist
/// (`drift::UNSEEN`). A mount the answer does show beyond the plan's, at
/// `initialized`, is a difference.
#[test]
fn a_default_mount_is_in_no_answer_which_is_why_the_start_check_exists() {
    let info = recorded_info();
    for name in [
        "inspect-default-mount-initialized",
        "inspect-default-mount-started",
    ] {
        let body = recorded_body(name);
        assert_eq!(
            differs(&body, &info, &plan_of(name), name),
            Vec::<&str>::new(),
            "{name}"
        );
    }
    assert_eq!(
        differs(
            &recorded_body("inspect-default-mount-created"),
            &info,
            &plan_of("inspect-default-mount-created"),
            "inspect-default-mount-created"
        ),
        ["the state"]
    );
    assert!(
        drift::UNSEEN
            .iter()
            .any(|(what, _)| what.contains("mounts.conf"))
    );
    // Shown, it would differ.
    let mut body = recorded_body("inspect-default-mount-initialized");
    body["Mounts"].as_array_mut().unwrap().push(json!({
        "Type": "bind",
        "Source": "/usr/share/rhel/secrets",
        "Destination": "/run/secrets",
        "Driver": "",
        "Mode": "",
        "Options": ["nosuid", "nodev", "rbind"],
        "RW": true,
        "Propagation": "rprivate",
    }));
    let name = "inspect-default-mount-initialized";
    assert_eq!(differs(&body, &info, &plan_of(name), name), ["the mounts"]);
}

/// A maintenance container as planned does not differ: the recorded
/// answer, initialised (see [`maint_answer`]).
#[test]
fn a_maintenance_container_as_planned_does_not_differ() {
    let (answer, plan) = maint_answer();
    assert_eq!(
        maint_differs(&answer, &recorded_info(), &plan),
        Vec::<&str>::new()
    );
    // Both masks are there, read-only, nothing copied up.
    let tmpfs = answer["HostConfig"]["Tmpfs"].as_object().unwrap();
    for root in [DATA_ROOT, RUN_ROOT] {
        let options = tmpfs[root].as_str().unwrap();
        assert!(options.split(',').any(|o| o == "ro"), "{root}: {options}");
        assert!(!options.contains("tmpcopyup"), "{root}: {options}");
    }
}

/// The maintenance answer's own cases: the masks, one field each.
fn maint_hostile_answers() -> Vec<(&'static str, &'static str, Change)> {
    const MASK: &str = "/HostConfig/Tmpfs/~1var~1lib~1openseat-podman";
    vec![
        (
            "mounts[tmpfs].options[ro]",
            "the memory-backed mounts",
            set(
                MASK,
                json!("rw,nosuid,nodev,noexec,mode=0755,size=65536,rprivate"),
            ),
        ),
        (
            "mounts[tmpfs].options[noexec]",
            "the memory-backed mounts",
            set(MASK, json!("ro,nosuid,nodev,mode=0755,size=65536,rprivate")),
        ),
        (
            "mounts[tmpfs].options[notmpcopyup]",
            "the memory-backed mounts",
            set(
                MASK,
                json!("ro,nosuid,nodev,noexec,mode=0755,size=65536,rprivate,tmpcopyup"),
            ),
        ),
        (
            "mounts[tmpfs].options[mode]",
            "the memory-backed mounts",
            set(
                MASK,
                json!("ro,nosuid,nodev,noexec,mode=1777,size=65536,rprivate"),
            ),
        ),
        (
            "mounts[tmpfs].options[size]",
            "the memory-backed mounts",
            set(MASK, json!("ro,nosuid,nodev,noexec,mode=0755,rprivate")),
        ),
        (
            "mounts[tmpfs].destination",
            "the memory-backed mounts",
            Box::new(|b| {
                b["HostConfig"]["Tmpfs"]
                    .as_object_mut()
                    .unwrap()
                    .remove("/run/openseat-ctr");
            }),
        ),
        (
            "mounts[bind].type",
            "the mounts",
            push(
                "/Mounts",
                json!({"Type": "tmpfs", "Source": "tmpfs", "Destination": "/var/lib/openseat-podman",
                       "Options": ["nosuid", "nodev"], "RW": false, "Propagation": "rprivate"}),
            ),
        ),
        (
            "mounts[bind].options[rw]",
            "the mounts",
            set("/Mounts/1/RW", json!(false)),
        ),
        (
            "cap_add",
            "the capabilities",
            set("/EffectiveCaps", json!(["CAP_CHOWN"])),
        ),
        (
            "user",
            "the user",
            set("/Config/User", json!("10001:10001")),
        ),
        (
            "entrypoint",
            "the entrypoint",
            set("/Config/Entrypoint", json!("/bin/sh")),
        ),
    ]
}

/// [C120(1)] Each case of the maintenance answer gives exactly its
/// difference.
#[test]
fn a_maintenance_answer_that_differs_in_one_field_gives_exactly_that_difference() {
    let info = recorded_info();
    let (clean, plan) = maint_answer();
    for (path, what, change) in maint_hostile_answers() {
        let mut answer = clean.clone();
        change(&mut answer);
        assert_ne!(answer, clean, "{path}: the change changes nothing");
        assert_eq!(maint_differs(&answer, &info, &plan), [what], "{path}");
    }
}

/// [A1] A maintenance container has exactly the four capabilities in both
/// sets; an instance has none.
#[test]
fn the_capabilities_follow_the_role() {
    let info = recorded_info();
    let (mut answer, maint) = maint_answer();
    let caps: Vec<String> = MAINT_CAPABILITIES
        .iter()
        .map(|c| format!("CAP_{c}"))
        .collect();
    assert_eq!(answer["BoundingCaps"], json!(caps));
    assert_eq!(maint_differs(&answer, &info, &maint), Vec::<&str>::new());
    answer["EffectiveCaps"] = json!(caps[..3]);
    assert_eq!(maint_differs(&answer, &info, &maint), ["the capabilities"]);
    answer["EffectiveCaps"] = Value::Null;
    answer["BoundingCaps"] = Value::Null;
    assert_eq!(maint_differs(&answer, &info, &maint), ["the capabilities"]);
    // An instance with the four: refused.
    let mut body = recorded_body("inspect");
    body["BoundingCaps"] = json!(caps);
    body["EffectiveCaps"] = json!(caps);
    assert_eq!(
        differs(&body, &info, &plan_of("inspect"), "inspect"),
        ["the capabilities"]
    );
}

/// A change to a recorded answer.
type AnswerEdit = fn(&mut Value);

/// [C120(6), C143(1); third review C4] An absent time zone, sysctl list or
/// `Init` is read as empty on every version, since the plan asks for none
/// (Podman 4.9.3 and 5.7.0 leave them out when empty); present with a
/// value, each is a difference naming the field. A restart policy named
/// `""` is never `no`.
#[test]
fn an_absent_key_is_empty_on_every_version_and_a_value_is_a_difference() {
    let mut info = recorded_info();
    let plan = plan_of("inspect");
    let clean = recorded_body("inspect");
    assert!(clean["Config"].get("Timezone").is_none());
    for key in ["Sysctls", "Init"] {
        assert!(clean["HostConfig"].get(key).is_none(), "{key}");
    }
    // Written as empty, or left out: equal, on the recorded version and on
    // another.
    let mut written = clean.clone();
    written["Config"]["Timezone"] = json!("");
    written["HostConfig"]["Sysctls"] = json!({});
    written["HostConfig"]["Init"] = json!(false);
    for version in [info.version.version.clone(), "5.7.0".into(), "6.0.0".into()] {
        info.version.version = version.clone();
        for body in [&clean, &written] {
            assert_eq!(
                differs(body, &info, &plan, "inspect"),
                Vec::<&str>::new(),
                "{version}"
            );
        }
        // Present with a value the plan did not ask for: each a
        // difference, on every version.
        let cases: [(&str, AnswerEdit); 3] = [
            ("the time zone", |b| {
                b["Config"]["Timezone"] = json!("local")
            }),
            ("the first process", |b| {
                b["HostConfig"]["Init"] = json!(true)
            }),
            ("the sysctls", |b| {
                b["HostConfig"]["Sysctls"] = json!({"net.ipv4.ping_group_range": "0 0"})
            }),
        ];
        for (what, change) in cases {
            let mut body = clean.clone();
            change(&mut body);
            assert_eq!(differs(&body, &info, &plan, "inspect"), [what], "{version}");
        }
    }
    let info = recorded_info();
    let mut nameless = clean.clone();
    nameless["HostConfig"]["RestartPolicy"]["Name"] = json!("");
    assert_eq!(
        differs(&nameless, &info, &plan, "inspect"),
        ["the restart policy"]
    );
    nameless["HostConfig"]
        .as_object_mut()
        .unwrap()
        .remove("RestartPolicy");
    assert_eq!(
        differs(&nameless, &info, &plan, "inspect"),
        ["the restart policy"]
    );
}

/// [C143(2)] The two annotations a runtime derives from the stop signal and
/// the stop timeout (Podman 5.7.0 adds them at `init`) are accepted when
/// they say what the plan says, on an instance and on a maintenance
/// container alike (one comparison for every container: probes,
/// instances, runs, builds and maintenance containers); a wrong signal, a
/// wrong or unreadable timeout, or another `org.systemd.property.*` key is
/// a difference naming the annotations.
#[test]
fn the_derived_stop_annotations_are_taken_only_when_they_say_the_plans() {
    let info = recorded_info();
    let (maint, maint_plan) = maint_answer();
    let instance = recorded_body("inspect");
    let instance_plan = plan_of("inspect");
    let with = |body: &Value, pairs: &[(&str, String)]| {
        let mut body = body.clone();
        for (k, v) in pairs {
            body["Config"]["Annotations"][*k] = json!(v);
        }
        body
    };
    for (body, plan, is_maint) in [
        (&instance, &instance_plan, false),
        (&maint, &maint_plan, true),
    ] {
        let check = |b: &Value| {
            if is_maint {
                maint_differs(b, &info, plan)
            } else {
                differs(b, &info, plan, "inspect")
            }
        };
        assert_eq!(check(body), Vec::<&str>::new());
        let micros = spec::stop_timeout_secs(plan) * 1_000_000;
        let signal = (
            "org.systemd.property.KillSignal",
            drift::STOP_SIGNAL.to_string(),
        );
        let timeout = (
            "org.systemd.property.TimeoutStopUSec",
            format!("uint64 {micros}"),
        );
        // Each alone, and both: accepted.
        for pairs in [
            vec![signal.clone()],
            vec![timeout.clone()],
            vec![signal.clone(), timeout.clone()],
        ] {
            assert_eq!(check(&with(body, &pairs)), Vec::<&str>::new(), "{pairs:?}");
        }
        // Anything else: refused, naming the annotations.
        let wrong = [
            ("org.systemd.property.KillSignal", "9".to_owned()),
            ("org.systemd.property.KillSignal", "SIGTERM".to_owned()),
            ("org.systemd.property.KillSignal", String::new()),
            (
                "org.systemd.property.TimeoutStopUSec",
                format!("uint64 {}", micros + 1),
            ),
            ("org.systemd.property.TimeoutStopUSec", format!("{micros}")),
            (
                "org.systemd.property.TimeoutStopUSec",
                format!("uint32 {micros}"),
            ),
            (
                "org.systemd.property.TimeoutStopUSec",
                format!("uint64 0{micros}"),
            ),
            (
                "org.systemd.property.TimeoutStopUSec",
                format!("uint64 +{micros}"),
            ),
            (
                "org.systemd.property.TimeoutStopUSec",
                format!("uint64  {micros}"),
            ),
            (
                "org.systemd.property.TimeoutStopUSec",
                format!("uint64 {micros} "),
            ),
            ("org.systemd.property.TimeoutStopUSec", "uint64 ".to_owned()),
            (
                "org.systemd.property.TimeoutStopUSec",
                "uint64 99999999999999999999999".to_owned(),
            ),
            ("org.systemd.property.TimeoutStopSec", "10".to_owned()),
            ("org.systemd.property.Delegate", "true".to_owned()),
        ];
        for (k, v) in wrong {
            assert_eq!(
                check(&with(
                    body,
                    &[signal.clone(), timeout.clone(), (k, v.clone())]
                )),
                ["the annotations"],
                "{k}={v:?}"
            );
        }
        // The plan's own annotations are still all required.
        let mut missing = with(body, &[signal.clone(), timeout.clone()]);
        missing["Config"]["Annotations"]
            .as_object_mut()
            .unwrap()
            .remove("io.container.manager");
        assert_eq!(check(&missing), ["the annotations"]);
    }
    // The strict reading itself.
    assert!(drift::derived_annotation_right(
        "org.systemd.property.TimeoutStopUSec",
        "uint64 10000000",
        10
    ));
    assert!(drift::derived_annotation_right(
        "org.systemd.property.TimeoutStopUSec",
        "uint64 0",
        0
    ));
    assert!(!drift::derived_annotation_right(
        "org.systemd.property.TimeoutStopUSec",
        "uint64 00",
        0
    ));
    assert!(!drift::derived_annotation_right(
        "org.systemd.property.TimeoutStopUSec",
        "uint64 18446744073709551615",
        u64::MAX
    ));
}

/// [A1] A field of another type than Podman 4.9 writes does not make the
/// inspect answer unreadable (liveness reads it too); `drift` reports it.
#[test]
fn a_field_of_another_type_is_a_difference_not_an_unreadable_answer() {
    let info = recorded_info();
    let mut body = recorded_body("inspect");
    body["HostConfig"]["ReadonlyRootfs"] = json!("yes");
    body["Config"]["Cmd"] = json!("exec");
    let container: ContainerInspect = serde_json::from_value(body).unwrap();
    assert!(container.state.running.is_some());
    let what: Vec<&str> = drift::differences(
        &container,
        &info,
        &plan_of("inspect"),
        &service_of("inspect"),
        false,
    )
    .iter()
    .map(|d| d.what)
    .collect();
    assert_eq!(what, ["the command", "the read-only root"]);
}

#[test]
fn each_difference_from_the_plan_is_reported() {
    let info = recorded_info();
    for name in ["inspect", "inspect-network"] {
        let plan = plan_of(name);
        let clean = recorded_body(name);
        assert_eq!(
            differs(&clean, &info, &plan, name),
            Vec::<&str>::new(),
            "{name}"
        );
        type Change = (&'static str, Box<dyn Fn(&mut Value)>);
        let changes: Vec<Change> = vec![
            (
                "the AppArmor profile",
                Box::new(|b| b["AppArmorProfile"] = json!("unconfined")),
            ),
            (
                "the AppArmor profile",
                Box::new(|b| b["AppArmorProfile"] = json!("containers-default-0.57.4")),
            ),
            (
                "the AppArmor profile",
                Box::new(|b| {
                    b.as_object_mut().unwrap().remove("AppArmorProfile");
                }),
            ),
            (
                "the process label",
                Box::new(|b| b["ProcessLabel"] = json!("system_u:system_r:spc_t:s0")),
            ),
            (
                "the annotations",
                Box::new(|b| {
                    b["Config"]["Annotations"]["run.oci.keep_original_groups"] = json!("1")
                }),
            ),
            (
                "the annotations",
                Box::new(|b| {
                    b["Config"]["Annotations"]["org.opencontainers.image.stopSignal"] = json!("9")
                }),
            ),
            (
                "the annotations",
                Box::new(|b| b["Config"]["Annotations"] = Value::Null),
            ),
            (
                "the time zone",
                Box::new(|b| b["Config"]["Timezone"] = json!("local")),
            ),
            (
                "the memory limit",
                Box::new(|b| b["HostConfig"]["Memory"] = json!(0)),
            ),
            (
                "the memory and swap limit",
                Box::new(|b| b["HostConfig"]["MemorySwap"] = json!(-1)),
            ),
            (
                "the CPU quota",
                Box::new(|b| b["HostConfig"]["CpuQuota"] = json!(0)),
            ),
            (
                "the CPU period",
                Box::new(|b| b["HostConfig"]["CpuPeriod"] = json!(1_000_000)),
            ),
            (
                "the process limit",
                Box::new(|b| b["HostConfig"]["PidsLimit"] = json!(0)),
            ),
            (
                "the process limit",
                Box::new(|b| {
                    b["HostConfig"].as_object_mut().unwrap().remove("PidsLimit");
                }),
            ),
            (
                "the OOM score",
                Box::new(|b| b["HostConfig"]["OomScoreAdj"] = json!(-500)),
            ),
            (
                "the limits on open files and processes",
                Box::new(|b| {
                    b["HostConfig"]["Ulimits"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"Name": "RLIMIT_MEMLOCK", "Soft": -1, "Hard": -1}));
                }),
            ),
            (
                "the limits on open files and processes",
                Box::new(|b| b["HostConfig"]["Ulimits"][0]["Soft"] = json!(1024)),
            ),
            (
                "the limits on open files and processes",
                Box::new(|b| {
                    b["HostConfig"]["Ulimits"].as_array_mut().unwrap().pop();
                }),
            ),
            (
                "the limits on open files and processes",
                Box::new(|b| b["HostConfig"]["Ulimits"] = Value::Null),
            ),
            (
                "the sysctls",
                Box::new(|b| {
                    b["HostConfig"]["Sysctls"] = json!({"net.ipv4.ping_group_range": "0 0"})
                }),
            ),
            (
                "the devices",
                Box::new(|b| b["HostConfig"]["Devices"] = json!([{"PathOnHost": "/dev/fuse"}])),
            ),
            (
                "the devices",
                Box::new(|b| b["HostConfig"]["Devices"] = Value::Null),
            ),
            (
                "privilege",
                Box::new(|b| b["HostConfig"]["Privileged"] = json!(true)),
            ),
            (
                "the memory-backed mounts",
                Box::new(|b| b["HostConfig"]["Tmpfs"]["/run"] = json!("rw")),
            ),
            (
                "the memory-backed mounts",
                Box::new(|b| b["HostConfig"]["Tmpfs"]["/tmp"] = json!("rw,size=1g")),
            ),
            (
                "the mounts",
                Box::new(|b| {
                    let mut extra = b["Mounts"][0].clone();
                    extra["Source"] = json!("/etc");
                    extra["Destination"] = json!("/etc/host");
                    b["Mounts"].as_array_mut().unwrap().push(extra);
                }),
            ),
            (
                "the mounts",
                Box::new(|b| {
                    let mut volume = b["Mounts"][0].clone();
                    volume["Type"] = json!("volume");
                    b["Mounts"].as_array_mut().unwrap().push(volume);
                }),
            ),
            (
                "the mounts",
                Box::new(|b| b["Mounts"][1]["RW"] = json!(true)),
            ),
            (
                "the mounts",
                Box::new(|b| {
                    b["Mounts"].as_array_mut().unwrap().pop();
                }),
            ),
            ("the mounts", Box::new(|b| b["Mounts"] = Value::Null)),
            (
                "the container's `HostConfig`",
                Box::new(|b| {
                    b.as_object_mut().unwrap().remove("HostConfig");
                }),
            ),
        ];
        for (what, change) in changes {
            let mut body = clean.clone();
            change(&mut body);
            let found = differs(&body, &info, &plan, name);
            assert!(found.contains(&what), "{name}: {what}: {found:?}");
        }
        // Where the host enforces AppArmor or SELinux.
        let mut enforced = info.clone();
        enforced.host.security.apparmor_enabled = Some(true);
        enforced.host.security.selinux_enabled = Some(true);
        let found = differs(&clean, &enforced, &plan, name);
        assert_eq!(
            found,
            ["the AppArmor profile", "the process label"],
            "{name}"
        );
        let mut confined = clean.clone();
        confined["AppArmorProfile"] = json!("containers-default-0.57.4");
        confined["ProcessLabel"] = json!("system_u:system_r:container_t:s0:c1,c2");
        assert_eq!(
            differs(&confined, &enforced, &plan, name),
            Vec::<&str>::new()
        );
        // What `info` does not say is a difference, not "not enabled".
        let mut silent = info.clone();
        silent.host.security.apparmor_enabled = None;
        silent.host.security.selinux_enabled = None;
        assert_eq!(
            differs(&clean, &silent, &plan, name),
            ["the AppArmor profile", "the process label"]
        );
        // Another plan's limits and mounts differ from this container.
        let mut other = plan.clone();
        other.limits.pids += 1;
        other.tmp_bytes += 1;
        other.mounts.pop();
        let found = differs(&clean, &info, &other, name);
        for what in [
            "the process limit",
            "the memory-backed mounts",
            "the mounts",
        ] {
            assert!(found.contains(&what), "{what}: {found:?}");
        }
    }
    // What is shown of the answer is escaped and cut.
    let mut body = recorded_body("inspect");
    body["AppArmorProfile"] = json!(format!("x\n\u{1b}{}", "y".repeat(1000)));
    let container: ContainerInspect = serde_json::from_value(body).unwrap();
    let found = drift::differences(
        &container,
        &info,
        &plan_of("inspect"),
        &service_of("inspect"),
        false,
    );
    let text = found[0].to_string();
    assert!(!text.contains('\n') && !text.contains('\u{1b}'), "{text}");
    assert!(text.len() < 400, "{}", text.len());
}

// ---------------------------------------------------------------------
// [4.3-C third review A2] After a create whose answer is not libpod's,
// the container of the plan's name is deleted; where the runtime may
// still be making it, the error says it may exist.

#[tokio::test]
async fn create_deletes_by_name_after_an_answer_that_is_not_libpods() {
    let name = format!("openseat-{INSTANCE}");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "an undocumented status",
            b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec(),
        ),
        (
            "a body cut short",
            b"HTTP/1.1 201 Created\r\nContent-Length: 100\r\n\r\n{\"Id\":".to_vec(),
        ),
        (
            "a body said to be too long",
            b"HTTP/1.1 201 Created\r\nContent-Length: 9999999\r\n\r\n{}".to_vec(),
        ),
        (
            "a length that is not a number",
            b"HTTP/1.1 201 Created\r\nContent-Length: x\r\n\r\n{}".to_vec(),
        ),
    ];
    for (what, raw) in cases {
        let deleted = fixture("delete");
        let fake = Fake::start(move |seen| {
            if seen.method == "POST" {
                Reply::Raw(raw.clone())
            } else {
                Reply::of(&deleted)
            }
        });
        let err = fake
            .client(TIMEOUT)
            .create(&instance_plan(IMAGE))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ApiError::Decode(m) if m.contains("was deleted") && m.contains(&name)),
            "{what}: {err:?}"
        );
        let seen = fake.seen();
        assert_eq!(seen.len(), 2, "{what}");
        assert_eq!(seen[1].method, "DELETE", "{what}");
        assert_eq!(
            seen[1].target,
            format!("{PREFIX}/containers/{name}?force=true")
        );
    }
}

#[tokio::test]
async fn create_says_a_container_may_exist_when_the_answer_was_lost() {
    let name = format!("openseat-{INSTANCE}");
    // Sent, then the connection closed before an answer: the runtime may
    // still be making it, so nothing is deleted now.
    let fake = Fake::start(|_| Reply::Raw(Vec::new()));
    let err = fake
        .client(TIMEOUT)
        .create(&instance_plan(IMAGE))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ApiError::LeftOver { name: n, message }
            if n == &name && message.contains("look it up")),
        "{err:?}"
    );
    assert_eq!(fake.seen().len(), 1, "nothing but the create");
    // A documented refusal made nothing; a 409 names another container of
    // that name, which is not deleted.
    for code in [404, 409, 500] {
        let fake = Fake::start(move |_| refusal(code));
        let err = fake
            .client(TIMEOUT)
            .create(&instance_plan(IMAGE))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ApiError::Status { code: c, .. } if c == code),
            "{err:?}"
        );
        assert_eq!(fake.seen().len(), 1, "{code}");
    }
    // Nothing connected: nothing was sent, nothing may exist.
    let absent = tempfile::Builder::new()
        .prefix("ospod")
        .tempdir_in("/tmp")
        .unwrap();
    let client = Client::new(
        api::socket_connector(absent.path().to_owned(), "podman.sock".into(), Owner::Own),
        TIMEOUT,
    );
    let err = client.create(&instance_plan(IMAGE)).await.unwrap_err();
    assert!(matches!(err, ApiError::Unavailable(_)), "{err:?}");
}

/// [4.3-C third review A3] Where a key is in both label maps, the value
/// that is longer as Go writes it counts, not the one with more bytes.
#[test]
fn check_image_keeps_the_value_longer_as_go_writes_it() {
    let angled = BTreeMap::from([("org.x".to_owned(), "<".repeat(2800))]);
    let plain = BTreeMap::from([("org.x".to_owned(), "a".repeat(2801))]);
    assert!(spec::labels_len(&angled) > spec::MAX_IMAGE_LABEL_BYTES);
    assert!(spec::labels_len(&plain) < spec::MAX_IMAGE_LABEL_BYTES);
    for (labels, config) in [(&angled, &plain), (&plain, &angled)] {
        let err = api::check_image(&image_with(json!(labels), json!(config))).unwrap_err();
        assert!(matches!(err, ApiError::ImageUnusable(_)), "{err:?}");
    }
}

// ---------------------------------------------------------------------
// Volumes (GX-27)

/// Why `plan` is refused, as its field and reason.
fn why_refused(plan: &ContainerPlan) -> String {
    match spec::check(plan) {
        Ok(()) => panic!("accepted: {:?}", plan.mounts),
        Err(e) => e.to_string(),
    }
}

/// Something is mounted under `/mnt` only from the path computed from a
/// volume of the plan, compared whole, and at that volume's target.
/// Mutations caught: the source compared by its parent directory alone; a
/// target without a volume let through; the mount's writability not looked
/// at; the root of the volumes not told apart from the kind's trees.
#[test]
fn only_the_computed_source_may_go_to_mnt() {
    let (id, other) = (VolumeId::new(), VolumeId::new());
    let mut right = plan(Role::Instance);
    mount_volume(&mut right, id, "/mnt/shared", false, 61_001);
    spec::check(&right).unwrap();
    let at = right.mounts.len() - 1;
    assert_eq!(
        right.volumes.mounts().collect::<Vec<_>>(),
        right.mounts[at..],
        "the plan's own mounts are the ones checked"
    );

    let own = format!("{VOLUMES}/{id}");
    for source in [
        format!("{VOLUMES}/{other}"),
        format!("{DATA_ROOT}/data/spaces/{SPACE}"),
        VOLUMES.to_owned(),
        // What a link in the volume could name is another path like any.
        "/etc/shadow".to_owned(),
        format!("/srv/openseat-volumes/podman/others/{id}"),
        format!("{own}/deeper"),
        id.to_string(),
    ] {
        let mut plan = right.clone();
        plan.mounts[at].source = p(&source);
        let why = why_refused(&plan);
        let relative = !source.starts_with('/');
        let wanted = if relative {
            "is not absolute".to_owned()
        } else {
            format!("is not the directory of the volume {id}")
        };
        assert!(why.contains(&wanted), "{source}: {why}");
    }
    for source in [
        format!("{own}/.."),
        format!("{own}/"),
        format!("{VOLUMES}//{id}"),
        format!("{VOLUMES}/./{id}"),
    ] {
        let mut plan = right.clone();
        plan.mounts[at].source = p(&source);
        let why = why_refused(&plan);
        assert!(why.contains("empty, `.` or `..` component"), "{why}");
    }

    // An id that is not in the plan: nothing says where it may go.
    let mut plan = right.clone();
    plan.mounts.push(Mount {
        source: p(&format!("{VOLUMES}/{other}")),
        target: p("/mnt/other"),
        writable: true,
    });
    let why = why_refused(&plan);
    assert!(why.contains("no volume of this plan is at"), "{why}");
    // Nor may anything of the kind's own trees, or a mask of `/mnt`.
    for (source, target) in [
        (own.as_str(), "/mnt"),
        (own.as_str(), "/mnt/shared/deeper"),
        ("/mnt/x", "/mnt/x"),
    ] {
        let mut plan = right.clone();
        plan.mounts[at].source = p(source);
        plan.mounts[at].target = p(target);
        let why = why_refused(&plan);
        assert!(why.contains("no volume of this plan is at"), "{why}");
    }
    // Elsewhere, the source of a volume is a path like any other.
    let mut plan = right.clone();
    plan.mounts[at].target = p("/data");
    assert!(why_refused(&plan).contains("the same path inside as outside"));
    let mut plan = right.clone();
    plan.mounts[at].target = p("/mnt/../x");
    assert!(why_refused(&plan).contains("empty, `.` or `..` component"));
    // And in the plan of the volumes themselves.
    for (target, why) in [
        ("/mnt/../x", "is not a path under `/mnt`"),
        ("/data", "is not a path under `/mnt`"),
        ("/mnt/a/b/c/d/e", "is not a path under `/mnt`"),
    ] {
        let mut plan = right.clone();
        plan.mounts[at].target = p(target);
        plan.volumes.volumes[0].target = p(target);
        let found = why_refused(&plan);
        assert!(found.contains(why), "{target}: {found}");
    }

    // As writable as planned, and there at all.
    let mut plan = right.clone();
    plan.volumes.volumes[0].read_only = true;
    assert!(why_refused(&plan).contains("is read-only in this plan"));
    let mut plan = right.clone();
    plan.mounts[at].writable = false;
    assert!(why_refused(&plan).contains("is read-write in this plan"));
    let mut plan = right.clone();
    plan.mounts.remove(at);
    assert!(why_refused(&plan).contains("has no mount"));
    let mut plan = right.clone();
    plan.mounts.push(plan.mounts[at].clone());
    assert!(why_refused(&plan).contains("no mount lies inside another"));

    // The directory of the volumes is none of the kind's.
    for root in [
        DATA_ROOT,
        "/var/lib/openseat-podman/data/spaces",
        "/run",
        "/var/lib",
    ] {
        let mut plan = right.clone();
        plan.volumes.root = p(root);
        plan.mounts[at].source = p(&format!("{root}/{id}"));
        let why = why_refused(&plan);
        assert!(why.contains("the kind's trees are one"), "{root}: {why}");
    }
    // A group that would be another's.
    for group in [0, right.user.1] {
        let mut plan = right.clone();
        plan.volumes.volumes[0].group = group;
        assert!(why_refused(&plan).contains("is no volume's"), "{group}");
    }
}

/// Builds, probes, self-tests and maintenance have no volume; maintenance
/// alone sees the directory of the volumes, or one volume in it, at a place
/// of its own. Mutations caught: the role not asked; the volume in the
/// target not compared with the one in the source.
#[test]
fn only_instances_and_runs_have_volumes() {
    let id = VolumeId::new();
    for role in Role::ALL {
        let mut plan = plan(role);
        mount_volume(&mut plan, id, "/mnt/shared", false, 61_001);
        match role {
            Role::Instance | Role::Run => spec::check(&plan).unwrap(),
            _ => assert!(why_refused(&plan).contains("has no volumes"), "{role:?}"),
        }
    }
    let dir = spec::VOLUMES_DIR;
    let with = |role: Role, source: &str, target: &str| {
        let mut plan = plan(role);
        plan.volumes = Volumes {
            root: p(VOLUMES),
            volumes: Vec::new(),
        };
        plan.mounts = vec![Mount {
            source: p(source),
            target: p(target),
            writable: true,
        }];
        plan
    };
    let one = format!("{VOLUMES}/{id}");
    let seen = format!("{dir}/{id}");
    spec::check(&with(Role::Maint, VOLUMES, dir)).unwrap();
    spec::check(&with(Role::Maint, &one, &seen)).unwrap();
    for (source, target) in [
        (VOLUMES, seen.as_str()),
        (&one, dir),
        (&one, &format!("{dir}/{}", VolumeId::new())),
        ("/srv/openseat-volumes/podman", dir),
        (&format!("{VOLUMES}/x"), &format!("{dir}/x")),
        (&format!("{one}/x"), &format!("{seen}/x")),
    ] {
        let why = why_refused(&with(Role::Maint, source, target));
        assert!(why.contains("nor one volume in it"), "{source}: {why}");
    }
    for role in [Role::Instance, Role::Run] {
        let why = why_refused(&with(role, VOLUMES, dir));
        assert!(why.contains("in maintenance containers only"), "{why}");
    }
    // Without the directory in the plan, there is none.
    let mut none = with(Role::Maint, VOLUMES, dir);
    none.volumes = Volumes::default();
    assert!(why_refused(&none).contains("in maintenance containers only"));
}

/// A container without volumes has the body it had before there were any,
/// to the byte, so that no upgrade replaces a running app. The fixture was
/// written by the code before them. Mutation caught: an empty `groups`.
#[test]
fn a_body_without_volumes_is_the_one_of_before() {
    let before = include_str!("fixtures/podman/bodies-before-volumes.jsonl");
    let mut run = plan(Role::Run);
    run.network = Net::Pasta;
    let now = [plan(Role::Instance), run, plan(Role::Maint)];
    assert_eq!(before.lines().count(), now.len());
    for (before, plan) in before.lines().zip(&now) {
        let made = body(plan);
        assert_eq!(made.to_string(), before, "{:?}", plan.role);
        assert_eq!(made.get("groups"), None);
        assert_eq!(made["umask"], "0077");
    }
}

/// The groups are those of the volumes, sorted; the mask lets the group in
/// only where a volume can be written. `/mnt` is masked before a volume is
/// mounted beneath it, so that what the image holds there is hidden.
/// Mutations caught: the mask of a read-only volume 0007; the groups in the
/// plan's order; `/mnt` not masked.
#[test]
fn groups_and_umask_follow_the_volumes() {
    let (one, two) = (VolumeId::new(), VolumeId::new());
    let mut read = plan(Role::Instance);
    mount_volume(&mut read, one, "/mnt/read", true, 61_005);
    let made = body(&read);
    assert_eq!(
        (&made["groups"], &made["umask"]),
        (&json!(["61005"]), &json!("0077"))
    );

    let mut write = plan(Role::Run);
    mount_volume(&mut write, one, "/mnt/write", false, 61_005);
    let made = body(&write);
    assert_eq!(
        (&made["groups"], &made["umask"]),
        (&json!(["61005"]), &json!("0007"))
    );

    let mut both = read.clone();
    mount_volume(&mut both, two, "/mnt/write/deep", false, 61_001);
    let made = body(&both);
    assert_eq!(
        (&made["groups"], &made["umask"]),
        (&json!(["61001", "61005"]), &json!("0007"))
    );
    assert_eq!(made["user"], "10001:10001", "its own group stays first");
    let mounts = made["mounts"].as_array().unwrap();
    let place = |target: &str| {
        mounts
            .iter()
            .position(|m| m["destination"] == target)
            .unwrap_or_else(|| panic!("nothing at {target}"))
    };
    let mask = place("/mnt");
    assert_eq!(mounts[mask], spec::root_mask("/mnt"));
    assert!(mask < place("/mnt/read") && mask < place("/mnt/write/deep"));
    assert_eq!(
        mounts[place("/mnt/read")],
        json!({
            "destination": "/mnt/read", "type": "bind", "source": format!("{VOLUMES}/{one}"),
            "options": ["ro", "nosuid", "nodev"],
        })
    );
    // The shim compares its own groups with the plan's: always asked to.
    for args in [
        vec!["exec", "--"],
        vec!["exec", "--groups", "61001", "--"],
        vec![
            "exec",
            "--groups",
            "61001,61005",
            "--groups",
            "61001,61005,1",
            "--",
        ],
        // In the command it is the program's.
        vec!["exec", "--", "--groups", "61001,61005"],
    ] {
        let mut plan = both.clone();
        plan.shim_args = args.into_iter().map(str::to_owned).collect();
        assert!(
            why_refused(&plan).contains("--groups"),
            "{:?}",
            plan.shim_args
        );
    }
    // And its own user and group.
    for ids in [None, Some("0:0"), Some("61001:61001")] {
        let mut plan = both.clone();
        let at = plan.shim_args.iter().position(|a| a == "--as").unwrap();
        match ids {
            Some(ids) => plan.shim_args[at + 1] = ids.to_owned(),
            None => drop(plan.shim_args.drain(at..at + 2)),
        }
        assert!(why_refused(&plan).contains("--as"), "{ids:?}");
    }
    let mut none = plan(Role::Instance);
    none.shim_args.splice(1..1, ["--groups".into(), "0".into()]);
    assert!(why_refused(&none).contains("--groups"));
}

/// The container that the runtime made has the plan's groups, no other,
/// and the plan's mask. Mutations caught: `groups` left out of the
/// comparison; the mask compared with a fixed value; the mask of `/mnt`
/// not looked for.
#[test]
fn a_container_with_another_group_is_drift() {
    let info = recorded_info();
    let mut plan = plan_of("inspect");
    mount_volume(&mut plan, VolumeId::new(), "/mnt/b", false, 61_005);
    mount_volume(&mut plan, VolumeId::new(), "/mnt/a", true, 61_001);
    let recorded = recorded_body("inspect");
    let id = recorded["Id"].as_str().unwrap().to_owned();
    let answer = assumed_inspect::assumed_inspect(&recorded, &body(&plan), &id);
    let found = |change: Change| {
        let mut answer = answer.clone();
        change(&mut answer);
        differs(&answer, &info, &plan, "inspect")
    };
    let none = Vec::<&str>::new();
    assert_eq!(found(Box::new(|_| ())), none);
    // In another order they are the same groups.
    let groups = |list: Value| set("/HostConfig/GroupAdd", list);
    assert_eq!(found(groups(json!(["61005", "61001"]))), none);
    for other in [
        json!(["61001", "61005", "61002"]),
        json!(["61001", "61005", "61005"]),
        json!(["61001"]),
        json!([]),
        json!(["61001", "video"]),
        Value::Null,
    ] {
        assert_eq!(found(groups(other.clone())), ["the groups"], "{other}");
    }
    for mask in ["0022", "0077"] {
        assert_eq!(found(set("/Config/Umask", json!(mask))), ["the umask"]);
    }
    let unmasked: Change = Box::new(|b| {
        b["HostConfig"]["Tmpfs"]
            .as_object_mut()
            .unwrap()
            .remove("/mnt");
    });
    assert_eq!(found(unmasked), ["the memory-backed mounts"]);
    let writable: Change = Box::new(|b| {
        for mount in b["Mounts"].as_array_mut().unwrap() {
            mount["RW"] = json!(true);
        }
    });
    assert_eq!(found(writable), ["the mounts"]);

    // A container without volumes: no group, however the answer says so.
    let plain = plan_of("inspect");
    for (said, wanted) in [
        (json!([]), none.clone()),
        (Value::Null, none.clone()),
        (json!(["61001"]), vec!["the groups"]),
    ] {
        let mut answer = recorded.clone();
        answer["HostConfig"]["GroupAdd"] = said;
        assert_eq!(differs(&answer, &info, &plain, "inspect"), wanted);
    }
}
