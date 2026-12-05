//! The `podman` kind's trees and file work (piece 4.3-M, C89, C90, C94,
//! C104, C116): maintenance containers on a fake runtime that records each
//! create body, the operation directories and their archives on a real
//! file system, and the check of the set-up's trees.
//!
//! The fake runtime listens on a Unix socket in a temporary directory and
//! is reached through the real connector, as in `podman_api.rs`. Nothing
//! here needs Podman, root or another user.

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openseat_exec::connect::Owner;
use openseat_exec::podman::api::{self, Client, Info};
use openseat_exec::podman::drift::ServiceLimits;
use openseat_exec::podman::maint::{
    self, Ended, MAX_LEFT_OVER, Maint, MaintError, MaintImage, MaintLimits, OP_LABEL, Runtime,
    Tree, claims, describe_end,
};
use openseat_exec::podman::spec::{
    self, Category, DATA_ROOT, ImageEnv, MAINT_CAPABILITIES, RUN_ROOT, SHIM_PATH,
};
use openseat_exec::podman::transfer::{
    self, ARCHIVE, OP_MODE, OP_PREFIX, OpDir, Transfer, TransferError,
};
use openseat_exec::podman::trees::{self, Ids};
use openseat_shim::Limits;
use openseat_types::id::SpaceId;
use openseat_types::podman::Trees;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[path = "support/assumed_inspect.rs"]
mod assumed_inspect;

const IMAGE: &str = "e3cc35665ff89db570c6c2a9bf58c672cf016faf77aead5acdbd0e07d23a6b93";
const HUB: &str = "test-hub";
const LIMIT: Duration = Duration::from_secs(5);
const LIMITS: Limits = Limits {
    max_bytes: 1 << 20,
    max_entries: 100,
    max_depth: 16,
};

// ---------------------------------------------------------------------
// The fake runtime

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    body: Vec<u8>,
}

impl Seen {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }
}

/// How the fake answers.
#[derive(Clone, Debug)]
struct Script {
    /// The exit code `wait` answers, one per container in turn (the last
    /// one repeated).
    codes: Vec<u16>,
    /// A status `create` answers with instead of making a container.
    create_refused: Option<u16>,
    /// `create` makes the container but its answer is lost (the
    /// connection is closed without one).
    create_lost: bool,
    /// A status `init` answers with instead of initialising.
    init_refused: Option<u16>,
    /// A status `start` answers with instead of starting.
    start_refused: Option<u16>,
    /// `wait` never answers in time.
    wait_hangs: bool,
    /// Containers `list` answers besides those the fake made and that are
    /// not deleted.
    listed: Vec<Value>,
    /// What changes the inspect answer from what Podman is assumed to
    /// report for the body (`support/assumed_inspect.rs`).
    inspect_change: Option<fn(&mut Value)>,
    /// When the create body mounts an operation directory, a writer that
    /// keeps adding files in it, as the runtime user could (stopped by
    /// [`Fake::stop_writers`]): (the transfer directory's host path).
    fill_op_dir: Option<PathBuf>,
    /// `create` makes the container and then answers only after 30 s.
    create_hangs: bool,
    /// `delete` of a container of [`Script::listed`] fails.
    listed_undeletable: bool,
    /// The transfer directory's host path, for what follows.
    transfer: Option<PathBuf>,
    /// When the create body of an `unpack` or a `pack` mounts an operation
    /// directory, so many directories (each holding an empty one) are made in it, as the runtime
    /// user could (needs [`Script::transfer`]).
    plant_dirs: usize,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            codes: vec![0],
            create_refused: None,
            create_lost: false,
            init_refused: None,
            start_refused: None,
            wait_hangs: false,
            listed: Vec::new(),
            inspect_change: None,
            fill_op_dir: None,
            create_hangs: false,
            listed_undeletable: false,
            transfer: None,
            plant_dirs: 0,
        }
    }
}

/// What the fake made.
#[derive(Debug, Default)]
struct World {
    made: usize,
    /// Create bodies by id.
    bodies: BTreeMap<String, Value>,
    /// The containers not deleted, as `list` gives them, by id.
    alive: BTreeMap<String, Value>,
    /// The operation directories a `maint clear` emptied, each with its
    /// mode when the container was made.
    cleared: Vec<(String, u32)>,
}

struct Fake {
    _root: tempfile::TempDir,
    dir: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
    world: Arc<Mutex<World>>,
    delete_fails: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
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
    Some(Seen {
        method,
        target,
        body,
    })
}

async fn answer(stream: &mut tokio::net::UnixStream, status: u16, body: Vec<u8>) {
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.shutdown().await;
}

/// The id of the n-th container the fake makes.
fn container_id(n: usize) -> String {
    format!("{n:064x}")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/podman/4.9.3")
}

fn recorded(name: &str) -> Value {
    let text = std::fs::read_to_string(fixtures().join(format!("{name}.json"))).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["response"]["body"].clone()
}

