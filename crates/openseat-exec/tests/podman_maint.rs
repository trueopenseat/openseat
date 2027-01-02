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
use openseat_exec::podman::kind::volumes::{self, Missing};
use openseat_exec::podman::maint::{
    self, Ended, MAX_LEFT_OVER, Maint, MaintError, MaintImage, MaintLimits, MaintOp, OP_LABEL,
    Runtime, Tree, claims, describe_end,
};
use openseat_exec::podman::spec::{
    self, Category, DATA_ROOT, ImageEnv, MAINT_CAPABILITIES, RUN_ROOT, SHIM_PATH,
};
use openseat_exec::podman::transfer::{
    self, ARCHIVE, OP_MODE, OP_PREFIX, OpDir, Transfer, TransferError,
};
use openseat_exec::podman::trees::{self, Ids};
use openseat_shim::Limits;
use openseat_types::id::{SpaceId, VolumeId};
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
    /// `create`'s answer is lost and the container is not made (yet).
    create_lost_unmade: bool,
    /// A status `init` answers with instead of initialising.
    init_refused: Option<u16>,
    /// A status `start` answers with instead of starting.
    start_refused: Option<u16>,
    /// What `inspect` says once `wait` answered (`State.OOMKilled`); `None`:
    /// it answers 500 then.
    oom_killed: Option<bool>,
    /// `wait` never answers in time.
    wait_hangs: bool,
    /// `wait` answers only after this long.
    wait_delay: Option<Duration>,
    /// Containers `list` answers besides those the fake made and that are
    /// not deleted.
    listed: Vec<Value>,
    /// What changes the inspect answer from what Podman is assumed to
    /// report for the body (`support/assumed_inspect.rs`).
    inspect_change: Option<fn(&mut Value)>,
    /// When the create body mounts an operation directory, [`Writers`]
    /// that keep adding files in it, as the runtime user could, with a
    /// head start before `create` answers (stopped by
    /// [`Fake::stop_writers`], by the fake's end, or after
    /// [`WRITE_TIME`]): (the transfer directory's host path).
    fill_op_dir: Option<PathBuf>,
    /// `create` makes the container and then answers only after 30 s.
    create_hangs: bool,
    /// `delete` of a container of [`Script::listed`] fails.
    listed_undeletable: bool,
    /// `delete` of a container of [`Script::listed`] answers only after
    /// this long.
    listed_slow_delete: Option<Duration>,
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
            create_lost_unmade: false,
            init_refused: None,
            start_refused: None,
            oom_killed: Some(false),
            wait_hangs: false,
            wait_delay: None,
            listed: Vec::new(),
            inspect_change: None,
            fill_op_dir: None,
            create_hangs: false,
            listed_undeletable: false,
            listed_slow_delete: None,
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
    /// The containers whose `wait` answered.
    ended: std::collections::BTreeSet<String>,
    /// The containers not deleted, as `list` gives them, by id.
    alive: BTreeMap<String, Value>,
    /// The operation directories a `maint clear` emptied, each with its
    /// mode when the container was made.
    cleared: Vec<(String, u32)>,
    /// Why the writers of [`Script::fill_op_dir`] did not get their head
    /// start, if they did not.
    writers_failed: Option<String>,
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

/// How long a test of this program may run at most: past it, the program
/// stops with a message (see [`hard_limit`]).
const TEST_LIMIT: Duration = Duration::from_secs(300);

/// The hard limit of the test on this thread: unless what this returns is
/// dropped (the test ended, or failed) within [`TEST_LIMIT`], the program
/// says which test did not end and exits with a failure. A test that is
/// stuck, even with every thread of its runtime blocked, so fails with a
/// message and never hangs the job.
fn hard_limit() -> std::sync::mpsc::Sender<()> {
    use std::io::Write as _;
    let name = std::thread::current().name().unwrap_or("a test").to_owned();
    let (ended, watch) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = watch.recv_timeout(TEST_LIMIT) {
            // Straight to the standard error: what a test prints is
            // captured, and lost when the program exits.
            let _ = writeln!(
                std::io::stderr(),
                "\nthe test `{name}` did not end within its hard limit of {TEST_LIMIT:?}; the \
                 test program stops"
            );
            std::process::exit(101);
        }
    });
    ended
}

/// How long writers add files at most, whatever else happens: what they
/// write stays bounded even when a test fails before it stops them.
const WRITE_TIME: Duration = Duration::from_secs(120);

/// The head start of the writers of a crossing ([`Script::fill_op_dir`]),
/// made inside the crossing's create and its limit; the directories the
/// fake plants there make the Hub give up by its count, so this many is
/// enough. And the most files they make together: few enough that the
/// fake's `maint clear` empties them within the client's create limit on a
/// slow runner. Bounded by count, so that what the test leaves for
/// maintenance does not grow with the runner's speed.
const CROSSING_HEAD_START: u64 = 2_000;
const WRITE_MAX: u64 = 10 * CROSSING_HEAD_START;

/// How many files the writers make before the Hub begins, so that the
/// directory is already full, and how long that may take at most: less
/// than the client's create limit (`api::CREATE_TIMEOUT`, 30 s), which
/// the head start runs inside, so that a slow file system fails with the
/// head start's own message, not with a lost create (A2 of the review of
/// 4.3-M).
const HEAD_START: u64 = 20_000;
const HEAD_START_TIME: Duration = Duration::from_secs(20);
const _: () = assert!(HEAD_START_TIME.as_secs() < api::CREATE_TIMEOUT.as_secs());

/// Four threads that keep adding files to a directory through descriptors
/// of it, as the runtime user could, until `stop`, for at most
/// [`WRITE_TIME`] and `max` files. A writer whose create fails stops and says why.
struct Writers {
    written: Arc<AtomicU64>,
    failed: Arc<Mutex<Option<String>>>,
    started: Instant,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Writers {
    fn start(dir: &Path, stop: &Arc<AtomicBool>, max: u64) -> Writers {
        let written = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(Mutex::new(None));
        let started = Instant::now();
        let mut threads = Vec::new();
        // Through a descriptor of the directory itself, as a writer that
        // opened it before the Hub closed it would; four of them, so the
        // directory is never found empty.
        for writer in 0..4 {
            let fd = rustix::fs::open(
                dir,
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
                rustix::fs::Mode::empty(),
            )
            .unwrap();
            let (stop, written, failed) = (stop.clone(), written.clone(), failed.clone());
            threads.push(std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed)
                    && started.elapsed() < WRITE_TIME
                    && written.load(Ordering::Relaxed) < max
                {
                    n += 1;
                    let name = format!("w{writer}-{n}");
                    match rustix::fs::openat(
                        &fd,
                        name.as_str(),
                        rustix::fs::OFlags::CREATE | rustix::fs::OFlags::WRONLY,
                        rustix::fs::Mode::from_bits_truncate(0o644),
                    ) {
                        Ok(_) => {
                            written.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            failed
                                .lock()
                                .unwrap()
                                .get_or_insert_with(|| format!("cannot make `{name}`: {e}"));
                            return;
                        }
                    }
                }
            }));
        }
        Writers {
            written,
            failed,
            started,
            threads,
        }
    }

    /// The head start: `None` while it runs; then whether the writers made
    /// `need` files, or why they did not within [`HEAD_START_TIME`].
    fn head_start(&self, need: u64) -> Option<Result<(), String>> {
        let written = self.written.load(Ordering::Relaxed);
        if written >= need {
            return Some(Ok(()));
        }
        if let Some(why) = self.failed.lock().unwrap().clone() {
            return Some(Err(format!(
                "a writer stopped after {written} files of the head start: {why}"
            )));
        }
        if self.started.elapsed() >= HEAD_START_TIME {
            return Some(Err(format!(
                "the writers made {written} files of the head start of {need} within \
                 {HEAD_START_TIME:?}"
            )));
        }
        None
    }

    /// Waits for the writers to end (they must have been stopped).
    fn join(self) {
        for thread in self.threads {
            thread.join().unwrap();
        }
    }
}

