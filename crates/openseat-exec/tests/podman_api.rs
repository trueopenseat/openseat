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
    ImageSummary, Info, MAX_BODY, PREFIX, Ping, Version,
};
use openseat_exec::podman::spec::{
    self, ContainerPlan, FIELDS, ImageEnv, Limits, MAINT_CAPABILITIES, Mount, Net, PASTA_OPTIONS,
    Role, SECCOMP_PATH, SHIM_PATH,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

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

/// The answers of the fifteen calls, and the answer to a create naming an
/// absent image.
const ANSWERS: [&str; 16] = [
    "ping",
    "info",
    "version",
    "image-inspect",
    "images",
    "tag",
    "untag",
    "create",
    "start",
    "stop",
    "kill",
    "wait",
    "inspect",
    "list",
    "delete",
    "create-absent-image",
];

/// The fixtures that were recorded from a real Podman 4.9.3 by
/// `tests/research/record-podman-fixtures.sh`: all of them, on x86_64. An
/// answer written from the documentation would be left out here; the
/// manifest says the same, file by file.
const RECORDED: &[&str] = &ANSWERS;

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
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut tokio::net::UnixStream) -> Option<Seen> {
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
        let reply: Replier = Arc::new(reply);
        let log = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (log, reply) = (Arc::clone(&log), Arc::clone(&reply));
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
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

/// Every plan a test should look at: each role, and each role that may
/// have a network with one.
fn every_plan() -> Vec<ContainerPlan> {
    let mut plans = Vec::new();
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
        Call::Create => Outcome::Created(client.create(&instance_plan(arg(args, "image"))).await?),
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
            assert_eq!(json!(container.state.exit_code), state["ExitCode"]);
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
            request["body"],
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
        assert_eq!(fx["request"]["body"], fill(&template, image), "{name}");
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
    assert_eq!(distinct.len(), 15);
}

/// The client's source names no path but those of `CALLS` and the prefix,
/// so no request can be made to another path.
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
    let value = "x\"],\"id\":[\"y&all=false";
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
                Err(ApiError::Decode(message)) => {
                    assert!(message.contains(&call.to_string()), "{message}");
                    assert!(message.contains(&code.to_string()), "{message}");
                }
                // 1xx is read by the HTTP layer itself.
                Err(ApiError::Unavailable(_)) if code < 200 => {}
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
            "no id",
            Call::Create,
            Box::new(|| Reply::status(201, json!({"Warnings": []}))),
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
            "closed at once",
            Call::Info,
            Box::new(|| Reply::Raw(Vec::new())),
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
        assert!(
            matches!(
                err,
                ApiError::Decode(_) | ApiError::Unavailable(_) | ApiError::Status { .. }
            ),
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
    let container = fake.client(TIMEOUT).inspect("x").await.unwrap();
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
    let wanted: BTreeSet<&str> = FIELDS.iter().copied().collect();
    for plan in every_plan() {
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
    // What §3's table leaves at the default is absent.
    for absent in [
        "userns",
        "idmappings",
        "annotations",
        "devices",
        "privileged",
        "cap_add_all",
    ] {
        assert!(!wanted.contains(absent), "{absent}");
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
fn the_environment_is_path_and_lang_only() {
    each_body(|plan, b| {
        assert_eq!(b["unsetenvall"], json!(true));
        assert_eq!(b["env_host"], json!(false));
        assert_eq!(b["httpproxy"], json!(false));
        assert_eq!(
            b["env"],
            json!({"PATH": plan.image_env.path, "LANG": plan.image_env.lang}),
            "{:?}",
            plan.role
        );
    });
    let mut plan = plan(Role::Instance);
    plan.image_env.lang = None;
    assert_eq!(body(&plan)["env"], json!({"PATH": plan.image_env.path}));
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
        assert_eq!(b["umask"], json!("0077"));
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
        assert!(
            b.get("idmappings").is_none() && b.get("userns").is_none(),
            "{role:?}"
        );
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
        assert_eq!(mounts.len(), plan.mounts.len() + 2);
        for (mount, theirs) in plan.mounts.iter().zip(&mounts[1..]) {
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
            "the image's LANG beside PATH; the experiment's own variable is not the Hub's",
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
            "an instance's mounts of §3; `/tmp`'s size in bytes",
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
                    source: PathBuf::from(format!("/srv/{v}")),
                    target: PathBuf::from("/srv/t"),
                    writable: false,
                })
            },
            |b, _| {
                let mounts = b["mounts"].as_array().unwrap();
                json!(
                    mounts[mounts.len() - 2]["source"]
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
                    source: PathBuf::from("/srv/s"),
                    target: PathBuf::from(format!("/srv/{v}")),
                    writable: false,
                })
            },
            |b, _| {
                let mounts = b["mounts"].as_array().unwrap();
                json!(
                    mounts[mounts.len() - 2]["destination"]
                        .as_str()
                        .unwrap()
                        .strip_prefix("/srv/")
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
                target: PathBuf::from("/srv/y"),
                writable: false,
            })
        });
        refused("mounts", &|p| {
            p.mounts.push(Mount {
                source: PathBuf::from("/x"),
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
                source: PathBuf::from("/srv/x"),
                target: PathBuf::from(target),
                writable: true,
            })
        });
    }
    refused("mounts", &|p| {
        let m = Mount {
            source: PathBuf::from("/srv/x"),
            target: PathBuf::from("/srv/x"),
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