/// Keeps adding files to the operation directory a create body mounts,
/// as the runtime user could, until `stop`.
fn start_writer(body: &Value, transfer: &Path, stop: Arc<AtomicBool>) {
    let Some(op) = mounted_op_dir(body) else {
        return;
    };
    // Through a descriptor of the operation directory itself, as a writer
    // that opened it before the Hub closed it would; four of them, so the
    // directory is never found empty.
    let dir = transfer.join(op);
    let written = Arc::new(AtomicU64::new(0));
    for writer in 0..4 {
        let written = written.clone();
        let fd = rustix::fs::open(
            &dir,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let name = format!("w{writer}-{n}");
                let r = rustix::fs::openat(
                    &fd,
                    name.as_str(),
                    rustix::fs::OFlags::CREATE | rustix::fs::OFlags::WRONLY,
                    rustix::fs::Mode::from_bits_truncate(0o644),
                );
                if r.is_ok() {
                    written.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    }
    // A head start: the directory is already full when the Hub begins.
    while written.load(Ordering::Relaxed) < 20_000 {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The operation directory under `transfer` a create body mounts, if any.
fn mounted_op_dir(body: &Value) -> Option<String> {
    body["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["source"].as_str())
        .find_map(|s| s.split("/transfer/").nth(1))
        .map(str::to_owned)
}

/// What the runtime does to an operation directory for a create body: a
/// `maint clear` of it empties it (as the maintenance container would,
/// whatever the runtime user made there), and returns its name and mode;
/// an `unpack` or a `pack` gets `plant` directories in it, each holding
/// an empty one.
fn act_on_op_dir(body: &Value, transfer: &Path, plant: usize) -> Option<(String, u32)> {
    let op = mounted_op_dir(body)?;
    let host = transfer.join(&op);
    match body["command"][1].as_str() {
        Some("clear") => {
            let mode = std::fs::metadata(&host).unwrap().mode() & 0o7777;
            for entry in std::fs::read_dir(&host).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    std::fs::remove_dir_all(&path).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
            }
            Some((op, mode))
        }
        Some("unpack" | "pack") => {
            for n in 0..plant {
                std::fs::create_dir_all(host.join(format!("d{n}/e"))).unwrap();
            }
            None
        }
        _ => None,
    }
}

impl Fake {
    fn start(script: Script) -> Fake {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_owned();
        let listener = UnixListener::bind(dir.join("podman.sock")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let world = Arc::new(Mutex::new(World::default()));
        let shared = world.clone();
        let delete_fails = Arc::new(AtomicBool::new(false));
        let fails = delete_fails.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        // The kind compares once initialised.
        let inspected = recorded("inspect-initialized");
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let log = log.clone();
                let script = script.clone();
                let world = shared.clone();
                let fails = fails.clone();
                let stopping = stopping.clone();
                let inspected = inspected.clone();
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    log.lock().unwrap().push(request.clone());
                    let path = request
                        .path()
                        .strip_prefix(api::PREFIX)
                        .unwrap_or_default()
                        .to_owned();
                    let id_of = |path: &str| {
                        path.strip_prefix("/containers/")
                            .and_then(|rest| rest.split('/').next())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    let (status, body) = if path == "/containers/create" {
                        if let Some(status) = script.create_refused {
                            (status, br#"{"message":"refused by the fake"}"#.to_vec())
                        } else {
                            let body: Value = serde_json::from_slice(&request.body).unwrap();
                            let id = {
                                let mut world = world.lock().unwrap();
                                world.made += 1;
                                let id = container_id(world.made);
                                world.alive.insert(
                                    id.clone(),
                                    json!({
                                        "Id": id,
                                        "Names": [body["name"]],
                                        "Labels": body["labels"],
                                        "State": "created",
                                    }),
                                );
                                world.bodies.insert(id.clone(), body.clone());
                                id
                            };
                            if let Some(transfer) = &script.fill_op_dir {
                                start_writer(&body, transfer, stopping.clone());
                            }
                            if let Some(transfer) = &script.transfer {
                                let cleared = act_on_op_dir(&body, transfer, script.plant_dirs);
                                world.lock().unwrap().cleared.extend(cleared);
                            }
                            if script.create_hangs {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                            if script.create_lost {
                                // Made; the answer is lost.
                                return;
                            }
                            let body = json!({"Id": id, "Warnings": []});
                            (201, serde_json::to_vec(&body).unwrap())
                        }
                    } else if path == "/containers/json" {
                        let mut listed = script.listed.clone();
                        listed.extend(world.lock().unwrap().alive.values().cloned());
                        (200, serde_json::to_vec(&listed).unwrap())
                    } else if path.ends_with("/json") && request.method == "GET" {
                        let id = id_of(&path);
                        let body = world.lock().unwrap().bodies.get(&id).cloned();
                        match body {
                            Some(body) => {
                                let mut answer =
                                    assumed_inspect::assumed_inspect(&inspected, &body, &id);
                                if let Some(change) = script.inspect_change {
                                    change(&mut answer);
                                }
                                (200, serde_json::to_vec(&answer).unwrap())
                            }
                            None => (404, br#"{"message":"no such container"}"#.to_vec()),
                        }
                    } else if path.ends_with("/init") {
                        match script.init_refused {
                            Some(status) => (
                                status,
                                br#"{"message":"not initialised by the fake"}"#.to_vec(),
                            ),
                            None => (204, Vec::new()),
                        }
                    } else if path.ends_with("/start") {
                        match script.start_refused {
                            Some(status) => {
                                (status, br#"{"message":"not started by the fake"}"#.to_vec())
                            }
                            None => (204, Vec::new()),
                        }
                    } else if path.ends_with("/wait") {
                        if script.wait_hangs {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        let n = world.lock().unwrap().made;
                        let code = script
                            .codes
                            .get(n.saturating_sub(1))
                            .or(script.codes.last())
                            .copied()
                            .unwrap_or(0);
                        (200, code.to_string().into_bytes())
                    } else if request.method == "DELETE" {
                        let listed = script.listed_undeletable
                            && script
                                .listed
                                .iter()
                                .any(|c| c["Id"] == id_of(&path).as_str());
                        if listed || fails.load(Ordering::Relaxed) {
                            (500, br#"{"message":"cannot delete"}"#.to_vec())
                        } else {
                            // By id, that id; by name, the one of that name.
                            let key = id_of(&path);
                            let mut world = world.lock().unwrap();
                            let id = if key.len() == 64 {
                                key
                            } else {
                                world
                                    .alive
                                    .iter()
                                    .find(|(_, c)| c["Names"][0] == key.as_str())
                                    .map(|(id, _)| id.clone())
                                    .unwrap_or_else(|| container_id(999))
                            };
                            world.alive.remove(&id);
                            (200, serde_json::to_vec(&json!([{"Id": id}])).unwrap())
                        }
                    } else {
                        (599, Vec::new())
                    };
                    answer(&mut stream, status, body).await;
                });
            }
        });
        Fake {
            _root: root,
            dir,
            seen,
            world,
            delete_fails,
            stop,
            task,
        }
    }

    fn client(&self) -> Client {
        Client::new(
            api::socket_connector(self.dir.clone(), "podman.sock".into(), Owner::Own),
            LIMIT,
        )
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Whether `delete` fails from now on.
    fn deletes_fail(&self, fail: bool) {
        self.delete_fails.store(fail, Ordering::Relaxed);
    }

    /// Stops every writer [`Script::fill_op_dir`] started.
    fn stop_writers(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The containers made and not deleted.
    fn alive(&self) -> usize {
        self.world.lock().unwrap().alive.len()
    }

    /// The bodies of every create, in order.
    fn creates(&self) -> Vec<Value> {
        self.seen()
            .iter()
            .filter(|s| s.path().ends_with("/containers/create"))
            .map(|s| serde_json::from_slice(&s.body).unwrap())
            .collect()
    }

    /// What was asked, as `METHOD /path` without the prefix and the ids.
    fn calls(&self) -> Vec<String> {
        self.seen()
            .iter()
            .map(|s| {
                let path = s.path().strip_prefix(api::PREFIX).unwrap_or_default();
                let path = path
                    .split('/')
                    .map(|part| if part.len() == 64 { "{id}" } else { part })
                    .collect::<Vec<_>>()
                    .join("/");
                format!("{} {path}", s.method)
            })
            .collect()
    }
}

// ---------------------------------------------------------------------
// The trees under a temporary directory

struct Layout {
    _root: tempfile::TempDir,
    trees: Trees,
}

/// The set-up's directories of the data tree under a temporary root, with
/// `transfer` 3730 and of the test's own user and group.
fn layout() -> Layout {
    let root = tempfile::tempdir().unwrap();
    let trees = Trees::at(
        &root.path().join("data-root"),
        &root.path().join("run-root"),
    );
    for dir in [
        &trees.data,
        &trees.transfer,
        &trees.logs,
        &trees.run_i,
        &trees.run_h,
        &trees.run_b,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::set_permissions(&trees.transfer, PermissionsExt::from_mode(0o3730)).unwrap();
    Layout { _root: root, trees }
}

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn op_dirs(trees: &Trees) -> Vec<String> {
    std::fs::read_dir(&trees.transfer)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(OP_PREFIX))
        .collect()
}

/// What the comparison needs: the recorded `info`, and the service's
/// limits as the recorded answer (which the assumed one copies) has them.
fn runtime() -> Runtime {
    let info: Info = serde_json::from_value(recorded("info")).unwrap();
    let inspect = recorded("inspect-initialized");
    let limit = |name: &str| {
        let list = inspect["HostConfig"]["Ulimits"].as_array().unwrap();
        let hard = list.iter().find(|u| u["Name"] == name).unwrap()["Hard"]
            .as_i64()
            .unwrap();
        u64::try_from(hard).unwrap_or(u64::MAX)
    };
    Runtime {
        info,
        service: ServiceLimits {
            open_files: limit("RLIMIT_NOFILE"),
            processes: limit("RLIMIT_NPROC"),
        },
        setup: false,
    }
}

fn maint(fake: &Fake, layout: &Layout) -> Maint {
    Maint::new(
        fake.client(),
        runtime(),
        MaintImage {
            id: IMAGE.into(),
            env: ImageEnv {
                path: "/usr/sbin:/usr/bin:/sbin:/bin".into(),
                lang: Some("C.UTF-8".into()),
            },
        },
        HUB.into(),
        MaintLimits::default(),
        Transfer::open(&layout.trees, me()).unwrap(),
    )
}

fn space() -> SpaceId {
    "7c9e6679-7425-40de-944b-e07fc1f90ae7".parse().unwrap()
}

// ---------------------------------------------------------------------
// The create body of each maintenance operation

fn bind(path: &str, writable: bool) -> Value {
    json!({
        "destination": path,
        "type": "bind",
        "source": path,
        "options": [if writable { "rw" } else { "ro" }, "nosuid", "nodev"],
    })
}

fn mask(root: &str) -> Value {
    json!({
        "destination": root,
        "type": "tmpfs",
        "source": "tmpfs",
        "options": ["ro", "nosuid", "nodev", "noexec", "notmpcopyup", "mode=0755", "size=65536"],
    })
}

/// Every maintenance body: the four capabilities and no other, no network,
/// as id 0, working in `/`, the shim as entrypoint in its `maint` mode,
/// and its mounts exactly `binds` between the shim and the roots' masks
/// before and `/tmp` after.
fn assert_maint_body(body: &Value, binds: &[Value], command: &[&str]) {
    assert_eq!(body["cap_drop"], json!(["ALL"]));
    assert_eq!(body["cap_add"], json!(MAINT_CAPABILITIES));
    assert_eq!(body["privileged"], json!(false));
    assert_eq!(body["no_new_privileges"], json!(true));
    assert_eq!(body["netns"], json!({"nsmode": "none"}));
    assert_eq!(body["network_options"], json!({}));
    assert_eq!(body["dns_server"], json!([]));
    assert_eq!(body["user"], json!("0:0"));
    assert_eq!(body["work_dir"], json!("/"));
    assert_eq!(body["image"], json!(IMAGE));
    assert_eq!(body["entrypoint"], json!([SHIM_PATH]));
    assert_eq!(body["command"], json!(command));
    assert_eq!(body["labels"]["openseat.role"], json!("maint"));
    assert_eq!(body["labels"]["openseat.hub"], json!(HUB));
    assert_eq!(body["labels"][OP_LABEL], json!(command[1]));
    let mut mounts = vec![bind(SHIM_PATH, false), mask(DATA_ROOT), mask(RUN_ROOT)];
    mounts.extend_from_slice(binds);
    mounts.push(json!({
        "destination": "/tmp",
        "type": "tmpfs",
        "source": "tmpfs",
        "options": ["rw", "nosuid", "nodev", format!("size={}", MaintLimits::default().tmp_bytes)],
    }));
    assert_eq!(body["mounts"], json!(mounts), "{command:?}");
    // One tree and at most one operation directory.
    let transfers = binds
        .iter()
        .filter(|b| {
            b["source"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{DATA_ROOT}/transfer/"))
        })
        .count();
    // (An operation directory handed to maintenance is itself the tree.)
    let handed_over = command[1] == "clear" && transfers == 1;
    assert_eq!(binds.len() - transfers + usize::from(handed_over), 1);
    assert!(transfers <= 1);
    assert!(
        body["name"]
            .as_str()
            .unwrap()
            .starts_with("openseat-maint-")
    );
}

fn data(rest: &str) -> String {
    format!("{DATA_ROOT}/data/{rest}")
}

/// The six calls of one maintenance container, in order: made,
/// initialised, compared (C120(1), C123(1)), started, waited for, deleted.
const ONE_CONTAINER: [&str; 6] = [
    "POST /containers/create",
    "POST /containers/{id}/init",
    "GET /containers/{id}/json",
    "POST /containers/{id}/start",
    "POST /containers/{id}/wait",
    "DELETE /containers/{id}",
];

/// `check-dir` of `path`, owned by `uid` with mode 0700.
fn check_dir<'a>(path: &'a str, uid: &'a str) -> [&'a str; 6] {
    ["maint", "check-dir", path, uid, uid, "0700"]
}

/// `mkdir` of `path`, owned by `uid` with mode 0700.
fn mkdir<'a>(path: &'a str, uid: &'a str) -> [&'a str; 6] {
    ["maint", "mkdir", path, uid, uid, "0700"]
}

#[tokio::test]
async fn prepare_categories_mounts_data_and_makes_the_four() {
    // Each category: not there as asked (1), then made (0).
    let fake = Fake::start(Script {
        codes: vec![1, 0, 1, 0, 1, 0, 1, 0],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    trees::prepare_categories(&m).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 8);
    for (pair, name) in bodies.chunks(2).zip(["spaces", "bundles", "envs", "runs"]) {
        let path = data(name);
        assert_maint_body(
            &pair[0],
            &[bind(&format!("{DATA_ROOT}/data"), false)],
            &check_dir(&path, "0"),
        );
        assert_maint_body(
            &pair[1],
            &[bind(&format!("{DATA_ROOT}/data"), true)],
            &mkdir(&path, "0"),
        );
    }
    // Each container made, compared, started, waited for and deleted.
    let calls = fake.calls();
    assert_eq!(calls.len(), 8 * ONE_CONTAINER.len());
    for one in calls.chunks(ONE_CONTAINER.len()) {
        assert_eq!(one, ONE_CONTAINER);
    }
    assert_eq!(fake.alive(), 0);
}

#[tokio::test]
async fn prepare_space_mounts_the_category_only() {
    let fake = Fake::start(Script {
        codes: vec![1, 0],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    let made = trees::prepare_space(&m, space(), 10001).await.unwrap();
    assert_eq!(made, PathBuf::from(data(&format!("spaces/{}", space()))));
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 2);
    let path = data(&format!("spaces/{}", space()));
    assert_maint_body(
        &bodies[0],
        &[bind(&data("spaces"), false)],
        &check_dir(&path, "10001"),
    );
    assert_maint_body(
        &bodies[1],
        &[bind(&data("spaces"), true)],
        &mkdir(&path, "10001"),
    );
    assert!(op_dirs(&layout.trees).is_empty());
}

/// [C120(6); third review M5] A directory that is there is taken as made
/// only with the owner and mode asked for.
#[tokio::test]
async fn prepare_space_takes_a_directory_only_as_asked() {
    // There, as asked (0): one container, read-only, nothing made.
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    trees::prepare_space(&m, space(), 10001).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 1);
    assert_maint_body(
        &bodies[0],
        &[bind(&data("spaces"), false)],
        &check_dir(&data(&format!("spaces/{}", space())), "10001"),
    );
    // There, but another owner's or of another mode (1): `mkdir` then
    // fails on it (1), and so does the whole, naming `mkdir`.
    let fake = Fake::start(Script {
        codes: vec![1, 1],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::prepare_space(&m, space(), 10001).await.unwrap_err();
    assert!(
        matches!(
            err,
            MaintError::Failed {
                op: "mkdir",
                status: 1,
                ..
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("shim maint mkdir"), "{err}");
    assert_eq!(fake.creates().len(), 2);
    // The id 0 is never a space's.
    assert!(matches!(
        trees::prepare_space(&m, space(), 0).await,
        Err(MaintError::Plan(_))
    ));
}

#[tokio::test]
async fn a_spaces_bundles_and_a_runs_directory_are_the_runtime_users() {
    let fake = Fake::start(Script {
        codes: vec![1, 0, 1, 0, 1, 0, 1, 0, 0],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    let made = trees::prepare_bundles(&m, space()).await.unwrap();
    assert_eq!(made, PathBuf::from(data(&format!("bundles/{}", space()))));
    let run = "4d2c0b1a-0000-4000-8000-000000000001";
    let made = trees::prepare_run(&m, run, 10001).await.unwrap();
    assert_eq!(made, PathBuf::from(data(&format!("runs/{run}"))));
    trees::remove_run(&m, run, LIMIT).await.unwrap();
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 9);
    assert_maint_body(
        &bodies[1],
        &[bind(&data("bundles"), true)],
        &mkdir(&data(&format!("bundles/{}", space())), "0"),
    );
    assert_maint_body(
        &bodies[3],
        &[bind(&data("runs"), true)],
        &mkdir(&data(&format!("runs/{run}")), "0"),
    );
    for (pair, name) in bodies[4..8].chunks(2).zip(["work", "output"]) {
        let path = data(&format!("runs/{run}/{name}"));
        assert_maint_body(
            &pair[0],
            &[bind(&data(&format!("runs/{run}")), false)],
            &check_dir(&path, "10001"),
        );
        assert_maint_body(
            &pair[1],
            &[bind(&data(&format!("runs/{run}")), true)],
            &mkdir(&path, "10001"),
        );
    }
    assert_maint_body(
        &bodies[8],
        &[bind(&data("runs"), true)],
        &["maint", "remove", &data("runs"), run],
    );
    assert!(matches!(
        trees::prepare_run(&m, "../x", 10001).await,
        Err(MaintError::Plan(_))
    ));
}

#[tokio::test]
async fn remove_space_removes_both_trees_by_their_categories() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let covered = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap();
    assert_eq!(
        covered,
        trees::SpaceRemoved {
            data: true,
            bundles: true,
            ..Default::default()
        }
    );
    // Each tree: checked as the space's (or the runtime user's), then
    // removed.
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 4);
    let name = space().to_string();
    let spaces = data(&format!("spaces/{name}"));
    let bundles = data(&format!("bundles/{name}"));
    assert_maint_body(
        &bodies[0],
        &[bind(&data("spaces"), false)],
        &check_dir(&spaces, "10001"),
    );
    assert_maint_body(
        &bodies[1],
        &[bind(&data("spaces"), true)],
        &["maint", "remove", &data("spaces"), &name],
    );
    assert_maint_body(
        &bodies[2],
        &[bind(&data("bundles"), false)],
        &check_dir(&bundles, "0"),
    );
    assert_maint_body(
        &bodies[3],
        &[bind(&data("bundles"), true)],
        &["maint", "remove", &data("bundles"), &name],
    );
}

/// [C120(4); third review M4] The space's runs and runtime directories are
/// removed with it; a run that is left keeps the id (no `Ok`), and every
/// other tree is still tried.
#[tokio::test]
async fn remove_space_removes_its_runs_and_a_left_run_keeps_the_id() {
    let runs = vec!["r1".to_owned(), "r2".to_owned()];
    let dirs = vec!["i1".to_owned()];
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let covered = trees::remove_space(&m, space(), 10001, &runs, &dirs, LIMIT)
        .await
        .unwrap();
    assert_eq!(covered.runs, runs);
    assert_eq!(covered.run_dirs, dirs);
    assert!(covered.data && covered.bundles);
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 4 + 4 + 1 + 2 + 2);
    // Each run: its directory the runtime user's, its `work` and `output`
    // the space's, then removed.
    for (four, run) in bodies.chunks(4).zip(&runs) {
        let at = data(&format!("runs/{run}"));
        assert_maint_body(
            &four[0],
            &[bind(&data("runs"), false)],
            &check_dir(&at, "0"),
        );
        for (body, name) in four[1..3].iter().zip(["work", "output"]) {
            assert_maint_body(
                body,
                &[bind(&at, false)],
                &check_dir(&format!("{at}/{name}"), "10001"),
            );
        }
        assert_maint_body(
            &four[3],
            &[bind(&data("runs"), true)],
            &["maint", "remove", &data("runs"), run],
        );
    }
    let dir = format!("{RUN_ROOT}/i/i1");
    assert_maint_body(&bodies[8], &[bind(&dir, true)], &["maint", "clear", &dir]);
    // The first run's removal fails: not `Ok`, so the caller keeps the
    // space's container id (C104); the rest was still removed.
    let fake = Fake::start(Script {
        codes: vec![0, 0, 0, 1, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &runs, &dirs, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Failed { op: "remove", status: 1, tree } if tree == Path::new(&data("runs"))),
        "{err}"
    );
    assert_eq!(fake.creates().len(), 13, "every tree was still tried");
}

#[tokio::test]
async fn remove_space_fails_while_a_tree_is_left() {
    // The second removal is refused: not `Ok`, so the caller keeps the
    // space's container id (C104).
    let fake = Fake::start(Script {
        codes: vec![0, 0, 0, 1],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Failed { op: "remove", status: 1, tree } if tree == Path::new(&data("bundles"))),
        "{err}"
    );
}

/// [C122(7); review N7] A space's tree is removed only when it is the
/// space's: one of another id is refused and left; one not there is
/// covered; a name that is not one refuses the whole before anything runs.
/// Mutation caught: `remove_space` removing a tree without `check-dir`
/// first (the first two cases then see a `remove`), or taking status 1 as
/// "not there".
#[tokio::test]
async fn remove_space_removes_only_what_is_the_spaces() {
    let layout = layout();
    let words = |fake: &Fake| -> Vec<(String, String)> {
        fake.creates()
            .iter()
            .map(|b| {
                let word = b["command"][1].as_str().unwrap().to_owned();
                // `check-dir <path> …`, `remove <category> <name>`.
                let at = if word == "remove" { 3 } else { 2 };
                (word, b["command"][at].as_str().unwrap().to_owned())
            })
            .collect()
    };
    // `data/spaces/<space>` is there, but not as the space's (1): refused
    // and not removed; the bundles are still removed.
    let fake = Fake::start(Script {
        codes: vec![1, 0, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap_err();
    let spaces = data(&format!("spaces/{}", space()));
    assert!(
        matches!(&err, MaintError::NotOwned { tree, uid: 10001 } if tree == Path::new(&spaces)),
        "{err}"
    );
    assert!(err.to_string().contains("never removed"), "{err}");
    let name = space().to_string();
    assert_eq!(
        words(&fake),
        [
            ("check-dir".to_owned(), spaces.clone()),
            ("check-dir".to_owned(), data(&format!("bundles/{name}"))),
            ("remove".to_owned(), name.clone()),
        ]
    );
    assert_eq!(fake.creates()[2]["command"][2], json!(data("bundles")));
    // A run whose `output` is another id's: nothing of that run is
    // removed; the space's own trees still are.
    let fake = Fake::start(Script {
        codes: vec![0, 0, 1, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &["r1".to_owned()], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::NotOwned { tree, .. } if tree == Path::new(&data("runs/r1/output"))),
        "{err}"
    );
    let removed: Vec<_> = words(&fake)
        .into_iter()
        .filter(|(word, _)| word == "remove")
        .map(|(_, name)| name)
        .collect();
    assert_eq!(removed, [name.clone(), name.clone()]);
    // Nothing there (3): covered, and nothing removed.
    let fake = Fake::start(Script {
        codes: vec![3],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let covered = trees::remove_space(&m, space(), 10001, &["r1".to_owned()], &[], LIMIT)
        .await
        .unwrap();
    assert_eq!(
        covered,
        trees::SpaceRemoved {
            runs: vec!["r1".to_owned()],
            run_dirs: Vec::new(),
            data: true,
            bundles: true,
        }
    );
    assert!(words(&fake).iter().all(|(word, _)| word == "check-dir"));
    assert_eq!(fake.creates().len(), 3);
    // A name that is not one, or the id 0: refused before anything runs.
    let fake = Fake::start(Script::default());
    let m = maint(&fake, &layout);
    for (uid, runs, dirs) in [
        (10001, vec!["../r".to_owned()], vec![]),
        (10001, vec!["r1".to_owned()], vec!["a/b".to_owned()]),
        (0, vec![], vec![]),
    ] {
        let err = trees::remove_space(&m, space(), uid, &runs, &dirs, LIMIT)
            .await
            .unwrap_err();
        assert!(matches!(err, MaintError::Plan(_)), "{err}");
    }
    assert!(fake.creates().is_empty());
}

#[tokio::test]
async fn empty_run_dir_mounts_that_directory_alone() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let id = "3f2b8c1e-5d4a-4c6b-9e7f-1a2b3c4d5e6f";
    trees::empty_run_dir(&m, id).await.unwrap();
    let dir = format!("{RUN_ROOT}/i/{id}");
    assert_maint_body(
        &fake.creates()[0],
        &[bind(&dir, true)],
        &["maint", "clear", &dir],
    );
    for bad in ["..", "a/b", ".hidden", ""] {
        assert!(matches!(
            trees::empty_run_dir(&m, bad).await,
            Err(MaintError::Plan(_))
        ));
    }
    assert_eq!(fake.creates().len(), 1, "nothing sent for a bad id");
}

#[tokio::test]
async fn crossing_in_and_out_mount_one_tree_and_one_operation_directory() {
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir_all(from.join("sub")).unwrap();
    std::fs::write(from.join("sub/app.py"), b"print(1)").unwrap();
    let bundle = Tree::Bundle(space(), "b1".into());
    // In: the Hub's archive, unpacked by maintenance; the fake does not
    // unpack, but the archive was there for it to read.
    let summary = m
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap();
    assert_eq!((summary.files, summary.directories), (1, 1));
    let bodies = fake.creates();
    let op = bodies[0]["command"][2].as_str().unwrap().to_owned();
    let op_dir = op.strip_suffix(&format!("/{ARCHIVE}")).unwrap().to_owned();
    assert!(
        op_dir.starts_with(&format!("{DATA_ROOT}/transfer/{OP_PREFIX}")),
        "{op_dir}"
    );
    let limits = [
        "--max-bytes",
        "1048576",
        "--max-entries",
        "100",
        "--max-depth",
        "16",
    ];
    let tree = data(&format!("bundles/{}/b1", space()));
    let mut command = vec!["maint", "unpack", &op, &tree, "0", "0"];
    command.extend(limits);
    assert_maint_body(
        &bodies[0],
        &[bind(&tree, true), bind(&op_dir, false)],
        &command,
    );
    assert!(op_dirs(&layout.trees).is_empty(), "removed after");

    // Out: maintenance packs into a directory of its own; the fake wrote
    // nothing, so the Hub finds no archive, and the directory is removed.
    let into = hub.path().join("output");
    std::fs::create_dir(&into).unwrap();
    let output = Tree::RunTree("r1".into(), true);
    let err = m
        .cross_out(&output, &into, LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(matches!(err, MaintError::Transfer(_)), "{err}");
    let bodies = fake.creates();
    let op = bodies[1]["command"][3].as_str().unwrap().to_owned();
    let op_dir = op.strip_suffix(&format!("/{ARCHIVE}")).unwrap().to_owned();
    let tree = data("runs/r1/output");
    let mut command = vec!["maint", "pack", &tree, &op];
    command.extend(limits);
    assert_maint_body(
        &bodies[1],
        &[bind(&tree, false), bind(&op_dir, true)],
        &command,
    );
    assert!(op_dirs(&layout.trees).is_empty(), "removed after");
}

#[tokio::test]
async fn an_operation_directory_is_removed_after_a_failed_operation() {
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    let bundle = Tree::Bundle(space(), "b1".into());
    // Refused by the shim (status 1).
    let layout = layout();
    let fake = Fake::start(Script {
        codes: vec![1],
        ..Script::default()
    });
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MaintError::Failed { op: "unpack", .. }),
        "{err}"
    );
    assert!(op_dirs(&layout.trees).is_empty());
    // Refused by the runtime before any container was made.
    let fake = Fake::start(Script {
        create_refused: Some(500),
        ..Script::default()
    });
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(matches!(err, MaintError::Api(_)), "{err}");
    assert!(op_dirs(&layout.trees).is_empty());
    // A container that cannot be deleted: left over, and said so.
    let fake = Fake::start(Script {
        codes: vec![1],
        ..Script::default()
    });
    fake.deletes_fail(true);
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::LeftOver { status: Some(1), may_run: false, name, .. } if name.starts_with("openseat-maint-")),
        "{err}"
    );
    assert!(op_dirs(&layout.trees).is_empty());
    // A tree the archive refuses: nothing is sent.
    std::os::unix::fs::symlink("/etc", from.join("l")).unwrap();
    let fifo = from.join("p");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o600),
        0,
    )
    .unwrap();
    let fake = Fake::start(Script::default());
    let err = maint(&fake, &layout)
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Transfer(TransferError::Refused(r)) if r.entry == "p"),
        "{err}"
    );
    assert!(fake.creates().is_empty());
    assert!(op_dirs(&layout.trees).is_empty());
}

#[tokio::test]
async fn at_start_left_over_containers_and_operation_directories_are_removed() {
    let mine = |n: usize, role: &str| {
        json!({
            "Id": container_id(1000 + n),
            "Names": [format!("openseat-{role}-{n}")],
            "Labels": {"openseat.hub": HUB, "openseat.role": role},
            "State": "exited",
        })
    };
    let fake = Fake::start(Script {
        listed: vec![mine(1, "maint"), mine(2, "instance"), mine(3, "maint")],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    // A stopped Hub left an operation directory with its archive.
    let left = OpDir::make(m.transfer()).unwrap();
    std::fs::write(left.host_path().join(ARCHIVE), b"left").unwrap();
    std::mem::forget(left);
    // The runtime user planted entries; they are not the Hub's, and are
    // counted, not kept.
    std::fs::write(layout.trees.transfer.join("planted"), b"").unwrap();
    std::fs::create_dir(
        layout
            .trees
            .transfer
            .join(format!("{OP_PREFIX}{}", "0".repeat(32))),
    )
    .unwrap();
    std::fs::set_permissions(
        layout
            .trees
            .transfer
            .join(format!("{OP_PREFIX}{}", "0".repeat(32))),
        PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let started = trees::start(&m).await.unwrap();
    assert_eq!(
        started.containers.removed,
        ["openseat-maint-1", "openseat-maint-3"]
    );
    assert!(started.containers.kept.is_empty());
    let cleaned = started.op_dirs.unwrap();
    // The Hub's own directory of that name is removed too: it is the
    // Hub's user's; only the planted file is foreign.
    assert_eq!((cleaned.removed, cleaned.kept, cleaned.foreign), (2, 0, 1));
    assert!(op_dirs(&layout.trees).is_empty());
    // The instance was not touched; the categories were then looked at.
    let calls = fake.calls();
    assert_eq!(calls[0], "GET /containers/json");
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("DELETE")).count(),
        2 + 4
    );
    assert_eq!(fake.creates().len(), 4);
}

// ---------------------------------------------------------------------
// [C120(1); third review M1] Compared before it starts

/// Podman dropped the masks' `notmpcopyup` (the image's content copied
/// into them).
fn copied_up(answer: &mut Value) {
    for options in answer["HostConfig"]["Tmpfs"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        let text = options.as_str().unwrap().to_owned();
        if !text.contains("tmpcopyup") {
            *options = json!(format!("{text},tmpcopyup"));
        }
    }
}

/// Podman ran the image's own entrypoint.
fn other_entrypoint(answer: &mut Value) {
    answer["Config"]["Entrypoint"] = json!("/bin/sh");
    answer["Path"] = json!("/bin/sh");
}

#[tokio::test]
async fn a_maintenance_container_that_differs_is_deleted_before_it_starts() {
    for (change, what) in [
        (copied_up as fn(&mut Value), "the memory-backed mounts"),
        (other_entrypoint, "the entrypoint"),
    ] {
        let fake = Fake::start(Script {
            inspect_change: Some(change),
            ..Script::default()
        });
        let layout = layout();
        let m = maint(&fake, &layout);
        let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
            .await
            .unwrap_err();
        match &err {
            MaintError::Differs { name, differences } => {
                assert!(name.starts_with("openseat-maint-"), "{err}");
                assert!(differences.iter().any(|d| d.what == what), "{err}");
            }
            other => panic!("{what}: {other}"),
        }
        // Made, initialised, compared, deleted; never started.
        let calls = fake.calls();
        assert_eq!(
            &calls[..4],
            [
                "POST /containers/create",
                "POST /containers/{id}/init",
                "GET /containers/{id}/json",
                "DELETE /containers/{id}",
            ]
        );
        assert!(!calls.iter().any(|c| c.ends_with("/start")), "{calls:?}");
        assert_eq!(fake.alive(), 0);
    }
}

// ---------------------------------------------------------------------
// [C120(2); third review M2, M11] What is left is bounded

/// [C123(1)] An `init` the runtime refused: the container is deleted, never
/// inspected or started, and nothing is left; when its delete fails too,
/// it is left but never ran (as after a refused start).
#[tokio::test]
async fn a_refused_init_is_deleted_and_never_started() {
    let layout = layout();
    let fake = Fake::start(Script {
        init_refused: Some(500),
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(matches!(err, MaintError::Api(_)), "{err}");
    assert_eq!(
        fake.calls(),
        [
            "POST /containers/create",
            "POST /containers/{id}/init",
            "DELETE /containers/{id}",
        ]
    );
    assert_eq!((m.left_over(), fake.alive()), (0, 0));
    fake.deletes_fail(true);
    let err = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(
        matches!(err, MaintError::LeftOver { may_run: false, .. }),
        "{err}"
    );
    assert_eq!(m.left_over(), 1);
}

#[tokio::test]
async fn a_refused_start_is_deleted_and_a_lost_create_is_counted() {
    let layout = layout();
    // A start the runtime refused: the container is deleted, nothing is
    // left.
    let fake = Fake::start(Script {
        start_refused: Some(500),
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(matches!(err, MaintError::Api(_)), "{err}");
    assert_eq!(m.left_over(), 0);
    assert_eq!(fake.alive(), 0);
    // The same, and its delete fails: left, but it never ran.
    fake.deletes_fail(true);
    let err = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(
        matches!(err, MaintError::LeftOver { may_run: false, .. }),
        "{err}"
    );
    assert_eq!(m.left_over(), 1);
    trees::empty_run_dir(&m, "i2")
        .await
        .expect_err("still refused, but not busy");
    // A create whose answer was lost: made, perhaps; counted, not busy.
    let fake = Fake::start(Script {
        create_lost: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(
        matches!(
            &err,
            MaintError::LeftOver {
                status: None,
                may_run: false,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(m.left_over(), 1);
    assert_eq!(fake.alive(), 1);
    // Housekeeping removes it by label, and it is no longer counted.
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.removed.len(), 1);
    assert_eq!(done.op_dirs, None, "nothing was kept in transfer");
    assert_eq!(m.left_over(), 0);
    assert_eq!(fake.alive(), 0);
}

#[tokio::test]
async fn a_container_that_may_still_run_keeps_its_tree_busy() {
    let layout = layout();
    let fake = Fake::start(Script {
        wait_hangs: true,
        ..Script::default()
    });
    fake.deletes_fail(true);
    let m = maint(&fake, &layout);
    let short = Duration::from_secs(1);
    // A wait that did not answer, and a delete that failed: it may run.
    let err = trees::remove_run(&m, "r1", short).await.unwrap_err();
    assert!(
        matches!(
            &err,
            MaintError::LeftOver {
                status: None,
                may_run: true,
                ..
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("did not end within 1 s"), "{err}");
    assert_eq!(m.left_over(), 1);
    let made = fake.creates().len();
    // Its tree is busy, and every tree inside it; nothing is made.
    for busy in [
        trees::remove_run(&m, "r2", short).await,
        trees::prepare_run(&m, "r3", 10001).await.map(|_| ()),
    ] {
        let err = busy.unwrap_err();
        assert!(err.is_busy(), "{err}");
        assert!(err.to_string().contains("may still run"), "{err}");
    }
    assert_eq!(fake.creates().len(), made, "nothing was made while busy");
    // Another tree is not.
    let other = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(!other.is_busy(), "{other}");
    // Once housekeeping removed them, the tree is free again.
    fake.deletes_fail(false);
    trees::housekeeping(&m).await.unwrap();
    assert_eq!(m.left_over(), 0);
    let fake2 = Fake::start(Script::default());
    let m2 = maint(&fake2, &layout);
    trees::remove_run(&m2, "r2", short).await.unwrap();
}

#[tokio::test]
async fn above_the_bound_of_leftovers_nothing_is_made() {
    let layout = layout();
    let fake = Fake::start(Script::default());
    fake.deletes_fail(true);
    let m = maint(&fake, &layout);
    for n in 0..MAX_LEFT_OVER {
        let err = trees::empty_run_dir(&m, &format!("i{n}"))
            .await
            .unwrap_err();
        assert!(matches!(err, MaintError::LeftOver { .. }), "{err}");
    }
    assert_eq!(m.left_over(), MAX_LEFT_OVER);
    let made = fake.creates().len();
    let err = trees::empty_run_dir(&m, "other").await.unwrap_err();
    assert!(err.is_busy(), "{err}");
    assert!(err.to_string().contains("could not be removed"), "{err}");
    assert_eq!(fake.creates().len(), made);
    // Housekeeping that cannot remove them either keeps them counted.
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.kept.len(), MAX_LEFT_OVER);
    assert_eq!(m.left_over(), MAX_LEFT_OVER);
    // Once it can, maintenance runs again.
    fake.deletes_fail(false);
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.removed.len(), MAX_LEFT_OVER);
    assert_eq!(m.left_over(), 0);
    trees::empty_run_dir(&m, "other").await.unwrap();
}

/// A maintenance container of this Hub's, as `list` gives it.
fn listed(n: usize, state: &str, mounts: &[String]) -> Value {
    json!({
        "Id": container_id(2000 + n),
        "Names": [format!("openseat-maint-l{n}")],
        "Labels": {"openseat.hub": HUB, "openseat.role": "maint"},
        "State": state,
        "Mounts": mounts,
    })
}

/// [C122(5); review N1] A leftover the housekeeping cannot delete is
/// counted, also when another Hub process left it (a restart), and keeps
/// the trees it mounts busy while its state says it may run. Mutation
/// caught: `remove_left_over` not counting what it keeps (nothing is then
/// counted or busy), or `may_run` taking every state as ended.
#[tokio::test]
async fn a_left_over_that_cannot_be_deleted_is_counted_across_a_restart() {
    let layout = layout();
    let x = |id: &str| format!("{RUN_ROOT}/i/{id}");
    let fake = Fake::start(Script {
        listed: vec![
            listed(1, "running", &[SHIM_PATH.to_owned(), x("x1")]),
            listed(2, "exited", &[x("x2")]),
        ],
        listed_undeletable: true,
        ..Script::default()
    });
    // A new `Maint`: this process knows of neither.
    let m = maint(&fake, &layout);
    let started = trees::start(&m).await.unwrap();
    assert!(started.containers.removed.is_empty());
    assert_eq!(started.containers.kept.len(), 2);
    assert_eq!(m.left_over(), 2);
    let err = trees::empty_run_dir(&m, "x1").await.unwrap_err();
    assert!(err.is_busy(), "{err}");
    assert!(err.to_string().contains("may still run"), "{err}");
    trees::empty_run_dir(&m, "x2").await.unwrap();
    // Still counted at the next housekeeping, which cannot delete them
    // either.
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.kept.len(), 2);
    assert_eq!(m.left_over(), 2);
    // One that may run and names no mount of the kind's: every tree is
    // busy.
    let fake = Fake::start(Script {
        listed: vec![listed(3, "running", &[])],
        listed_undeletable: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    m.remove_left_over().await.unwrap();
    for busy in [
        trees::empty_run_dir(&m, "x3").await,
        trees::prepare_space(&m, space(), 10001).await.map(|_| ()),
    ] {
        let err = busy.unwrap_err();
        assert!(err.is_busy(), "{err}");
    }
    assert!(fake.creates().is_empty());
}

/// [C122(5); review N2] An operation whose future is dropped after its
/// create counts its container: once made, as one that may run, its tree
/// busy until the housekeeping removed it; while its create is under way,
/// as one that cannot have run. The operation directory a dropped crossing
/// kept is reported. Mutation caught: `Running`'s drop only taking the name
/// out of those under way (nothing is then counted or busy), or `OpDir`'s
/// drop not keeping the name (`dropped` is then empty).
#[tokio::test]
async fn an_operation_dropped_after_its_create_counts_its_container() {
    let layout = layout();
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    let fake = Fake::start(Script {
        wait_hangs: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let bundle = Tree::Bundle(space(), "b1".into());
    let mut crossing = Box::pin(m.cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT));
    let waited = async {
        while !fake.calls().iter().any(|c| c.ends_with("/wait")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = &mut crossing => panic!("the crossing ended"),
        () = waited => {}
    }
    assert_eq!(m.under_way(), 1);
    let op = op_dirs(&layout.trees);
    assert_eq!(op.len(), 1);
    // What the container wrote there, which the drop does not remove.
    std::fs::write(layout.trees.transfer.join(&op[0]).join("written"), b"x").unwrap();
    drop(crossing);
    assert_eq!(m.under_way(), 0);
    assert_eq!(m.left_over(), 1);
    assert_eq!(m.transfer().kept(), 1);
    let err = trees::prepare_bundles(&m, space()).await.unwrap_err();
    assert!(err.is_busy(), "{err}");
    assert!(err.to_string().contains("may still run"), "{err}");
    // The housekeeping removes the container and the directory, and says
    // which directory the dropped operation kept.
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.removed.len(), 1);
    assert_eq!(done.dropped, op);
    assert_eq!(done.op_dirs.unwrap().removed, 1);
    assert_eq!((m.left_over(), m.transfer().kept()), (0, 0));
    assert!(op_dirs(&layout.trees).is_empty());
    assert!(trees::housekeeping(&m).await.unwrap().dropped.is_empty());
    // Dropped while its create is under way.
    let fake = Fake::start(Script {
        create_hangs: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let mut removing = Box::pin(trees::remove_run(&m, "r1", LIMIT));
    let sent = async {
        while fake.creates().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = &mut removing => panic!("the removal ended"),
        () = sent => {}
    }
    drop(removing);
    assert_eq!((m.under_way(), m.left_over()), (0, 1));
    // Not busy: it was never started.
    let fake2 = Fake::start(Script::default());
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.removed.len(), 1);
    assert_eq!(m.left_over(), 0);
    drop(fake2);
}

/// [C122(5); review N8] Operations under way count against the bound of
/// eight with those left: each may be left. Mutation caught: `admit`
/// counting only what is left (the ninth is then made).
#[tokio::test]
async fn operations_under_way_count_against_the_bound() {
    // Eight left at most, inside the reserve of containers per entry; the
    // rest of the reserve is for probes and self-tests (4.3-D, 4.3-F).
    assert_eq!(maint::CONTAINER_RESERVE, 32);
    assert_eq!(
        MAX_LEFT_OVER + maint::OTHER_RESERVE,
        maint::CONTAINER_RESERVE
    );
    let layout = layout();
    let fake = Fake::start(Script {
        wait_hangs: true,
        ..Script::default()
    });
    let m = Arc::new(maint(&fake, &layout));
    let short = Duration::from_secs(2);
    let tasks: Vec<_> = (0..MAX_LEFT_OVER)
        .map(|n| {
            let m = m.clone();
            tokio::spawn(async move { trees::remove_run(&m, &format!("r{n}"), short).await })
        })
        .collect();
    while fake.calls().iter().filter(|c| c.ends_with("/wait")).count() < MAX_LEFT_OVER {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(m.under_way(), MAX_LEFT_OVER);
    let err = trees::remove_run(&m, "other", short).await.unwrap_err();
    assert!(err.is_busy(), "{err}");
    assert!(
        err.to_string()
            .contains(&format!("{MAX_LEFT_OVER} are under way")),
        "{err}"
    );
    assert_eq!(
        fake.creates().len(),
        MAX_LEFT_OVER,
        "the ninth was not made"
    );
    for task in tasks {
        let err = task.await.unwrap().unwrap_err();
        assert!(matches!(err, MaintError::TimedOut { .. }), "{err}");
    }
    assert_eq!((m.under_way(), m.left_over()), (0, 0));
    let err = trees::remove_run(&m, "other", short).await.unwrap_err();
    assert!(!err.is_busy(), "{err}");
}

// ---------------------------------------------------------------------
// [C120(3), C120(6); third review M3, M8] The Hub's removal always ends

#[tokio::test]
async fn a_crossing_whose_operation_directory_keeps_filling_ends_and_says_so() {
    let layout = layout();
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    // The shim refuses (1), and meanwhile the runtime user keeps adding
    // to the operation directory through a descriptor it holds.
    let fake = Fake::start(Script {
        codes: vec![1],
        fill_op_dir: Some(layout.trees.transfer.clone()),
        transfer: Some(layout.trees.transfer.clone()),
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let started = Instant::now();
    let err = m
        .cross_in(
            &from,
            &Tree::Bundle(space(), "b1".into()),
            (0, 0),
            LIMITS,
            LIMIT,
        )
        .await
        .unwrap_err();
    // The writers stop at once: what follows does not race them.
    fake.stop_writers();
    assert!(
        started.elapsed() < transfer::REMOVE_TIME + Duration::from_secs(10),
        "the removal was bounded"
    );
    match &err {
        MaintError::OpDirKept { after, why, .. } => {
            assert!(
                matches!(
                    after.as_deref(),
                    Some(MaintError::Failed { op: "unpack", .. })
                ),
                "{err}"
            );
            // Ended by its bound, not by any other failure (review N9).
            assert!(why.contains("given up at its bound"), "{err}");
        }
        other => panic!("{other}"),
    }
    assert!(err.to_string().contains("could not be removed"), "{err}");
    assert_eq!(m.transfer().kept(), 1);
    // Closed to the runtime user before the removal began.
    let left = op_dirs(&layout.trees);
    assert_eq!(left.len(), 1);
    let mode = std::fs::metadata(layout.trees.transfer.join(&left[0]))
        .unwrap()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    // With the writers stopped, housekeeping removes it: the Hub itself,
    // or, when what they wrote is more than its bound, maintenance.
    std::thread::sleep(Duration::from_millis(100));
    let done = trees::housekeeping(&m).await.unwrap();
    let cleaned = done.op_dirs.clone().expect("a directory was kept");
    let handed: Vec<_> = done
        .by_maintenance
        .iter()
        .filter(|(_, why)| why.is_none())
        .collect();
    assert_eq!(cleaned.removed + handed.len() as u64, 1, "{done:?}");
    assert_eq!(m.transfer().kept(), 0);
    assert!(op_dirs(&layout.trees).is_empty());
}

/// [C122(6); review N5, N6] An operation directory the Hub cannot empty
/// within its bound (here more directories than [`transfer::REMOVE_DIRS`],
/// per operation; on a real host also a subdirectory the runtime user
/// made 0700) is kept, and the housekeeping hands it to a maintenance
/// container that mounts only that directory and clears it, after opening
/// it to the runtime's group again; the Hub then removes it. Mutation
/// caught: the housekeeping without the hand-over (the directory then stays
/// kept for ever), or the hand-over without reopening it (the fake sees
/// mode 0700).
#[tokio::test]
async fn an_operation_directory_the_hub_cannot_empty_is_handed_to_maintenance() {
    let layout = layout();
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    let fake = Fake::start(Script {
        transfer: Some(layout.trees.transfer.clone()),
        plant_dirs: 2 * usize::try_from(transfer::REMOVE_DIRS).unwrap() + 16,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = m
        .cross_in(
            &from,
            &Tree::Bundle(space(), "b1".into()),
            (0, 0),
            LIMITS,
            LIMIT,
        )
        .await
        .unwrap_err();
    match &err {
        MaintError::OpDirKept {
            after: None, why, ..
        } => assert!(why.contains("given up at its bound"), "{err}"),
        other => panic!("{other}"),
    }
    assert_eq!(m.transfer().kept(), 1);
    let left = op_dirs(&layout.trees);
    assert_eq!(left.len(), 1);
    // The Hub's own clean gives up again; maintenance takes it.
    let done = trees::housekeeping(&m).await.unwrap();
    let cleaned = done.op_dirs.unwrap();
    assert_eq!((cleaned.removed, cleaned.kept), (0, 1));
    assert_eq!(done.by_maintenance, [(left[0].clone(), None)]);
    let at = format!("{DATA_ROOT}/transfer/{}", left[0]);
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 2);
    assert_maint_body(&bodies[1], &[bind(&at, true)], &["maint", "clear", &at]);
    let cleared = fake.world.lock().unwrap().cleared.clone();
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].0, left[0]);
    assert_eq!(cleared[0].1 & 0o777, OP_MODE);
    assert_eq!(m.transfer().kept(), 0);
    assert!(op_dirs(&layout.trees).is_empty());
    // Only an operation directory's name is handed over.
    for bad in ["op-../x", "x", &format!("{OP_PREFIX}{}", "g".repeat(32))] {
        assert!(matches!(
            m.plan(
                &openseat_exec::podman::maint::MaintOp::Clear,
                &Tree::OpDir(bad.to_owned()),
                None
            ),
            Err(MaintError::Plan(_))
        ));
    }
}

#[test]
fn clean_counts_what_is_not_the_hubs_and_keeps_no_name_of_it() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    for n in 0..5000 {
        std::fs::write(layout.trees.transfer.join(format!("planted-{n}")), b"").unwrap();
    }
    let left = OpDir::make(&transfer).unwrap();
    std::mem::forget(left);
    let cleaned = transfer.clean().unwrap();
    assert_eq!(cleaned.removed, 1);
    assert_eq!(cleaned.foreign, 5000);
    assert!(cleaned.kept_names.is_empty());
}

// ---------------------------------------------------------------------
// Operation directories and archives on the Hub's side

#[test]
fn an_operation_directory_is_the_hubs_random_and_0770() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let a = OpDir::make(&transfer).unwrap();
    let b = OpDir::make(&transfer).unwrap();
    assert_ne!(a.name(), b.name());
    let rest = a.name().strip_prefix(OP_PREFIX).unwrap();
    assert_eq!(rest.len(), 32);
    let meta = std::fs::symlink_metadata(a.host_path()).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.mode() & 0o7777, OP_MODE);
    assert_eq!(meta.uid(), me());
    assert_eq!(
        meta.gid(),
        std::fs::metadata(&layout.trees.transfer).unwrap().gid()
    );
    assert_eq!(
        a.path(),
        PathBuf::from(format!("{DATA_ROOT}/transfer/{}", a.name()))
    );
    // Removed with what it holds, by `remove` or when dropped.
    std::fs::create_dir(a.host_path().join("d")).unwrap();
    std::fs::write(a.host_path().join("d/f"), b"x").unwrap();
    let a_path = a.host_path();
    a.remove().unwrap();
    assert!(!a_path.exists());
    let b_path = b.host_path();
    drop(b);
    assert!(!b_path.exists());
}

#[test]
fn transfer_is_refused_unless_it_is_the_set_ups() {
    let layout = layout();
    // Not sticky.
    std::fs::set_permissions(&layout.trees.transfer, PermissionsExt::from_mode(0o2730)).unwrap();
    let err = Transfer::open(&layout.trees, me()).unwrap_err();
    assert!(err.to_string().contains("sticky"), "{err}");
    // A link in its place.
    let real = layout.trees.transfer.with_file_name("real");
    std::fs::rename(&layout.trees.transfer, &real).unwrap();
    std::fs::set_permissions(&real, PermissionsExt::from_mode(0o3730)).unwrap();
    std::os::unix::fs::symlink(&real, &layout.trees.transfer).unwrap();
    assert!(Transfer::open(&layout.trees, me()).is_err());
    // A link on the way.
    let other = layout
        .trees
        .data
        .parent()
        .unwrap()
        .with_file_name("other-root");
    std::os::unix::fs::symlink(layout.trees.data.parent().unwrap(), &other).unwrap();
    std::fs::remove_file(&layout.trees.transfer).unwrap();
    std::fs::rename(&real, &layout.trees.transfer).unwrap();
    let through = Trees::at(&other, layout.trees.run_i.parent().unwrap());
    assert!(Transfer::open(&layout.trees, me()).is_ok());
    assert!(Transfer::open(&through, me()).is_err());
}

#[test]
fn an_archive_crosses_both_ways_by_the_rules() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let tree = hub.path().join("tree");
    std::fs::create_dir_all(tree.join("a/b")).unwrap();
    std::fs::write(tree.join("a/b/f"), b"content").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", tree.join("a/l")).unwrap();
    let op = OpDir::make(&transfer).unwrap();
    let sent = transfer::from_hub(&op, &tree, LIMITS).unwrap();
    let archive = op.host_path().join(ARCHIVE);
    assert_eq!(
        std::fs::metadata(&archive).unwrap().mode() & 0o7777,
        transfer::ARCHIVE_MODE
    );
    let into = hub.path().join("into");
    std::fs::create_dir(&into).unwrap();
    let got = transfer::to_hub(&op, &into, LIMITS).unwrap();
    assert_eq!(sent, got);
    assert_eq!(std::fs::read(into.join("a/b/f")).unwrap(), b"content");
    assert_eq!(
        std::fs::read_link(into.join("a/l")).unwrap(),
        Path::new("/etc/passwd")
    );
    assert!(!archive.exists(), "the Hub removed the archive");
    op.remove().unwrap();
}

/// [C120(6); third review M6] The archive is unpacked only into an empty
/// directory, and a refused archive leaves it empty, even where what was
/// unpacked made a directory the Hub cannot write.
#[test]
fn a_refused_archive_leaves_its_directory_empty() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let into = hub.path().join("into");
    std::fs::create_dir(&into).unwrap();
    std::fs::write(into.join("there"), b"").unwrap();
    let op = OpDir::make(&transfer).unwrap();
    planted(&op, &archive_of(&[entry("f", b'0', 0o644, b"x", "")]));
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("not empty"), "{err}");
    assert!(into.join("there").exists(), "nothing of the Hub's removed");
    std::fs::remove_file(into.join("there")).unwrap();
    op.remove().unwrap();
    // A directory without write permission, a file in it, then an entry
    // the Hub refuses.
    let op = OpDir::make(&transfer).unwrap();
    planted(
        &op,
        &archive_of(&[
            entry("d/", b'5', 0o500, b"", ""),
            entry("d/f", b'0', 0o400, b"x", ""),
            entry("p", b'6', 0o644, b"", ""),
        ]),
    );
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(
        matches!(&err, TransferError::Refused(r) if r.entry == "p"),
        "{err}"
    );
    assert_eq!(std::fs::read_dir(&into).unwrap().count(), 0, "{err}");
    op.remove().unwrap();
}

/// One ustar header of the archive's subset, and its content.
fn entry(name: &str, kind: u8, mode: u32, content: &[u8], link: &str) -> Vec<u8> {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |field: &mut [u8], value: u64| {
        let digits = format!("{value:0width$o}", width = field.len() - 1);
        field[..digits.len()].copy_from_slice(digits.as_bytes());
    };
    octal(&mut h[100..108], u64::from(mode));
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], content.len() as u64);
    octal(&mut h[136..148], 0);
    h[156] = kind;
    h[157..157 + link.len()].copy_from_slice(link.as_bytes());
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
    let digits = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(digits.as_bytes());
    let mut out = h.to_vec();
    out.extend_from_slice(content);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

fn archive_of(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut out = entries.concat();
    out.extend_from_slice(&[0u8; 1024]);
    out
}

/// Writes `bytes` as the archive maintenance would have written.
fn planted(op: &OpDir, bytes: &[u8]) {
    std::fs::write(op.host_path().join(ARCHIVE), bytes).unwrap();
}

#[test]
fn the_hubs_side_refuses_a_hostile_archive_naming_the_entry() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let outside = hub.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), b"kept").unwrap();
    let cases: Vec<(&str, Vec<u8>, &str, &str)> = vec![
        (
            "a link leading out, then an entry beneath it",
            archive_of(&[
                entry("out", b'2', 0o777, b"", outside.to_str().unwrap()),
                entry("out/kept", b'0', 0o644, b"replaced", ""),
            ]),
            "out/kept",
            "beneath a link",
        ),
        (
            "a fifo",
            archive_of(&[entry("p", b'6', 0o644, b"", "")]),
            "p",
            "pipe",
        ),
        (
            "a hard link",
            archive_of(&[
                entry("f", b'0', 0o644, b"x", ""),
                entry("h", b'1', 0o644, b"", "f"),
            ]),
            "h",
            "hard link",
        ),
        (
            "a device",
            archive_of(&[entry("dev", b'3', 0o644, b"", "")]),
            "dev",
            "device",
        ),
        (
            "a set-user-id file",
            archive_of(&[entry("su", b'0', 0o4755, b"x", "")]),
            "su",
            "set-user-id",
        ),
        (
            "a name leading out",
            archive_of(&[entry("../escape", b'0', 0o644, b"x", "")]),
            "../escape",
            "`..`",
        ),
    ];
    for (what, bytes, named, reason) in cases {
        let op = OpDir::make(&transfer).unwrap();
        planted(&op, &bytes);
        let into = hub.path().join("into");
        std::fs::create_dir(&into).unwrap();
        let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
        match &err {
            TransferError::Refused(r) => {
                assert_eq!(r.entry, named, "{what}: {err}");
                assert!(r.reason.contains(reason), "{what}: {err}");
            }
            other => panic!("{what}: {other}"),
        }
        assert_eq!(std::fs::read_dir(&into).unwrap().count(), 0, "{what}");
        assert!(!op.host_path().join(ARCHIVE).exists(), "{what}");
        op.remove().unwrap();
        std::fs::remove_dir(&into).unwrap();
        assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"kept");
        assert!(!hub.path().join("escape").exists());
    }
}

#[test]
fn the_archive_itself_must_be_one_regular_file_of_bounded_size() {
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let into = hub.path().join("into");
    std::fs::create_dir(&into).unwrap();
    let good = archive_of(&[entry("f", b'0', 0o644, b"x", "")]);
    let secret = hub.path().join("secret.tar");
    std::fs::write(&secret, &good).unwrap();
    // A link to a file elsewhere.
    let op = OpDir::make(&transfer).unwrap();
    std::os::unix::fs::symlink(&secret, op.host_path().join(ARCHIVE)).unwrap();
    assert!(transfer::to_hub(&op, &into, LIMITS).is_err());
    assert!(secret.exists(), "only the name in the directory is removed");
    op.remove().unwrap();
    // A second name of a file.
    let op = OpDir::make(&transfer).unwrap();
    std::fs::hard_link(&secret, op.host_path().join(ARCHIVE)).unwrap();
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("names"), "{err}");
    op.remove().unwrap();
    // A fifo: refused at once, without blocking.
    let op = OpDir::make(&transfer).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        op.host_path().join(ARCHIVE),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o644),
        0,
    )
    .unwrap();
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
    op.remove().unwrap();
    // Larger than its limits allow.
    let op = OpDir::make(&transfer).unwrap();
    planted(
        &op,
        &vec![0u8; (transfer::archive_bound(LIMITS) + 1) as usize],
    );
    let err = transfer::to_hub(&op, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("more than"), "{err}");
    op.remove().unwrap();
    // Of another owner than the runtime user.
    let op = OpDir::make(&transfer).unwrap();
    planted(&op, &good);
    let other = Transfer::open(&layout.trees, me() + 1).unwrap();
    let op_other = OpDir::make(&other).unwrap();
    planted(&op_other, &good);
    let err = transfer::to_hub(&op_other, &into, LIMITS).unwrap_err();
    assert!(err.to_string().contains("not to the runtime user"), "{err}");
    // And the good one is read.
    transfer::to_hub(&op, &into, LIMITS).unwrap();
    assert_eq!(std::fs::read(into.join("f")).unwrap(), b"x");
}

// ---------------------------------------------------------------------
// The exit record as claims

#[test]
fn a_record_is_a_claim_and_anything_refused_is_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let fd = rustix::fs::open(
        dir.path(),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    use std::os::fd::AsFd;
    assert_eq!(claims(fd.as_fd(), "exit", me()), None);
    std::fs::write(
        dir.path().join("exit"),
        "status=3\nsignal=9\noom_kills=2\ndeadline=true\n",
    )
    .unwrap();
    let read = claims(fd.as_fd(), "exit", me()).unwrap();
    assert_eq!(read.status, Some(3));
    // Of another owner: no record.
    assert_eq!(claims(fd.as_fd(), "exit", me() + 1), None);
    // A link: no record.
    std::os::unix::fs::symlink(dir.path().join("exit"), dir.path().join("link")).unwrap();
    assert_eq!(claims(fd.as_fd(), "link", me()), None);
    // [C120(6); third review M7] A record with a second name is no claim:
    // that name may be another space's, and the record its words.
    std::fs::hard_link(dir.path().join("exit"), dir.path().join("second")).unwrap();
    assert_eq!(claims(fd.as_fd(), "exit", me()), None);
    assert_eq!(claims(fd.as_fd(), "second", me()), None);
    std::fs::remove_file(dir.path().join("second")).unwrap();
    assert_eq!(claims(fd.as_fd(), "exit", me()), Some(read));
    // The status and the kill for memory are always Podman's; a deadline
    // only where the Hub's clock agrees; the rest is kept apart, as
    // claims.
    let ended = describe_end(Some(137), Some(false), Some(read), false);
    assert_eq!(
        ended,
        Ended {
            status: Some(137),
            oom_killed: Some(false),
            deadline: false,
            claims: Some(read),
        }
    );
    assert_eq!(ended.claims.unwrap().oom_kills, 2, "a claim, not a fact");
    assert!(describe_end(Some(137), None, Some(read), true).deadline);
    assert_eq!(
        describe_end(None, None, None, true),
        Ended {
            status: None,
            oom_killed: None,
            deadline: false,
            claims: None,
        }
    );
}

// ---------------------------------------------------------------------
// The check of the set-up's trees (C106)

#[test]
fn the_trees_are_checked_against_the_set_ups_modes() {
    let root = tempfile::tempdir().unwrap();
    let trees = Trees::at(&root.path().join("d"), &root.path().join("r"));
    let socket_dir = root.path().join("s");
    let (uid, gid) = (me(), rustix::process::getegid().as_raw());
    let ids = Ids {
        hub: (uid, gid),
        runtime: (uid, gid),
    };
    let modes: BTreeMap<PathBuf, u32> = [
        (socket_dir.clone(), 0o750),
        (root.path().join("d"), 0o711),
        (trees.data.clone(), 0o700),
        (trees.transfer.clone(), 0o3730),
        (trees.logs.clone(), 0o710),
        (root.path().join("r"), 0o710),
        (trees.run_i.clone(), 0o710),
        (trees.run_h.clone(), 0o710),
        (trees.run_b.clone(), 0o710),
    ]
    .into_iter()
    .collect();
    for (path, mode) in &modes {
        std::fs::create_dir_all(path).unwrap();
        std::fs::set_permissions(path, PermissionsExt::from_mode(*mode)).unwrap();
    }
    let found = trees::check_paths(&trees, &socket_dir, &ids);
    // The data root is root's: only the test that runs as root has it so.
    let data_root = root.path().join("d");
    if uid == 0 && gid == 0 {
        assert!(found.is_empty(), "{found:?}");
    } else {
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, data_root);
        assert!(found[0].reason.contains("belongs to"), "{}", found[0]);
    }
    let others = |found: Vec<trees::TreeRefusal>| {
        found
            .into_iter()
            .filter(|r| r.path != data_root)
            .collect::<Vec<_>>()
    };
    // Another mode, special bits included.
    std::fs::set_permissions(&trees.transfer, PermissionsExt::from_mode(0o2730)).unwrap();
    let found = others(trees::check_paths(&trees, &socket_dir, &ids));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].path, trees.transfer);
    assert!(found[0].reason.contains("2730, not 3730"), "{}", found[0]);
    std::fs::set_permissions(&trees.transfer, PermissionsExt::from_mode(0o3730)).unwrap();
    // A link in a directory's place.
    let moved = root.path().join("logs-elsewhere");
    std::fs::rename(&trees.logs, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &trees.logs).unwrap();
    let found = others(trees::check_paths(&trees, &socket_dir, &ids));
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].reason.contains("not a directory"), "{}", found[0]);
    // Another owner.
    let ids_other = Ids {
        hub: (uid + 1, gid),
        runtime: (uid, gid),
    };
    std::fs::remove_file(&trees.logs).unwrap();
    std::fs::rename(&moved, &trees.logs).unwrap();
    let found = others(trees::check_paths(&trees, &socket_dir, &ids_other));
    // transfer, logs, the run root and its three are the Hub's.
    assert_eq!(found.len(), 6, "{found:?}");
    // Parents: each one that is not root's, or that its group or others
    // may change, is refused; the others pass.
    let parents = trees::check_parents(&trees, &socket_dir);
    let open = |path: &Path| {
        let meta = std::fs::symlink_metadata(path).unwrap();
        meta.uid() != 0 || meta.mode() & 0o022 != 0
    };
    let below = root.path().join("d");
    let expected: Vec<&Path> = below.ancestors().skip(1).filter(|p| open(p)).collect();
    let refused: Vec<&Path> = parents.iter().map(|r| r.path.as_path()).collect();
    assert_eq!(refused, expected, "{parents:?}");
    // `/` and the system's own parents of the default trees pass where
    // they are root's.
    let default = Trees::default();
    let system = trees::check_parents(&default, Path::new("/run/openseat-podman"));
    for refusal in &system {
        assert!(
            refusal.reason.contains("cannot be looked at")
                || std::fs::symlink_metadata(&refusal.path).unwrap().uid() != 0
                || std::fs::symlink_metadata(&refusal.path).unwrap().mode() & 0o022 != 0,
            "{refusal}"
        );
    }
}

#[test]
fn categories_are_mounted_by_maintenance_only() {
    let plan_for = |role| {
        let mut labels = BTreeMap::new();
        labels.insert("openseat.hub".to_owned(), HUB.to_owned());
        spec::ContainerPlan {
            role,
            name: "openseat-x".into(),
            image_id: IMAGE.into(),
            user: if role == spec::Role::Maint {
                (0, 0)
            } else {
                (10001, 10001)
            },
            work_dir: PathBuf::from("/"),
            image_env: ImageEnv {
                path: "/bin".into(),
                lang: None,
            },
            mounts: vec![spec::Mount {
                source: PathBuf::from(data("spaces")),
                target: PathBuf::from(data("spaces")),
                writable: true,
            }],
            tmp_bytes: 1 << 20,
            limits: spec::Limits {
                memory_bytes: 1 << 20,
                cpu_quota: 100_000,
                pids: 4,
            },
            network: spec::Net::None,
            labels,
            shim_args: vec![role.shim_mode().into()],
            stop_timeout: Duration::from_secs(1),
            capabilities: if role == spec::Role::Maint {
                MAINT_CAPABILITIES.to_vec()
            } else {
                Vec::new()
            },
        }
    };
    assert_eq!(spec::check(&plan_for(spec::Role::Maint)), Ok(()));
    for role in spec::Role::ALL
        .into_iter()
        .filter(|r| *r != spec::Role::Maint)
    {
        let err = spec::check(&plan_for(role)).unwrap_err();
        assert_eq!(err.field, "mounts");
        assert!(err.reason.contains("category"), "{err}");
    }
    for category in [Category::Data].into_iter().chain(Category::UNDER_DATA) {
        assert_eq!(spec::category_of(&category.path()), Some(category));
        assert_eq!(spec::place_of(&category.path()), None);
    }
    assert_eq!(spec::category_of(DATA_ROOT), None);
    assert_eq!(spec::category_of(&data("other")), None);
    assert_eq!(spec::category_of(&data("spaces/s")), None);
    // A category and an entry of it are one inside the other.
    let mut nested = plan_for(spec::Role::Maint);
    nested.mounts.push(spec::Mount {
        source: PathBuf::from(data("spaces/s")),
        target: PathBuf::from(data("spaces/s")),
        writable: true,
    });
    let err = spec::check(&nested).unwrap_err();
    assert_eq!(err.field, "mounts");
    assert!(err.reason.contains("one inside the other"), "{err}");
    // Only maintenance has the roots masked.
    assert!(spec::masks_roots(spec::Role::Maint));
    for role in spec::Role::ALL {
        if role != spec::Role::Maint {
            assert!(!spec::masks_roots(role));
        }
    }
}