/// Sets its flag when dropped: writers stop also when a test fails.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Starts [`Writers`] in the operation directory a create body mounts,
/// and waits for their head start without blocking the runtime's thread.
/// A head start that fails stops them and is said by
/// [`Fake::writers_failed`].
async fn start_writer(body: &Value, transfer: &Path, stop: &Arc<AtomicBool>) -> Option<String> {
    // Stopped for good: a later container (maintenance's `clear`) gets
    // none, and does not wait for a head start that never comes.
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    let op = mounted_op_dir(body)?;
    let writers = Writers::start(&transfer.join(op), stop, WRITE_MAX);
    loop {
        match writers.head_start(CROSSING_HEAD_START) {
            None => tokio::time::sleep(Duration::from_millis(5)).await,
            Some(Ok(())) => return None,
            Some(Err(why)) => {
                stop.store(true, Ordering::Relaxed);
                return Some(why);
            }
        }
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
///
/// The fake empties it quickly, within the create's time limit even on a
/// slow file system: files are removed, and directories are moved to
/// `trash` (the fake's own, removed with it), not removed one by one.
fn act_on_op_dir(
    body: &Value,
    transfer: &Path,
    plant: usize,
    trash: &Path,
) -> Option<(String, u32)> {
    let op = mounted_op_dir(body)?;
    let host = transfer.join(&op);
    match body["command"][1].as_str() {
        Some("clear") => {
            let mode = std::fs::metadata(&host).unwrap().mode() & 0o7777;
            std::fs::create_dir_all(trash).unwrap();
            for (n, entry) in std::fs::read_dir(&host).unwrap().enumerate() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    std::fs::rename(entry.path(), trash.join(format!("{op}-{n}"))).unwrap();
                } else {
                    std::fs::remove_file(entry.path()).unwrap();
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
        let trash = dir.join("trash");
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let trash = trash.clone();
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
                        } else if script.create_lost_unmade {
                            return;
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
                            // What the runtime does first, then the writers:
                            // planted directories are made without their
                            // contention, within the create's time.
                            if let Some(transfer) = script.transfer.clone() {
                                // On a thread for blocking work: the
                                // runtime's thread, the test's, stays free.
                                let (plant, trash) = (script.plant_dirs, trash.clone());
                                let body = body.clone();
                                let cleared = tokio::task::spawn_blocking(move || {
                                    act_on_op_dir(&body, &transfer, plant, &trash)
                                })
                                .await
                                .expect("the fake's work on the operation directory");
                                world.lock().unwrap().cleared.extend(cleared);
                            }
                            if let Some(transfer) = &script.fill_op_dir
                                && let Some(why) = start_writer(&body, transfer, &stopping).await
                            {
                                world.lock().unwrap().writers_failed.get_or_insert(why);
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
                        // What the fake made first, then the others.
                        let mut listed: Vec<Value> =
                            world.lock().unwrap().alive.values().cloned().collect();
                        listed.extend(script.listed.iter().cloned());
                        (200, serde_json::to_vec(&listed).unwrap())
                    } else if path.ends_with("/json") && request.method == "GET" {
                        let id = id_of(&path);
                        let (body, ended) = {
                            let world = world.lock().unwrap();
                            // Deleted: Podman knows it no more.
                            let body = world.alive.get(&id).and(world.bodies.get(&id)).cloned();
                            (body, world.ended.contains(&id))
                        };
                        match body {
                            Some(_) if ended && script.oom_killed.is_none() => {
                                (500, br#"{"message":"no state from the fake"}"#.to_vec())
                            }
                            Some(body) => {
                                let mut answer =
                                    assumed_inspect::assumed_inspect(&inspected, &body, &id);
                                if ended {
                                    answer["State"]["OOMKilled"] = json!(script.oom_killed);
                                }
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
                        if let Some(delay) = script.wait_delay {
                            tokio::time::sleep(delay).await;
                        }
                        let n = {
                            let mut world = world.lock().unwrap();
                            world.ended.insert(id_of(&path));
                            world.made
                        };
                        let code = script
                            .codes
                            .get(n.saturating_sub(1))
                            .or(script.codes.last())
                            .copied()
                            .unwrap_or(0);
                        (200, code.to_string().into_bytes())
                    } else if request.method == "DELETE" {
                        let of_listed = script
                            .listed
                            .iter()
                            .any(|c| c["Id"] == id_of(&path).as_str());
                        if of_listed && let Some(delay) = script.listed_slow_delete {
                            tokio::time::sleep(delay).await;
                        }
                        let listed = script.listed_undeletable && of_listed;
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

    /// Why the writers [`Script::fill_op_dir`] started did not get their
    /// head start, if they did not.
    fn writers_failed(&self) -> Option<String> {
        self.world.lock().unwrap().writers_failed.clone()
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
    // The runtime directory the tests of `remove_space` name: there (the
    // Hub looks before it makes a container for it).
    std::fs::create_dir(trees.run_i.join("i1")).unwrap();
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
        layout.trees.run_i.clone(),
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

/// `owns` of `path` as `uid`'s (its group the same), with each child and
/// its owner: owner, group and type, never a mode (C127(3)).
fn owns(path: &str, uid: &str, children: &[(&str, &str)]) -> Vec<String> {
    let mut words: Vec<String> = ["maint", "owns", path, uid, uid]
        .iter()
        .map(|w| (*w).to_owned())
        .collect();
    for (child, uid) in children {
        words.extend([(*child).to_owned(), (*uid).to_owned(), (*uid).to_owned()]);
    }
    words
}

fn strs(words: &[String]) -> Vec<&str> {
    words.iter().map(String::as_str).collect()
}

#[tokio::test]
async fn prepare_categories_mounts_data_and_makes_the_four() {
    let _limit = hard_limit();
    // Each category: nothing there (3), then made (0).
    let fake = Fake::start(Script {
        codes: vec![3, 0, 3, 0, 3, 0, 3, 0],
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
    let _limit = hard_limit();
    let fake = Fake::start(Script {
        codes: vec![3, 0],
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
    let _limit = hard_limit();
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
    // [C127(3)] The space's own, with another mode (5): a workload's
    // `chmod`. `mkdir` takes it and sets the mode back (0).
    let fake = Fake::start(Script {
        codes: vec![5, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    trees::prepare_space(&m, space(), 10001).await.unwrap();
    let path = data(&format!("spaces/{}", space()));
    assert_eq!(fake.creates()[1]["command"], json!(mkdir(&path, "10001")));
    // Something else there (4: not a directory, a link, another owner or
    // group): never taken, its own error, and no `mkdir` is sent.
    let fake = Fake::start(Script {
        codes: vec![4],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::prepare_space(&m, space(), 10001).await.unwrap_err();
    assert!(
        matches!(&err, MaintError::NotOwned { tree, uid: 10001 } if tree == Path::new(&path)),
        "{err}"
    );
    assert_eq!(fake.creates().len(), 1);
    // Made in between by something else: `mkdir` answers 4, the same.
    let fake = Fake::start(Script {
        codes: vec![3, 4],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::prepare_space(&m, space(), 10001).await.unwrap_err();
    assert!(matches!(err, MaintError::NotOwned { .. }), "{err}");
    // [C127(3); review P8] A check that failed (1) is a failure, never
    // "something else": nothing is made.
    let fake = Fake::start(Script {
        codes: vec![1],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::prepare_space(&m, space(), 10001).await.unwrap_err();
    assert!(
        matches!(
            err,
            MaintError::Failed {
                op: "check-dir",
                status: 1,
                ..
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("shim maint check-dir"), "{err}");
    assert_eq!(fake.creates().len(), 1);
    // A `mkdir` that failed (1) is a failure naming `mkdir`.
    let fake = Fake::start(Script {
        codes: vec![3, 1],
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
    let _limit = hard_limit();
    let fake = Fake::start(Script {
        codes: vec![3, 0, 3, 0, 3, 0, 3, 0, 0],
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
    let _limit = hard_limit();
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
    // [C127(2)] The data directory checked first, as the space's; the
    // bundles checked as the runtime user's and removed; the data
    // directory removed last. Each check is of owner, group and type only.
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 4);
    let name = space().to_string();
    let spaces = data(&format!("spaces/{name}"));
    let bundles = data(&format!("bundles/{name}"));
    assert_maint_body(
        &bodies[0],
        &[bind(&data("spaces"), false)],
        &strs(&owns(&spaces, "10001", &[])),
    );
    assert_maint_body(
        &bodies[1],
        &[bind(&data("bundles"), false)],
        &strs(&owns(&bundles, "0", &[])),
    );
    assert_maint_body(
        &bodies[2],
        &[bind(&data("bundles"), true)],
        &["maint", "remove", &data("bundles"), &name],
    );
    assert_maint_body(
        &bodies[3],
        &[bind(&data("spaces"), true)],
        &["maint", "remove", &data("spaces"), &name],
    );
}

/// [C120(4); third review M4] The space's runs and runtime directories are
/// removed with it; a run that is left keeps the id (no `Ok`), and every
/// other tree is still tried.
#[tokio::test]
async fn remove_space_removes_its_runs_and_a_left_run_keeps_the_id() {
    let _limit = hard_limit();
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
    // [C127(7)] The data directory's check, each run's trees checked in
    // one container and the run removed, the runtime directory, the
    // bundles' check and removal, the data directory's removal.
    assert_eq!(bodies.len(), 1 + 2 * 2 + 1 + 2 + 1);
    for (two, run) in bodies[1..5].chunks(2).zip(&runs) {
        let at = data(&format!("runs/{run}"));
        assert_maint_body(
            &two[0],
            &[bind(&data("runs"), false)],
            &strs(&owns(&at, "0", &[("work", "10001"), ("output", "10001")])),
        );
        assert_maint_body(
            &two[1],
            &[bind(&data("runs"), true)],
            &["maint", "remove", &data("runs"), run],
        );
    }
    // [C127(2)] Emptied only when every entry is the space's id.
    let dir = format!("{RUN_ROOT}/i/i1");
    assert_maint_body(
        &bodies[5],
        &[bind(&dir, true)],
        &["maint", "clear", &dir, "10001"],
    );
    // The first run's removal fails: not `Ok`, so the caller keeps the
    // space's container id (C104); the rest was still removed, but the
    // data directory, which stays after a failure (C130(1)).
    let fake = Fake::start(Script {
        codes: vec![0, 0, 1, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &runs, &dirs, LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Failed { op: "remove", status: 1, tree, .. } if tree == Path::new(&data("runs"))),
        "{err}"
    );
    assert_eq!(fake.creates().len(), 8, "every other tree was still tried");
    assert!(
        fake.creates()
            .iter()
            .all(|b| b["command"][1] != "remove" || b["command"][2] != json!(data("spaces"))),
        "the data directory stays"
    );
}

#[tokio::test]
async fn remove_space_fails_while_a_tree_is_left() {
    let _limit = hard_limit();
    // The bundles' removal is refused: not `Ok`, so the caller keeps the
    // space's container id (C104).
    let fake = Fake::start(Script {
        codes: vec![0, 0, 1, 0],
        ..Script::default()
    });
    let layout = layout();
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Failed { op: "remove", status: 1, tree, .. } if tree == Path::new(&data("bundles"))),
        "{err}"
    );
}

/// [C122(7), C127(2); reviews N7, P2] A space's tree is removed only when
/// it is the space's. The data directory is the proof and is checked
/// first: another id's (or a check that failed) ends the call before
/// anything is removed or even looked at; not there lets it go on. A run or
/// a runtime directory with another id's entry is refused and left; one not
/// there is covered; a name that is not one refuses the whole before
/// anything runs. Mutation caught: `remove_space` going on after the data
/// directory's `NotOwned` (the first case then sees the bundles removed),
/// removing a tree without its check first, or taking status 1 as "not
/// there".
#[tokio::test]
async fn remove_space_removes_only_what_is_the_spaces() {
    let _limit = hard_limit();
    let layout = layout();
    let words = |fake: &Fake| -> Vec<(String, String)> {
        fake.creates()
            .iter()
            .map(|b| {
                let word = b["command"][1].as_str().unwrap().to_owned();
                // `owns <path> …`, `clear <tree> <uid>`, `remove <category> <name>`.
                let at = if word == "remove" { 3 } else { 2 };
                (word, b["command"][at].as_str().unwrap().to_owned())
            })
            .collect()
    };
    let name = space().to_string();
    let spaces = data(&format!("spaces/{name}"));
    // `data/spaces/<space>` is there, but not the space's (4): refused,
    // and nothing else of the space is looked at or removed.
    let fake = Fake::start(Script {
        codes: vec![4, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(
        &m,
        space(),
        10001,
        &["r1".to_owned()],
        &["i1".to_owned()],
        LIMIT,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, MaintError::NotOwned { tree, uid: 10001 } if tree == Path::new(&spaces)),
        "{err}"
    );
    assert!(
        err.to_string().contains("neither removed nor taken"),
        "{err}"
    );
    assert_eq!(words(&fake), [("owns".to_owned(), spaces.clone())]);
    // [review P8] The check itself failed (1): a failure, not "another
    // id's", and nothing is removed either.
    let fake = Fake::start(Script {
        codes: vec![1, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            MaintError::Failed {
                op: "owns",
                status: 1,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(fake.creates().len(), 1);
    // A run whose `output` is another id's (4 for the run's one check):
    // nothing of that run is removed; the bundles still are, and the data
    // directory stays (C130(1)).
    let fake = Fake::start(Script {
        codes: vec![0, 4, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &["r1".to_owned()], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::NotOwned { tree, .. } if tree == Path::new(&data("runs/r1"))),
        "{err}"
    );
    let removed: Vec<_> = words(&fake)
        .into_iter()
        .filter(|(word, _)| word == "remove")
        .map(|(_, name)| name)
        .collect();
    assert_eq!(removed, std::slice::from_ref(&name));
    assert_eq!(
        fake.creates().last().unwrap()["command"][2],
        json!(data("bundles"))
    );
    // A runtime directory with an entry of another id (4): refused and
    // left; the bundles still go, the data directory stays.
    let fake = Fake::start(Script {
        codes: vec![0, 4, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &[], &["i1".to_owned()], LIMIT)
        .await
        .unwrap_err();
    let dir = format!("{RUN_ROOT}/i/i1");
    assert!(
        matches!(&err, MaintError::NotOwned { tree, uid: 10001 } if tree == Path::new(&dir)),
        "{err}"
    );
    assert_eq!(
        words(&fake)[1..],
        [
            ("clear".to_owned(), dir.clone()),
            ("owns".to_owned(), data(&format!("bundles/{name}"))),
            ("remove".to_owned(), name.clone()),
        ]
    );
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
    assert!(words(&fake).iter().all(|(word, _)| word == "owns"));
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

/// [C127(7); review P11] `remove_space`'s limit is the whole call's: a
/// container that does not end in time uses it up, and what is left is not
/// tried; the call says so. Mutation caught: each container waiting the
/// whole `limit` (the call then takes several times it, and ends with the
/// container's own timeout).
#[tokio::test]
async fn remove_space_ends_within_its_limit() {
    let _limit = hard_limit();
    let layout = layout();
    let fake = Fake::start(Script {
        wait_hangs: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let limit = Duration::from_secs(2);
    let began = Instant::now();
    let runs: Vec<String> = (0..5).map(|n| format!("r{n}")).collect();
    let err = trees::remove_space(&m, space(), 10001, &runs, &[], limit)
        .await
        .unwrap_err();
    // The first check's wait uses up the whole limit; nothing more is
    // made, and the call ends soon after its limit (the delete of the
    // container that timed out included).
    assert!(began.elapsed() < limit + LIMIT, "{:?}", began.elapsed());
    assert!(matches!(err, MaintError::TimedOut { .. }), "{err}");
    assert_eq!(fake.creates().len(), 1);
    // [C130(1); review M4] Each container answers in 1.5 s: the data
    // directory's check ends in time, the next container gets only what is
    // left of the 2 s and does not end in it, and nothing more is made.
    let fake = Fake::start(Script {
        wait_delay: Some(Duration::from_millis(1500)),
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let began = Instant::now();
    let err = trees::remove_space(&m, space(), 10001, &runs, &[], limit)
        .await
        .unwrap_err();
    assert!(began.elapsed() < limit + LIMIT, "{:?}", began.elapsed());
    assert!(
        matches!(
            err,
            MaintError::TimedOut { .. } | MaintError::OutOfTime { .. }
        ),
        "{err}"
    );
    let made = fake.creates().len();
    assert!((2..=3).contains(&made), "{made}");
    // [review M5] Any duration is a limit, the longest included.
    let fake = Fake::start(Script::default());
    let m = maint(&fake, &layout);
    trees::remove_space(&m, space(), 10001, &[], &[], Duration::MAX)
        .await
        .unwrap();
    // With no time left, nothing is made: out of time, to be tried again.
    let fake = Fake::start(Script::default());
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &runs, &[], Duration::ZERO)
        .await
        .unwrap_err();
    assert!(matches!(err, MaintError::OutOfTime { .. }), "{err}");
    assert!(err.to_string().contains("may be tried again"), "{err}");
    assert!(fake.creates().is_empty());
}

#[tokio::test]
async fn empty_run_dir_mounts_that_directory_alone() {
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    // The operation directory is writable: an unpacking that refuses
    // writes its typed refusal there (C142(5)).
    assert_maint_body(
        &bodies[0],
        &[bind(&tree, true), bind(&op_dir, true)],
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    // A stopped Hub left an operation directory with its archive (made
    // through that Hub's own handle: not one of this process's).
    let stopped = Transfer::open(&layout.trees, me()).unwrap();
    let left = OpDir::make(&stopped).unwrap();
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

/// [C134(4)] Two maintenance objects of one runtime user: each removes
/// only its own left containers and those whose maker is gone (another
/// start time, or no such process); another living object's are left and
/// named, and a container without a maker counts as one whose maker is
/// gone. Mutation caught: `remove_left_over` deleting every container of
/// the Hub's label (the living other's is then deleted).
#[tokio::test]
async fn two_maintenance_objects_remove_only_their_own_left_containers() {
    let _limit = hard_limit();
    let layout = layout();
    let pid = std::process::id();
    let start =
        openseat_exec::podman::lifetime::read_process(Path::new("/proc"), i64::from(pid), None)
            .unwrap()
            .start_time;
    let living = format!("{pid}-{start}-0badc0de");
    let restarted = format!("{pid}-{}-0badc0de", start + 1);
    // Above the kernel's largest pid: no such process.
    let gone = "99999999-1-0badc0de".to_owned();
    let made = |n: usize, maker: Option<&str>| {
        let mut labels = json!({"openseat.hub": HUB, "openseat.role": "maint"});
        if let Some(maker) = maker {
            labels[spec::MAKER_LABEL] = json!(maker);
        }
        json!({
            "Id": container_id(2000 + n),
            "Names": [format!("openseat-maint-{n}")],
            "Labels": labels,
            "State": "exited",
        })
    };
    let fake = Fake::start(Script {
        listed: vec![
            made(1, Some(&living)),
            made(2, Some(&restarted)),
            made(3, Some(&gone)),
            made(4, None),
        ],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    assert_ne!(m.maker(), living);
    let left = m.remove_left_over().await.unwrap();
    assert_eq!(
        left.removed,
        ["openseat-maint-2", "openseat-maint-3", "openseat-maint-4"]
    );
    assert_eq!(left.others, ["openseat-maint-1"]);
    assert!(
        !fake
            .calls()
            .iter()
            .any(|c| c.starts_with("DELETE") && c.contains(&container_id(2001)))
    );
}

/// [C134(4), F15] A space's removal by ownership checks its data directory
/// first: another id's (status 4) ends it before the runs' `remove-owned`
/// or anything else runs. Mutation caught: `remove_space_owned` without
/// the proof first (then `clear` of the runs is the first container).
#[tokio::test]
async fn remove_space_owned_proves_the_data_directory_first() {
    let _limit = hard_limit();
    let layout = layout();
    let fake = Fake::start(Script {
        codes: vec![4, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space_owned(&m, space(), 10001, &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MaintError::NotOwned { uid: 10001, .. }),
        "{err}"
    );
    let bodies = fake.creates();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["command"][1], "owns");
    // The space's own: the runs' removal by owner follows the proof.
    let fake = Fake::start(Script::default());
    let m = maint(&fake, &layout);
    trees::remove_space_owned(&m, space(), 10001, &[], LIMIT)
        .await
        .unwrap();
    let words: Vec<String> = fake
        .creates()
        .iter()
        .map(|b| b["command"][1].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(words[0], "owns");
    assert!(words[1..].iter().any(|w| w == "remove-owned"), "{words:?}");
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    // What it acts on is busy: another removal of it, and a look at it or
    // at a name inside it; nothing is made.
    let r1 = data("runs/r1");
    for busy in [
        trees::remove_run(&m, "r1", short).await,
        trees::prepare_run(&m, "r1", 10001).await.map(|_| ()),
    ] {
        let err = busy.unwrap_err();
        assert!(err.is_busy(), "{err}");
        assert!(err.to_string().contains("may still run"), "{err}");
        assert!(err.to_string().contains(&r1), "{err}");
    }
    // [C127(5); review P7] An operation that walks a tree above it waits,
    // and its answer names only its own tree, never the other container's
    // (which may be another space's).
    let err = m
        .run(
            &maint::MaintOp::Remove {
                name: "runs".into(),
            },
            &Tree::Category(Category::Data),
            None,
            short,
        )
        .await
        .unwrap_err();
    assert!(err.is_busy(), "{err}");
    assert!(err.to_string().contains(&data("runs")), "{err}");
    assert!(!err.to_string().contains("r1"), "{err}");
    match &err {
        MaintError::Busy { detail, .. } => assert!(detail.contains(&r1), "{detail}"),
        other => panic!("{other}"),
    }
    assert_eq!(fake.creates().len(), made, "nothing was made while busy");
    // Another name beside it is not busy: neither a look at it nor a
    // removal of it waits (the fake then hangs as before).
    for other in [
        trees::remove_run(&m, "r2", short).await,
        trees::empty_run_dir(&m, "i1").await,
    ] {
        let err = other.unwrap_err();
        assert!(!err.is_busy(), "{err}");
    }
    // Once housekeeping removed them, the tree is free again.
    fake.deletes_fail(false);
    trees::housekeeping(&m).await.unwrap();
    assert_eq!(m.left_over(), 0);
    let fake2 = Fake::start(Script::default());
    let m2 = maint(&fake2, &layout);
    trees::remove_run(&m2, "r1", short).await.unwrap();
}

/// [C127(5); reviews P5, P7] A container left that may still run keeps
/// busy only what it acts on: one beneath a space's name never stops the
/// categories at the Hub's start, nor another space's preparation or
/// removal. Mutation caught: `admit` taking every overlap as busy (the
/// start then fails, and the other space waits).
#[tokio::test]
async fn a_leftover_beneath_one_name_stops_no_other() {
    let _limit = hard_limit();
    let layout = layout();
    let other: SpaceId = "11111111-2222-4333-8444-555555555555".parse().unwrap();
    let mine = data(&format!("spaces/{}", space()));
    // A stopped Hub left one that may run, removing in the space's
    // directory (its command names what it acts on).
    let mut left = listed(1, "running", &[data("spaces")]);
    left["Command"] = json!(["maint", "remove", mine, "x"]);
    let fake = Fake::start(Script {
        listed: vec![left],
        listed_undeletable: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let started = trees::start(&m).await.unwrap();
    assert_eq!(started.categories, None);
    assert_eq!(m.left_over(), 1);
    // The other space's preparation and removal go on.
    trees::prepare_space(&m, other, 10002).await.unwrap();
    trees::remove_space(&m, other, 10002, &[], &[], LIMIT)
        .await
        .unwrap();
    // This space's: a look at its directory goes on (nothing beneath
    // another name waits), its removal waits.
    trees::prepare_space(&m, space(), 10001).await.unwrap();
    let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(err.is_busy(), "{err}");
    // One that may run and whose command names nothing it acts on keeps
    // the trees it mounts busy: here `data`, which stops the categories at
    // the start. The start says so and goes on; housekeeping makes them
    // once the leftover is gone.
    let mut left = listed(2, "running", &[format!("{DATA_ROOT}/data")]);
    left["Command"] = json!(["maint", "something"]);
    let fake = Fake::start(Script {
        listed: vec![left],
        ..Script::default()
    });
    fake.deletes_fail(true);
    let m = maint(&fake, &layout);
    let started = trees::start(&m).await.unwrap();
    let why = started.categories.expect("the categories were busy");
    assert!(why.contains("busy"), "{why}");
    assert!(!why.contains("something"), "{why}");
    assert!(fake.creates().is_empty());
    let done = trees::housekeeping(&m).await.unwrap();
    assert!(done.categories.is_some(), "still busy");
    // Once housekeeping can remove it, it makes the categories, once.
    fake.deletes_fail(false);
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.categories, None);
    assert_eq!(fake.creates().len(), 4);
    trees::housekeeping(&m).await.unwrap();
    assert_eq!(fake.creates().len(), 4, "made once");
}

#[tokio::test]
async fn above_the_bound_of_leftovers_nothing_is_made() {
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    // The bundle it unpacks into is busy for another crossing into it.
    let err = m
        .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
        .await
        .unwrap_err();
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
    // [review P10] Not busy: it was never started. The same removal is
    // admitted and sends its create (dropped again once it is sent).
    let mut again = Box::pin(trees::remove_run(&m, "r1", LIMIT));
    let sent = async {
        while fake.creates().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        ended = &mut again => panic!("the removal ended: {ended:?}"),
        () = sent => {}
    }
    drop(again);
    assert_eq!((m.under_way(), m.left_over()), (0, 2));
    let done = trees::housekeeping(&m).await.unwrap();
    assert_eq!(done.containers.removed.len(), 2);
    assert_eq!(m.left_over(), 0);
}

/// [C122(5); review N8] Operations under way count against the bound of
/// eight with those left: each may be left. Mutation caught: `admit`
/// counting only what is left (the ninth is then made).
#[tokio::test]
async fn operations_under_way_count_against_the_bound() {
    let _limit = hard_limit();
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
    let _limit = hard_limit();
    let layout = layout();
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    // The shim refuses (1), and meanwhile the runtime user keeps adding
    // to the operation directory through a descriptor it holds; it also
    // left more directories there than the Hub's removal enters, so that
    // the Hub gives up by its count, whatever the runner's speed.
    // Maintenance's `clear` then succeeds (0).
    let fake = Fake::start(Script {
        codes: vec![1, 0],
        fill_op_dir: Some(layout.trees.transfer.clone()),
        transfer: Some(layout.trees.transfer.clone()),
        plant_dirs: 2 * usize::try_from(transfer::REMOVE_DIRS).unwrap() + 16,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    // The crossing's own limit, which its create runs inside: long enough
    // for the fake's planting and the writers' head start on a slow file
    // system (the create of [`LIMIT`] once ran out on one).
    let limit = HEAD_START_TIME + Duration::from_secs(5);
    let started = Instant::now();
    // The crossing ends by its own bound; one that does not fails here,
    // with what it was doing, and does not hang.
    let crossing = tokio::time::timeout(
        limit + transfer::REMOVE_TIME + Duration::from_secs(60),
        m.cross_in(
            &from,
            &Tree::Bundle(space(), "b1".into()),
            (0, 0),
            LIMITS,
            limit,
        ),
    )
    .await;
    // The writers stop at once: what follows does not race them.
    fake.stop_writers();
    assert_eq!(fake.writers_failed(), None, "the writers' head start");
    let err = crossing
        .expect("the crossing did not end by its bound")
        .unwrap_err();
    // The create within its limit, then the removal within its bound.
    assert!(
        started.elapsed() < limit + transfer::REMOVE_TIME + Duration::from_secs(10),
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
    // With the writers stopped, housekeeping removes it: the Hub gives up
    // again by its count of directories, and maintenance clears it. (Once
    // the fake answered 1 to the `clear` too, and the test passed only
    // when the Hub's own removal ended within its time.)
    std::thread::sleep(Duration::from_millis(100));
    let done = trees::housekeeping(&m).await.unwrap();
    let cleaned = done.op_dirs.clone().expect("a directory was kept");
    assert_eq!((cleaned.removed, cleaned.kept), (0, 1), "{done:?}");
    assert_eq!(done.by_maintenance, [(left[0].clone(), None)], "{done:?}");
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    for n in 0..5000 {
        std::fs::write(layout.trees.transfer.join(format!("planted-{n}")), b"").unwrap();
    }
    // Left by a stopped Hub: made through its own handle.
    let stopped = Transfer::open(&layout.trees, me()).unwrap();
    let left = OpDir::make(&stopped).unwrap();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
    let _limit = hard_limit();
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
            volumes: Default::default(),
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
    // Every role has the roots masked since piece 4.3-F (C116(1)).
    for role in spec::Role::ALL {
        assert!(spec::masks_roots(role), "{role:?}");
    }
}

// ---------------------------------------------------------------------
// [C127(1), C127(4), C127(9); third review P1, P4, P10, P13] Housekeeping
// beside operations under way

/// [C127(1); review P1] A housekeeping that overlaps an operation keeps
/// what that operation records meanwhile: here the operation's wait does
/// not answer and its delete fails while the housekeeping is between its
/// list and its count (deleting a slow listed container). The leftover
/// stays counted and its tree busy. Mutation caught: the pass dropping
/// every entry it did not keep itself (the leftover is then forgotten and
/// its tree free).
#[tokio::test]
async fn a_housekeeping_overlapping_an_operation_keeps_its_leftover() {
    let _limit = hard_limit();
    let layout = layout();
    let fake = Fake::start(Script {
        wait_hangs: true,
        listed: vec![listed(1, "exited", &[])],
        listed_slow_delete: Some(Duration::from_secs(3)),
        ..Script::default()
    });
    let m = Arc::new(maint(&fake, &layout));
    let short = Duration::from_secs(1);
    let op = {
        let m = m.clone();
        tokio::spawn(async move { trees::remove_run(&m, "r1", short).await })
    };
    while !fake.calls().iter().any(|c| c.ends_with("/wait")) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // From now on deletes fail: the operation's container is left.
    fake.deletes_fail(true);
    let housekeeping = {
        let m = m.clone();
        tokio::spawn(async move { trees::housekeeping(&m).await })
    };
    let err = op.await.unwrap().unwrap_err();
    assert!(
        matches!(err, MaintError::LeftOver { may_run: true, .. }),
        "{err}"
    );
    let done = housekeeping.await.unwrap().unwrap();
    // The operation's container was listed while under way and skipped.
    assert!(done.containers.removed.is_empty(), "{done:?}");
    assert_eq!(done.containers.kept.len(), 1, "{done:?}");
    assert_eq!(m.left_over(), 2);
    let err = trees::remove_run(&m, "r1", short).await.unwrap_err();
    assert!(err.is_busy(), "{err}");
}

/// [C127(4); review P4] A housekeeping during a crossing leaves the
/// crossing's operation directory and its archive; the directory a
/// dropped operation kept is removed. Mutation caught: `clean` without
/// the skip (the crossing's directory is then removed under it).
#[tokio::test]
async fn a_housekeeping_during_a_crossing_leaves_its_directory() {
    let _limit = hard_limit();
    let layout = layout();
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    let fake = Fake::start(Script {
        wait_hangs: true,
        ..Script::default()
    });
    let m = Arc::new(maint(&fake, &layout));
    // A directory a dropped operation kept: something to clean.
    let kept = OpDir::make(m.transfer()).unwrap();
    std::fs::write(kept.host_path().join("written"), b"x").unwrap();
    let kept_name = kept.name().to_owned();
    drop(kept);
    assert_eq!(m.transfer().kept(), 1);
    let crossing = {
        let m = m.clone();
        let from = from.clone();
        tokio::spawn(async move {
            m.cross_in(
                &from,
                &Tree::Bundle(space(), "b1".into()),
                (0, 0),
                LIMITS,
                Duration::from_secs(2),
            )
            .await
        })
    };
    while !fake.calls().iter().any(|c| c.ends_with("/wait")) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let live: Vec<String> = op_dirs(&layout.trees)
        .into_iter()
        .filter(|n| *n != kept_name)
        .collect();
    assert_eq!(live.len(), 1);
    let done = trees::housekeeping(&m).await.unwrap();
    let cleaned = done.op_dirs.unwrap();
    assert_eq!((cleaned.removed, cleaned.kept, cleaned.live), (1, 0, 1));
    assert_eq!(
        op_dirs(&layout.trees),
        live,
        "the crossing's is still there"
    );
    assert!(layout.trees.transfer.join(&live[0]).join(ARCHIVE).exists());
    assert_eq!(m.transfer().kept(), 0);
    // The crossing ends (its wait timed out) and removes its own.
    let err = crossing.await.unwrap().unwrap_err();
    assert!(matches!(err, MaintError::TimedOut { .. }), "{err}");
    assert!(op_dirs(&layout.trees).is_empty());
}

/// [C127(4)] What operations count while a clean runs stays counted: the
/// clean changes the count by what it found, never overwrites it. Here a
/// directory the clean cannot empty within its bound (the runtime user
/// keeps writing into it) holds it, and meanwhile a dropped operation keeps
/// one more. Mutation caught: `clean` storing what it found (the count is
/// then 1, and the dropped operation's directory is not counted).
#[test]
fn a_clean_keeps_what_was_counted_while_it_ran() {
    let _limit = hard_limit();
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    // Left by a stopped Hub, and kept filling by the runtime user.
    let stopped = Transfer::open(&layout.trees, me()).unwrap();
    let left = OpDir::make(&stopped).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    // The writers stop also when this test fails.
    let _stop = StopOnDrop(stop.clone());
    // Until stopped: the clean must stay at its bound.
    let writers = Writers::start(&left.host_path(), &stop, u64::MAX);
    std::mem::forget(left);
    let head_start = loop {
        match writers.head_start(HEAD_START) {
            None => std::thread::sleep(Duration::from_millis(5)),
            Some(done) => break done,
        }
    };
    if let Err(why) = head_start {
        panic!("the writers' head start: {why}");
    }
    // This process counted one before the clean began.
    let before = OpDir::make(&transfer).unwrap();
    std::fs::write(before.host_path().join("written"), b"x").unwrap();
    drop(before);
    assert_eq!(transfer.kept(), 1);
    let cleaner = transfer.try_clone().unwrap();
    let cleaning = std::thread::spawn(move || cleaner.clean());
    std::thread::sleep(Duration::from_millis(200));
    assert!(!cleaning.is_finished(), "the clean is still at its bound");
    // Meanwhile a dropped operation keeps one more.
    let during = OpDir::make(&transfer).unwrap();
    std::fs::write(during.host_path().join("written"), b"x").unwrap();
    drop(during);
    let cleaned = cleaning.join().unwrap().unwrap();
    stop.store(true, Ordering::Relaxed);
    writers.join();
    assert_eq!(cleaned.kept, 1, "{cleaned:?}");
    // Counted before, kept by the clean, counted during it: what the clean
    // found replaces the first, the last stays.
    assert_eq!(transfer.kept(), 2);
    assert!(transfer.kept() >= op_dirs(&layout.trees).len() as u64);
}

/// [C127(1); review P13] A create that had no answer and that the runtime
/// has not made (yet) stays counted until a list made once the create's
/// time limit has passed still does not show it. Mutation caught: the pass
/// dropping every entry the list does not show (the create is then not
/// counted at once, and a ninth container can be made).
#[tokio::test]
async fn a_lost_create_stays_counted_until_its_time_limit_has_passed() {
    let _limit = hard_limit();
    let layout = layout();
    let fake = Fake::start(Script {
        create_lost_unmade: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::empty_run_dir(&m, "i1").await.unwrap_err();
    assert!(
        matches!(err, MaintError::LeftOver { may_run: false, .. }),
        "{err}"
    );
    assert_eq!(m.left_over(), 1);
    // Not listed, but the runtime may still make it.
    trees::housekeeping(&m).await.unwrap();
    assert_eq!(m.left_over(), 1);
    // Not busy: it never ran.
    assert!(!trees::empty_run_dir(&m, "i1").await.unwrap_err().is_busy());
    // Once the create's time limit has passed, a list that still does not
    // show them ends their count.
    tokio::time::pause();
    tokio::time::advance(api::CREATE_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();
    trees::housekeeping(&m).await.unwrap();
    assert_eq!(m.left_over(), 0);
}

/// [C127(9); review P10] `to_hub` empties `into` after a refusal also when
/// what was unpacked holds more directories than one removal's default
/// bound: its own bound follows the archive's count of entries. Mutation
/// caught: a fixed bound of [`transfer::REMOVE_DIRS`] (the directory is
/// then left full, and the error says so).
#[test]
fn a_refused_archive_with_many_directories_leaves_its_directory_empty() {
    let _limit = hard_limit();
    let layout = layout();
    let transfer = Transfer::open(&layout.trees, me()).unwrap();
    let hub = tempfile::tempdir().unwrap();
    let into = hub.path().join("into");
    std::fs::create_dir(&into).unwrap();
    let many = 5000;
    assert!(many > transfer::REMOVE_DIRS);
    let mut entries: Vec<Vec<u8>> = (0..many)
        .map(|n| entry(&format!("d{n}/"), b'5', 0o500, b"", ""))
        .collect();
    entries.push(entry("p", b'6', 0o644, b"", ""));
    let op = OpDir::make(&transfer).unwrap();
    planted(&op, &archive_of(&entries));
    let limits = Limits {
        max_bytes: 64 << 20,
        max_entries: 10_000,
        max_depth: 16,
    };
    let err = transfer::to_hub(&op, &into, limits).unwrap_err();
    assert!(
        matches!(&err, TransferError::Refused(r) if r.entry == "p"),
        "{err}"
    );
    assert_eq!(std::fs::read_dir(&into).unwrap().count(), 0);
    op.remove().unwrap();
}

/// [C130(1); review M1] The data directory, which ties the space to its
/// id, is removed only when every earlier step of the call succeeded: when
/// the bundles' removal fails it stays, and a repeat finishes. Mutation
/// caught: the data directory removed after an earlier failure (the first
/// call then sends its `remove`).
#[tokio::test]
async fn remove_space_keeps_its_data_directory_after_a_failure() {
    let _limit = hard_limit();
    let layout = layout();
    let name = space().to_string();
    // The data directory's check (0), the bundles' check (0), the bundles'
    // removal refused (1).
    let fake = Fake::start(Script {
        codes: vec![0, 0, 1, 0],
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let err = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, MaintError::Failed { op: "remove", tree, .. } if tree == Path::new(&data("bundles"))),
        "{err}"
    );
    let removed: Vec<Value> = fake
        .creates()
        .iter()
        .filter(|b| b["command"][1] == "remove")
        .map(|b| b["command"][2].clone())
        .collect();
    assert_eq!(
        removed,
        [json!(data("bundles"))],
        "the data directory stays"
    );
    assert_eq!(fake.creates().len(), 3);
    // The repeat finds it there, still the space's, and finishes.
    let fake = Fake::start(Script::default());
    let m = maint(&fake, &layout);
    let covered = trees::remove_space(&m, space(), 10001, &[], &[], LIMIT)
        .await
        .unwrap();
    assert!(covered.data && covered.bundles);
    assert_eq!(
        fake.creates().last().unwrap()["command"],
        json!(["maint", "remove", data("spaces"), name])
    );
}

/// [C130(1); review M2] A runtime directory that is gone already is
/// covered, and no container is made for it (its mount would be refused).
/// Mutation caught: the look before the container left out (a `clear` of
/// it is then sent).
#[tokio::test]
async fn remove_space_skips_a_runtime_directory_that_is_gone() {
    let _limit = hard_limit();
    let layout = layout();
    let fake = Fake::start(Script::default());
    let m = maint(&fake, &layout);
    let dirs = vec!["i1".to_owned(), "gone".to_owned()];
    let covered = trees::remove_space(&m, space(), 10001, &[], &dirs, LIMIT)
        .await
        .unwrap();
    assert_eq!(covered.run_dirs, dirs);
    let cleared: Vec<Value> = fake
        .creates()
        .iter()
        .filter(|b| b["command"][1] == "clear")
        .map(|b| b["command"][2].clone())
        .collect();
    assert_eq!(cleared, [json!(format!("{RUN_ROOT}/i/i1"))]);
    assert_eq!(fake.creates().len(), 5);
}

// ---------------------------------------------------------------------
// Volumes (GX4)

const GROUP: u32 = 61_001;

fn volume_ids() -> [VolumeId; 2] {
    ["1", "2"].map(|n| {
        format!("0190a000-0000-7000-8000-00000000000{n}")
            .parse()
            .unwrap()
    })
}

/// The bind of the volumes' directory, or of the volume `name` in it: at
/// another path inside than on the host.
fn volume_bind(root: &Path, name: Option<VolumeId>, writable: bool) -> Value {
    let mut found = bind(spec::VOLUMES_DIR, writable);
    found["source"] = json!(root);
    if let Some(id) = name {
        found["destination"] = json!(format!("{}/{id}", spec::VOLUMES_DIR));
        found["source"] = json!(root.join(id.to_string()));
    }
    found
}

/// GX-27: each operation on volumes is one container that mounts the
/// directory of this backend's volumes alone, or for a measure the one
/// volume; what only looks mounts it read-only.
#[tokio::test]
async fn each_operation_on_volumes_mounts_their_directory_alone() {
    let _limit = hard_limit();
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let root = Path::new("/data/volumes/podman/pod");
    let [a, b] = volume_ids();
    let (at_a, group) = (format!("{}/{a}", spec::VOLUMES_DIR), GROUP.to_string());
    assert!(volumes::make(&m, root, a, GROUP, true).await.unwrap());
    assert!(volumes::make(&m, root, a, GROUP, false).await.unwrap());
    volumes::confirm(&m, root, a).await.unwrap();
    let wanted = [(a, GROUP), (b, GROUP + 1)];
    assert_eq!(volumes::check(&m, root, &wanted).await.unwrap(), None);
    assert!(volumes::remove(&m, root, a).await.unwrap());
    // Maintenance ended well and wrote no answer: nothing is made up.
    let e = volumes::measure(&m, root, a, GROUP).await.unwrap_err();
    assert!(matches!(e, MaintError::Transfer(_)), "{e}");
    let bodies = fake.creates();
    let (a_name, b_name, next) = (a.to_string(), b.to_string(), (GROUP + 1).to_string());
    let commands: [(&[&str], bool); 5] = [
        (
            &["maint", "make-volume", &at_a, &group, "--unconfirmed"],
            true,
        ),
        (&["maint", "make-volume", &at_a, &group], true),
        (&["maint", "confirm-volume", &at_a], true),
        (
            &[
                "maint",
                "check-volumes",
                spec::VOLUMES_DIR,
                &a_name,
                &group,
                &b_name,
                &next,
            ],
            false,
        ),
        (&["maint", "remove-volume", &at_a], true),
    ];
    for (body, (command, writable)) in bodies.iter().zip(commands) {
        assert_maint_body(body, &[volume_bind(root, None, writable)], command);
    }
    let answer = bodies[5]["command"][4].as_str().unwrap().to_owned();
    let op_dir = Path::new(&answer).parent().unwrap().to_str().unwrap();
    assert_maint_body(
        &bodies[5],
        &[volume_bind(root, Some(a), false), bind(op_dir, true)],
        &["maint", "measure-volume", &at_a, &group, &answer],
    );
    assert_eq!(bodies.len(), 6);
    assert!(op_dirs(&layout.trees).is_empty(), "removed after");
}

/// A status the shim never gives is explained by the runtime, asked before
/// the container is deleted: whether the kernel killed it for memory. The
/// answer changes only what is said: the failure, its status and what is
/// deleted stay the same. A status of the shim's own asks nothing more.
#[tokio::test]
async fn a_status_not_the_shims_own_says_whether_memory_ended_it() {
    let _limit = hard_limit();
    let hub = tempfile::tempdir().unwrap();
    let from = hub.path().join("bundle");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("f"), b"x").unwrap();
    let bundle = Tree::Bundle(space(), "b1".into());
    let inspect = "GET /containers/{id}/json";
    for (code, oom_killed, said, not_said) in [
        (
            137,
            Some(true),
            "the kernel killed it for memory",
            "did not",
        ),
        (137, Some(true), "journalctl -k", "did not"),
        (137, Some(true), "256 MiB", "did not"),
        (
            137,
            Some(false),
            "did not record a kill for memory",
            "the kernel killed",
        ),
        (137, Some(false), "journalctl -k", "the kernel killed"),
        (137, None, "could not say", "the kernel killed"),
        (
            101,
            Some(false),
            "did not record a kill for memory",
            "the kernel killed",
        ),
    ] {
        let layout = layout();
        let fake = Fake::start(Script {
            codes: vec![code],
            oom_killed,
            ..Script::default()
        });
        let m = maint(&fake, &layout);
        let err = m
            .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, MaintError::Failed { op: "unpack", status, .. } if *status == i32::from(code)),
            "{err}"
        );
        let text = err.to_string();
        assert!(text.contains("not the shim's own status"), "{text}");
        assert!(text.contains(said) && !text.contains(not_said), "{text}");
        let calls = fake.calls();
        let after = calls.iter().position(|c| c.ends_with("/wait")).unwrap() + 1;
        assert_eq!(calls[after..], [inspect, "DELETE /containers/{id}"]);
        assert_eq!((fake.alive(), m.left_over()), (0, 0));
        assert!(op_dirs(&layout.trees).is_empty());
    }
    for code in [0, 1, 2, 6, 7] {
        let layout = layout();
        let fake = Fake::start(Script {
            codes: vec![code],
            oom_killed: Some(true),
            ..Script::default()
        });
        let done = maint(&fake, &layout)
            .cross_in(&from, &bundle, (0, 0), LIMITS, LIMIT)
            .await;
        let text = done.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!text.contains("memory"), "{code}: {text}");
        let calls = fake.calls();
        assert_eq!(calls.iter().filter(|c| *c == inspect).count(), 1, "{code}");
    }
}

/// What maintenance answers by its status, and a status it never gives.
#[tokio::test]
async fn the_answers_of_volume_maintenance_are_told_apart() {
    let _limit = hard_limit();
    let layout = layout();
    let root = Path::new("/data/volumes/podman/pod");
    let [a, b] = volume_ids();
    let answering = |code: u16| {
        Fake::start(Script {
            codes: vec![code],
            ..Script::default()
        })
    };
    for (code, found) in [
        (16, Some((0, Missing::Nothing))),
        (17, Some((1, Missing::Nothing))),
        (33, Some((1, Missing::Else))),
        (48, Some((0, Missing::Unconfirmed))),
        // One of a third volume, and a failure.
        (18, None),
        (1, None),
    ] {
        let fake = answering(code);
        let m = maint(&fake, &layout);
        let answer = volumes::check(&m, root, &[(a, GROUP), (b, GROUP)]).await;
        match found {
            Some(_) => assert_eq!(answer.unwrap(), found, "{code}"),
            None => assert!(
                matches!(answer, Err(MaintError::Failed { status, .. }) if status == i32::from(code)),
                "{code}"
            ),
        }
    }
    // Something is there already; nothing is there; it failed.
    for (code, made, removed, measured) in [
        (4, Some(false), None, true),
        (3, None, Some(false), true),
        (1, None, None, false),
    ] {
        let fake = answering(code);
        let m = maint(&fake, &layout);
        assert_eq!(volumes::make(&m, root, a, GROUP, false).await.ok(), made);
        assert_eq!(volumes::remove(&m, root, a).await.ok(), removed);
        let answer = volumes::measure(&m, root, a, GROUP).await;
        assert_eq!(matches!(answer, Ok(None)), measured, "{code}");
    }
}

/// The answer of a measure is read back from the operation directory, and a
/// refusal of the shim is one, not a broken volume.
#[tokio::test]
async fn the_answer_of_a_measure_is_read_from_the_operation_directory() {
    let _limit = hard_limit();
    let layout = layout();
    let root = Path::new("/data/volumes/podman/pod");
    let written = openseat_shim::volume::Measured {
        bytes: 4096,
        files: 2,
        unshared: 1,
        unshared_paths: vec!["a/b".to_owned()],
    };
    for (text, good) in [(written.to_text(), true), ("nonsense".to_owned(), false)] {
        let fake = Fake::start(Script {
            wait_delay: Some(Duration::from_secs(1)),
            ..Script::default()
        });
        let m = maint(&fake, &layout);
        let writes = async {
            while fake.creates().is_empty() || op_dirs(&layout.trees).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let answer = fake.creates()[0]["command"][4].as_str().unwrap().to_owned();
            let name = Path::new(&answer).file_name().unwrap().to_owned();
            let op = &op_dirs(&layout.trees)[0];
            std::fs::write(layout.trees.transfer.join(op).join(name), &text).unwrap();
        };
        let id = volume_ids()[0];
        let (answer, ()) = tokio::join!(volumes::measure(&m, root, id, GROUP), writes);
        match good {
            true => assert_eq!(answer.unwrap(), Some(written.clone())),
            false => assert!(matches!(answer, Err(MaintError::Transfer(_)))),
        }
        assert!(op_dirs(&layout.trees).is_empty());
    }
}

/// An operation on volumes is for their trees and no other, whatever calls
/// it.
#[tokio::test]
async fn operations_and_trees_of_volumes_belong_together() {
    let _limit = hard_limit();
    let fake = Fake::start(Script::default());
    let layout = layout();
    let m = maint(&fake, &layout);
    let id = volume_ids()[0];
    let of_volumes = Tree::Volumes("/data/volumes/podman/pod".into());
    let one = Tree::Volume("/data/volumes/podman/pod".into(), id);
    let space = Tree::Space(space());
    let remove = maint::MaintOp::RemoveVolume { id };
    let make = maint::MaintOp::MakeVolume {
        id,
        gid: GROUP,
        unconfirmed: false,
    };
    for (op, tree) in [
        (&remove, &space),
        (&remove, &one),
        (&make, &space),
        (&maint::MaintOp::Clear, &of_volumes),
        (&maint::MaintOp::Clear, &one),
        (&maint::MaintOp::MeasureVolume { gid: GROUP }, &of_volumes),
    ] {
        let e = m.run(op, tree, None, LIMIT).await.unwrap_err();
        assert!(matches!(e, MaintError::Plan(_)), "{op:?} {tree:?}: {e}");
    }
    assert!(fake.creates().is_empty());
}

/// A container of a Hub before this one that may still run keeps the volume
/// it works on busy, and no other; one that says nothing, all of them.
#[tokio::test]
async fn a_leftover_of_one_volume_stops_no_other() {
    let _limit = hard_limit();
    let layout = layout();
    let root = Path::new("/data/volumes/podman/pod");
    let [a, b] = volume_ids();
    let at = |id: VolumeId| format!("{}/{id}", spec::VOLUMES_DIR);
    let dir = spec::VOLUMES_DIR.to_owned();
    let group = GROUP.to_string();
    let answer = format!("{DATA_ROOT}/transfer/op-1/size");
    for (command, mount, other_goes_on) in [
        (json!(["maint", "remove-volume", at(a)]), dir.clone(), true),
        (
            json!(["maint", "make-volume", at(a), group]),
            dir.clone(),
            true,
        ),
        (
            json!(["maint", "check-volumes", dir, a.to_string(), group]),
            dir.clone(),
            true,
        ),
        (
            json!(["maint", "measure-volume", at(a), group, answer]),
            at(a),
            true,
        ),
        (json!(["maint", "something"]), dir.clone(), false),
    ] {
        let mut left = listed(1, "running", &[mount]);
        left["Command"] = command.clone();
        let fake = Fake::start(Script {
            listed: vec![left],
            listed_undeletable: true,
            ..Script::default()
        });
        let m = maint(&fake, &layout);
        m.remove_left_over().await.unwrap();
        let e = volumes::remove(&m, root, a).await.unwrap_err();
        assert!(e.is_busy(), "{command}: {e}");
        let other = volumes::remove(&m, root, b).await;
        assert_eq!(other.is_ok(), other_goes_on, "{command}: {other:?}");
        // The kind's other work goes on.
        trees::empty_run_dir(&m, "i1").await.unwrap();
    }
}

/// A making or a removal that did not end in time: its container is
/// deleted, and no removal after it is busy.
#[tokio::test]
async fn a_volume_whose_maintenance_took_too_long_is_removed_by_the_next() {
    let _limit = hard_limit();
    let layout = layout();
    let fake = Fake::start(Script {
        wait_hangs: true,
        ..Script::default()
    });
    let m = maint(&fake, &layout);
    let root = Path::new("/data/volumes/podman/pod");
    let id = volume_ids()[0];
    let tree = Tree::Volumes(root.to_path_buf());
    for op in [
        MaintOp::MakeVolume {
            id,
            gid: GROUP,
            unconfirmed: true,
        },
        MaintOp::RemoveVolume { id },
        MaintOp::RemoveVolume { id },
    ] {
        let e = m.run(&op, &tree, None, Duration::from_millis(300)).await;
        assert!(matches!(e, Err(MaintError::TimedOut { .. })), "{e:?}");
        assert_eq!(m.under_way(), 0);
    }
}
