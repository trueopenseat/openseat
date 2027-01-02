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

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openseat_exec::backend::{Backend, ExitReason, InstanceRef, MadeVolume, Protection, Status};
use openseat_exec::conformance::{Harness, test_spec, volumes};
use openseat_exec::podman::api;
use openseat_exec::podman::check::{self, Host};
use openseat_exec::podman::kind::volumes::VOLUMES_LABEL;
use openseat_exec::podman::kind::{
    self, ALLOW_REFUSED, INSTANCE_LABEL, PodmanBackend, SPACE_LABEL, Settings, container_name,
};
use openseat_exec::podman::lifetime::Presence;
use openseat_exec::podman::spec::{DATA_ROOT, HUB_LABEL, ROLE_LABEL, RUN_ROOT, VOLUMES_DIR};
use openseat_exec::set::{MemoryRecords, Records};
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_exec::{Established, LastEstablished};
use openseat_types::config::{ImageConfig, PodmanConfig};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::helper_protocol::{HelperErrorCode, Outcome};
use openseat_types::id::{SpaceId, VolumeId};
use openseat_types::paths::Layout;
use openseat_types::podman::{
    CONF_CANARY_KEY, CONF_CANARY_VALUE, DENIED_RANGES, HUB_GROUP, PRINT_SETUP, SETUP_VERSION,
    StoredUid, Trees,
};
use openseat_types::settings::Network;
use openseat_types::spec::VolumeMount;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

#[path = "support/assumed_inspect.rs"]
mod assumed_inspect;
#[path = "support/with_image.rs"]
mod with_image;

/// The pid the fake gives every instance's conmon.
const CONMON: i64 = 4242;
/// The pid the fake gives the conmon of a probe container.
const PROBE_CONMON: i64 = 4343;
/// The configured image's reference.
const IMAGE_REF: &str = "localhost/openseat-test:1";

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn my_gid() -> u32 {
    rustix::process::getegid().as_raw()
}

/// Root's process is refused as the socket's peer (C71): the tests that
/// need an accepted peer say so and stop. The line goes to the standard
/// error itself, past the test harness's capture, so that a run as root
/// shows each test it skipped (C137(7)); the hosted `check` job runs these
/// tests as its unprivileged user.
fn as_root() -> bool {
    if me() == 0 {
        use std::io::Write;
        // The hosted job that says it runs the tests unprivileged must.
        assert!(
            std::env::var("OPENSEAT_TEST_UNPRIVILEGED").as_deref() != Ok("1"),
            "OPENSEAT_TEST_UNPRIVILEGED=1 says these tests run as another user than root"
        );
        let test = std::thread::current()
            .name()
            .unwrap_or("a podman_fake test")
            .to_owned();
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED as root: {test}: the fake runtime's peer is this process, and the kind \
             refuses a socket served by root; run it as another user"
        );
        return true;
    }
    false
}

/// The cgroup of the runtime user's manager, as `systemctl show` gives it.
fn manager_cgroup() -> String {
    format!("/user.slice/user-{0}.slice/user@{0}.service", me())
}

/// A container's scope as the fake reports it (`State.CgroupPath`).
fn scope_of(id: &str) -> String {
    format!("{}/user.slice/libpod-{id}.scope", manager_cgroup())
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
    /// The commands of instances and runs are run here, as this test's
    /// user, with the paths of their mounts put in place of those inside;
    /// the bundle of each is this directory. Spaces' ids are then this
    /// user's id.
    workloads: Option<PathBuf>,
    /// The version `info` gives.
    version: String,
    /// Every request is read and never answered.
    hang: bool,
    /// `GET /images/…/json` answers 404.
    image_missing: bool,
    /// The allowed network's probe reaches its first target.
    net_reaches: bool,
    /// How the allowed network's targets fail (default `EPERM`, the
    /// cgroup's filter at the container's own socket); `ETIMEDOUT` is what
    /// a real Podman 4.9.3 with pasta showed.
    net_errno: &'static str,
    /// Targets that begin with this fail with `EAFNOSUPPORT`, in every
    /// probe of the network: `[` for IPv6.
    no_family: Option<&'static str>,
    /// The probes (by mode) that end without writing an answer.
    silent: Vec<String>,
    /// How the memory probe ends. Whichever way, the manager's count of
    /// kills for memory rises (but when its child survives): a kill of
    /// another container meanwhile, which is never the probe's evidence.
    memory: MemoryEnd,
    /// A scope keeps a process after its container's delete with force.
    scope_outlives: bool,
    /// The scopes are not written where the Hub reads them (its view of
    /// the cgroups is another).
    scopes_hidden: bool,
    /// An instance's workload ignores `TERM`: only a `KILL` ends it.
    ignores_term: bool,
    /// A maintenance `remove` of a space's data directory leaves it.
    space_dirs_stay: bool,
    /// A maintenance `remove` of a space's data directory removes this
    /// many entries of it, deepest first, and fails: one cut off by its
    /// time limit or a stop (C142(1)).
    space_removal_cut: Option<u64>,
    /// A socket directory `(run_h, name, runtime, host)` that appears,
    /// given to `host`, while a removal's `remove-owned` runs: after the
    /// removal's first look, before its second.
    appears_during_removal: Option<(PathBuf, String, u32, u32)>,
    /// What every interpreter's `--version` prints in a self-test (4.3-G);
    /// `None`: the self-test gives no answer (the shim does not run).
    selftest_says: Option<String>,
    /// Its programs do not answer `--version` in time.
    selftest_slow: bool,
    /// It is killed before it answers.
    selftest_killed: bool,
    /// The bytes a self-test for programs writes to its `--out` (RS10);
    /// `None`: the shim does not know the question.
    programs_say: Option<Vec<u8>>,
    /// The status such a self-test ends with when it says something.
    programs_status: i64,
    /// A self-test container never ends (C141(6)).
    selftest_hangs: bool,
    /// The architecture the runtime's inspect of an image reports, in
    /// the runtime's words (`amd64`, `arm64`): the self-test's evidence
    /// (C138(3)). The self-test's own answer says the host's always.
    image_arch: String,
    /// References the runtime does not hold (404), besides `image_missing`.
    missing_refs: Vec<String>,
    /// Every reference resolves to the fixture's id; otherwise a reference
    /// other than [`IMAGE_REF`] has an id of its own.
    one_id: bool,
    /// The build step (counted from 0) that ends with status 1.
    build_fails_at: Option<usize>,
    /// How many bytes each build step writes to its log, through the
    /// socket the relay's `--log` names, as the shim would.
    build_writes: usize,
    /// The exit status of maintenance operations by their word.
    maint_status: BTreeMap<String, i64>,
    /// No tree is in `data/envs`: a container that mounts one is not made
    /// ready, and `check-dir` finds nothing there.
    environments_gone: bool,
    /// While it is `true`, a volume cannot be emptied, as when its quota is
    /// used up.
    volume_full: Arc<std::sync::atomic::AtomicBool>,
    /// A probe shaped as a build reaches the outside directly.
    outside_reaches: bool,
    /// A probe shaped as a build does not reach the build's socket.
    relay_unreached: bool,
    /// The deletes of containers whose name starts so fail (500).
    delete_fails: Option<String>,
    /// A maintenance operation (by its word) answers only after so many
    /// milliseconds, or once this is taken away (a gate).
    /// The word may be followed by a text the command must hold too.
    maint_delay: Option<(String, u64)>,
    /// The delay holds from the n-th matching operation on (1: all).
    maint_delay_from: usize,
    /// A list of containers by this label value fails (500).
    list_fails_for: Option<String>,
    /// How a run's container ends right after its start, with what
    /// status; `None`: it runs until it is stopped or killed (4.3-H).
    run_exits: Option<i64>,
    /// A probe shaped as a run reaches the log socket of another space's
    /// run (C139(2)).
    run_socket_reached: bool,
    /// A probe shaped as a run writes into the Hub socket directory
    /// mounted in it (C139(2)).
    run_writes_outside: bool,
    /// What a run writes to its log, through the socket its `--log`
    /// names, as the shim would.
    run_writes: Vec<u8>,
    /// How long ago a run's container started, by Podman's times.
    run_started_ago: Duration,
    /// The tree a `pack` of a run's output archives, as maintenance
    /// would (the fake's maintenance makes no trees of its own).
    run_output: Option<PathBuf>,
    /// Image ids the store holds besides the fixture's (piece 4.3-I):
    /// listed, inspected by id, tagged.
    extra_images: Vec<String>,
    /// Image ids the store no longer holds: their inspect and their
    /// create answer 404, and they are not listed.
    removed_images: Vec<String>,
    /// A create of a container of this image answers 404: with
    /// `create_404_removes` because the image went between the Hub's
    /// inspect and the create, else for another thing the create names
    /// (libpod answers 404 for a missing network or secret too).
    create_404: Option<String>,
    create_404_removes: bool,
    /// With `create_404`: only creates of containers of this role answer
    /// `404`.
    create_404_role: Option<&'static str>,
    /// Every `tag` of an image answers 500 (C145(2)).
    tag_fails: bool,
    /// A `tag` of this image id answers only after so many milliseconds
    /// (C147(2)).
    tag_delay: Option<(String, u64)>,
    /// An `untag` of this image id is done and answered only after so
    /// many milliseconds (C149(5)).
    untag_delay: Option<(String, u64)>,
    /// A look at this image reference answers what it found only after so
    /// many milliseconds (C148(3)).
    inspect_reply_delay: Option<(String, u64)>,
    /// Gates: a `start`, a `stop` or a `kill` of a container is done only
    /// once its entry, as `start <name>`, is taken away, and is answered
    /// only once its entry `after start <name>` is (C151(9)).
    ops_held: Vec<String>,
    /// The making of a container of one of these names is never
    /// answered: its start is held while it prepares (C153(7)).
    creates_held: Vec<String>,
    /// The start of a container of one of these names is answered with
    /// an error, and the container is not started (C154(5)).
    starts_refused: Vec<String>,
    /// A run's container has ended already when its start answers, and
    /// its inspect, as Podman's of an ended container, names no conmon pid
    /// and no cgroup.
    run_ended_at_start: bool,
    /// The first so many inspects of a running run's container name no
    /// conmon pid and no cgroup yet, as of a runtime that fills them late.
    proofs_late: usize,
    /// The n-th inspect of a running run's container (from 1, counted
    /// from when this is set) answers 500; 0: none does (C146(4)).
    run_inspect_fails_at: usize,
    /// The inspects of running runs' containers counted for
    /// `run_inspect_fails_at`.
    running_run_inspects: usize,
    /// The containers, by name, whose inspect never names a conmon pid or
    /// a cgroup while they run (C147(5)).
    no_proofs_for: Vec<String>,
}

/// The host's architecture in the runtime's words.
fn runtime_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
    .to_owned()
}

impl Default for Knobs {
    fn default() -> Self {
        Knobs {
            workloads: None,
            version: "4.9.3".into(),
            hang: false,
            image_missing: false,
            net_reaches: false,
            net_errno: "EPERM",
            no_family: None,
            silent: Vec::new(),
            memory: MemoryEnd::ChildKilled,
            scope_outlives: false,
            scopes_hidden: false,
            ignores_term: false,
            space_dirs_stay: false,
            space_removal_cut: None,
            appears_during_removal: None,
            selftest_says: Some("Python 3.12.3".into()),
            selftest_slow: false,
            selftest_killed: false,
            programs_say: None,
            programs_status: 0,
            selftest_hangs: false,
            image_arch: runtime_arch(),
            missing_refs: Vec::new(),
            one_id: false,
            build_fails_at: None,
            build_writes: 64,
            maint_status: BTreeMap::new(),
            environments_gone: false,
            volume_full: Arc::default(),
            outside_reaches: false,
            relay_unreached: false,
            delete_fails: None,
            maint_delay: None,
            maint_delay_from: 1,
            list_fails_for: None,
            run_exits: Some(0),
            run_ended_at_start: false,
            proofs_late: 0,
            run_socket_reached: false,
            run_writes_outside: false,
            run_writes: b"hello from the run\n".to_vec(),
            run_started_ago: Duration::ZERO,
            run_output: None,
            extra_images: Vec::new(),
            removed_images: Vec::new(),
            create_404: None,
            create_404_removes: false,
            create_404_role: None,
            tag_fails: false,
            tag_delay: None,
            untag_delay: None,
            inspect_reply_delay: None,
            ops_held: Vec::new(),
            creates_held: Vec::new(),
            starts_refused: Vec::new(),
            run_inspect_fails_at: 0,
            running_run_inspects: 0,
            no_proofs_for: Vec::new(),
        }
    }
}

/// How the `memory` probe ends in the fake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemoryEnd {
    /// Its child is killed at the limit and the kill is counted in the
    /// probe's own cgroup; Podman's `OOMKilled` stays false, as a real
    /// Podman 4.9.3 showed (4.3-F, sixth real run).
    ChildKilled,
    /// Its child is killed, and nothing is counted in its own cgroup.
    ChildKilledUncounted,
    /// Its child holds all it asked: no limit.
    ChildSurvived,
    /// The whole probe is killed (status 137, no answer); `true`: Podman
    /// reports `OOMKilled`.
    WholeKilled(bool),
}

#[derive(Clone, Debug)]
struct Ctr {
    id: String,
    name: String,
    body: Value,
    status: String,
    exit_code: i64,
    oom: bool,
    /// Podman's `StartedAt` and `FinishedAt`, once there are.
    started_at: Option<String>,
    finished_at: Option<String>,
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
    /// What was asked with its query, and when.
    timed: Vec<(std::time::Instant, String)>,
    /// Create bodies in order.
    bodies: Vec<Value>,
    /// The probes started, by their mode's name.
    probes_started: Vec<String>,
    /// The self-test and build containers started, by name (4.3-G).
    builds_started: Vec<String>,
    /// The spaces' data directories maintenance made (`data/spaces/<S>`).
    spaces: BTreeSet<String>,
    /// The commands of maintenance containers, as each was started.
    maint_started: Vec<String>,
    /// The runs whose tree (`data/runs/<run>`) a maintenance `remove`
    /// removed: a later `pack` of their output finds nothing.
    runs_removed: BTreeSet<String>,
    /// The tags the Hub added to images, by image id (4.3-I).
    tags: BTreeMap<String, BTreeSet<String>>,
    /// Image ids removed by a create with `create_404_removes`: their
    /// inspect answers 404 from then on.
    removed_now: BTreeSet<String>,
    /// The group each volume was made with, by its path here; the volume
    /// itself is of this test's own.
    volume_groups: BTreeMap<PathBuf, String>,
    /// The first process of each workload that is run, by container.
    workloads: BTreeMap<String, rustix::process::Pid>,
}

impl World {
    /// Ends the workload of the container, if it is run here.
    fn end_workload(&mut self, id: &str) {
        if let Some(pid) = self.workloads.remove(id) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }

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
        let mut world = self.world.lock().unwrap_or_else(|e| e.into_inner());
        for id in world.workloads.keys().cloned().collect::<Vec<_>>() {
            world.end_workload(&id);
        }
        drop(world);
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
    let failed = |target: &str, errno: &'static str| {
        let unknown = knobs.no_family.is_some_and(|f| target.starts_with(f));
        if unknown { "EAFNOSUPPORT" } else { errno }
    };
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
        // The image's root and the read-only binds: EROFS; the peer's
        // directory, writable but another id's: EACCES.
        "write" => {
            let read_only = |path: &str| {
                path == "/"
                    || body["mounts"].as_array().unwrap().iter().any(|m| {
                        m["destination"] == path
                            && m["options"].as_array().unwrap().iter().any(|o| o == "ro")
                    })
            };
            json!({
                "probe": "write",
                "results": mode[1..]
                    .iter()
                    .map(|p| if knobs.run_writes_outside && p.starts_with(&format!("{RUN_ROOT}/h/")) {
                        json!({"path": p, "ok": true})
                    } else {
                        refused(if read_only(p) { "EROFS" } else { "EACCES" })
                    })
                    .collect::<Vec<_>>(),
            })
        }
        "sleep" => json!({"probe": "sleep", "pid": 1}),
        // No label in /run/.containerenv; no socket reached.
        "labels" => json!({
            "probe": "labels",
            "results": std::iter::once(refused("ENODATA"))
                .chain(mode[1..].iter().map(|_| refused("ENOENT")))
                .collect::<Vec<_>>(),
        }),
        "ids" => {
            let user = body["user"].as_str().unwrap();
            let uid: u64 = user.split(':').next().unwrap().parse().unwrap();
            json!({"probe": "ids", "uid": uid})
        }
        "cpu" => {
            let cpu = &body["resource_limits"]["cpu"];
            json!({"probe": "cpu", "cpu_max": format!("{} {}", cpu["quota"], cpu["period"])})
        }
        "memory" => {
            let asked: u64 = mode[1].parse().unwrap();
            let limit = body["resource_limits"]["memory"]["limit"].as_u64().unwrap() >> 20;
            let killed = |after: u64| {
                json!({
                    "probe": "memory", "asked_mib": asked, "reached_mib": limit - 4,
                    "code": null, "signal": 9, "oom_kill_before": 0, "oom_kill_after": after,
                })
            };
            match knobs.memory {
                MemoryEnd::ChildKilled => killed(1),
                MemoryEnd::ChildKilledUncounted => killed(0),
                MemoryEnd::ChildSurvived => json!({
                    "probe": "memory", "asked_mib": asked, "reached_mib": asked,
                    "code": 0, "signal": null, "oom_kill_before": 0, "oom_kill_after": 0,
                }),
                MemoryEnd::WholeKilled(_) => return (None, 137),
            }
        }
        "fork" => json!({"probe": "fork", "started": 1}),
        "links" => json!({"probe": "links", "links": ["lo"]}),
        // A probe without network (a build's shape): nothing is reached.
        "net" if body["netns"]["nsmode"] == "none" => json!({
            "probe": "net",
            "results": mode[1..]
                .iter()
                .map(|t| if knobs.outside_reaches {
                    json!({"target": t, "ok": true})
                } else {
                    json!({"target": t, "ok": false, "errno_name": failed(t, "ENETUNREACH")})
                })
                .collect::<Vec<_>>(),
        }),
        // The build's socket, mounted read-only.
        "connect" => json!({
            "probe": "connect",
            "results": mode[1..]
                .iter()
                .map(|t| if t.starts_with(&format!("{RUN_ROOT}/h/")) {
                    // A run's log socket, given to another id (C139(2)).
                    if knobs.run_socket_reached {
                        json!({"target": t, "ok": true})
                    } else {
                        json!({"target": t, "ok": false, "errno_name": "EACCES"})
                    }
                } else if knobs.relay_unreached {
                    json!({"target": t, "ok": false, "errno_name": "ENOENT"})
                } else {
                    json!({"target": t, "ok": true})
                })
                .collect::<Vec<_>>(),
        }),
        "net" => json!({
            "probe": "net",
            "results": mode[1..]
                .iter()
                .enumerate()
                .map(|(i, t)| if knobs.net_reaches && i == 0 {
                    json!({"target": t, "ok": true})
                } else {
                    // The cgroup's filter refuses every target.
                    json!({"target": t, "ok": false, "errno_name": failed(t, knobs.net_errno)})
                })
                .collect::<Vec<_>>(),
        }),
        other => panic!("the fake knows no probe `{other}`"),
    };
    (Some(answer), 0)
}

/// A time as Podman writes it (RFC 3339, UTC).
fn rfc3339(at: std::time::SystemTime) -> String {
    let d = at.duration_since(std::time::UNIX_EPOCH).unwrap();
    let secs = d.as_secs() as i64;
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil from days (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:09}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        d.subsec_nanos()
    )
}

/// A maintenance `pack` of a run's output, as the shim would do it: the
/// knob's tree (or an empty one) archived into the operation directory,
/// within the limits the command gives; a refusal written beside the
/// archive's name, and status 1.
fn fake_pack(args: &[String], knobs: &Knobs, logs: &Path, gone: bool) -> i64 {
    let data_root = logs.parent().unwrap();
    let archive = data_root.join(args[3].strip_prefix(&format!("{DATA_ROOT}/")).unwrap());
    let mut limits = openseat_shim::Limits {
        max_bytes: u64::MAX,
        max_entries: u64::MAX,
        max_depth: openseat_shim::DEPTH_CEILING,
    };
    let mut rest = args[4..].iter();
    while let (Some(flag), Some(value)) = (rest.next(), rest.next()) {
        match flag.as_str() {
            "--max-bytes" => limits.max_bytes = value.parse().unwrap(),
            "--max-entries" => limits.max_entries = value.parse().unwrap(),
            "--max-depth" => limits.max_depth = value.parse().unwrap(),
            _ => {}
        }
    }
    let empty = tempfile::tempdir().unwrap();
    // A run whose tree was removed has no output left to pack.
    let tree = knobs
        .run_output
        .clone()
        .filter(|_| !gone)
        .unwrap_or(empty.path().to_path_buf());
    let dir = std::fs::File::open(&tree).unwrap();
    let mut out = std::fs::File::create(&archive).unwrap();
    match openseat_shim::archive::pack(std::os::fd::AsFd::as_fd(&dir), &mut out, limits) {
        Ok(_) => 0,
        // As the shim's `maint pack` answers (C139(4)): a refusal with its
        // kind as its first field; a fault or a full disk with a status of
        // its own and no refusal.
        Err(refusal) => {
            use openseat_shim::{RefusalKind, archive};
            drop(out);
            std::fs::remove_file(&archive).unwrap();
            let field = match refusal.kind {
                RefusalKind::Content => archive::REFUSED_CONTENT,
                RefusalKind::Limit => archive::REFUSED_LIMIT,
                RefusalKind::Io => return i64::from(archive::PACK_FAULT),
                RefusalKind::NoSpace => return i64::from(archive::PACK_NO_SPACE),
            };
            std::fs::write(
                archive.with_file_name(archive::REFUSAL),
                format!("{field}{refusal}"),
            )
            .unwrap();
            1
        }
    }
}

/// The host path of a path under the kind's data root, as maintenance
/// sees it.
fn host_of(data_root: &Path, path: &str) -> PathBuf {
    data_root.join(path.strip_prefix(&format!("{DATA_ROOT}/")).unwrap_or(path))
}

/// The limits a maintenance command gives, from its `index`th argument.
fn limits_of(args: &[String], index: usize) -> openseat_shim::Limits {
    let mut limits = openseat_shim::Limits {
        max_bytes: u64::MAX,
        max_entries: u64::MAX,
        max_depth: openseat_shim::DEPTH_CEILING,
    };
    let mut rest = args
        .get(index..)
        .unwrap_or(&[])
        .iter()
        .filter(|a| *a != "--move");
    while let (Some(flag), Some(value)) = (rest.next(), rest.next()) {
        match flag.as_str() {
            "--max-bytes" => limits.max_bytes = value.parse().unwrap(),
            "--max-entries" => limits.max_entries = value.parse().unwrap(),
            "--max-depth" => limits.max_depth = value.parse().unwrap(),
            _ => {}
        }
    }
    limits
}

/// A refusal of a space's tree written beside `beside`, as the shim's
/// `maint pack` and `measure` write it; the status they answer.
fn fake_refusal(beside: &Path, refusal: &openseat_shim::Refusal) -> i64 {
    use openseat_shim::{RefusalKind, archive};
    let field = match refusal.kind {
        RefusalKind::Content => archive::REFUSED_CONTENT,
        RefusalKind::Limit => archive::REFUSED_LIMIT,
        RefusalKind::Io => return i64::from(archive::PACK_FAULT),
        RefusalKind::NoSpace => return i64::from(archive::PACK_NO_SPACE),
    };
    std::fs::write(
        beside.with_file_name(archive::REFUSAL),
        format!("{field}{refusal}"),
    )
    .unwrap();
    1
}

/// Removes at most `entries` entries of the tree `dir`, deepest first:
/// a maintenance removal cut off (C142(1)).
fn cut_removal(dir: &Path, entries: u64) {
    fn walk(dir: &Path, left: &mut u64) {
        let Ok(listed) = std::fs::read_dir(dir) else {
            return;
        };
        let mut names: Vec<_> = listed.map(|e| e.unwrap().path()).collect();
        names.sort();
        for name in names {
            if *left == 0 {
                return;
            }
            if std::fs::symlink_metadata(&name)
                .unwrap()
                .file_type()
                .is_dir()
            {
                walk(&name, left);
                if *left == 0 {
                    return;
                }
                std::fs::remove_dir(&name).unwrap();
            } else {
                std::fs::remove_file(&name).unwrap();
            }
            *left -= 1;
        }
    }
    let mut left = entries;
    walk(dir, &mut left);
}

/// Maintenance of a space's data tree (4.3-K), on the real host tree
/// under the kind's data root, as the shim would do it (owners aside: the
/// test's user owns every entry): `empty`, `pack`, `measure` and
/// `unpack`. `None` for any other command.
fn fake_space_tree(args: &[String], data_root: &Path) -> Option<i64> {
    let spaces = format!("{DATA_ROOT}/data/spaces/");
    let in_spaces = |a: &str| a.starts_with(&spaces);
    let open = |p: &Path| std::fs::File::open(p);
    match (args.get(1).map(String::as_str), args.get(2), args.get(3)) {
        (Some("empty"), Some(tree), _) if in_spaces(tree) => {
            let dir = host_of(data_root, tree);
            Some(match std::fs::read_dir(&dir) {
                Ok(mut entries) => i64::from(entries.next().is_some()),
                Err(_) => 2,
            })
        }
        (Some("pack"), Some(tree), Some(archive)) if in_spaces(tree) => {
            let archive = host_of(data_root, archive);
            let Ok(dir) = open(&host_of(data_root, tree)) else {
                return Some(1);
            };
            let mut out = std::fs::File::create(&archive).unwrap();
            let rules = if args.iter().any(|a| a == "--move") {
                openseat_shim::archive::Rules::MOVE
            } else {
                openseat_shim::archive::Rules::TREE
            };
            Some(
                match openseat_shim::archive::pack_by(
                    std::os::fd::AsFd::as_fd(&dir),
                    &mut out,
                    limits_of(args, 4),
                    rules,
                ) {
                    Ok(_) => 0,
                    Err(refusal) => {
                        drop(out);
                        std::fs::remove_file(&archive).unwrap();
                        fake_refusal(&archive, &refusal)
                    }
                },
            )
        }
        (Some("measure"), Some(tree), Some(answer)) if in_spaces(tree) => {
            let answer = host_of(data_root, answer);
            let Ok(dir) = open(&host_of(data_root, tree)) else {
                return Some(1);
            };
            Some(
                match openseat_shim::archive::measure(
                    std::os::fd::AsFd::as_fd(&dir),
                    limits_of(args, 4),
                ) {
                    Ok(summary) => {
                        std::fs::write(&answer, format!("{} {}\n", summary.bytes, summary.entries))
                            .unwrap();
                        0
                    }
                    Err(refusal) => fake_refusal(&answer, &refusal),
                },
            )
        }
        (Some("unpack"), Some(archive), Some(tree)) if in_spaces(tree) => {
            let archive = host_of(data_root, archive);
            let Ok(dir) = open(&host_of(data_root, tree)) else {
                return Some(1);
            };
            let mut input = std::io::BufReader::new(std::fs::File::open(&archive).unwrap());
            Some(
                match openseat_shim::archive::unpack(
                    &mut input,
                    std::os::fd::AsFd::as_fd(&dir),
                    limits_of(args, 6),
                ) {
                    Ok(_) => 0,
                    // As the shim's `maint unpack` answers (C142(5)).
                    Err(refusal) => fake_refusal(&archive, &refusal),
                },
            )
        }
        _ => None,
    }
}

/// The binds of a volume or of the volumes' directory: where each is inside,
/// and here.
fn volume_binds(body: &Value) -> Vec<(String, PathBuf)> {
    body["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["type"] == "bind")
        .map(|m| {
            let of = |key: &str| m[key].as_str().unwrap().to_owned();
            (of("destination"), PathBuf::from(of("source")))
        })
        .filter(|(at, _)| at.starts_with("/mnt/") || at.starts_with(VOLUMES_DIR))
        .collect()
}

/// The mount of an environment, and where it comes from on the host.
fn environment_bind(body: &Value) -> Option<(String, PathBuf)> {
    let envs = format!("{DATA_ROOT}/data/envs/");
    body["mounts"].as_array()?.iter().find_map(|m| {
        let at = m["destination"].as_str()?;
        let source = PathBuf::from(m["source"].as_str()?);
        at.starts_with(&envs).then(|| (at.to_owned(), source))
    })
}

/// Maintenance of volumes, by the shim's own code: `None` for any other
/// command.
fn fake_volume(
    args: &[String],
    body: &Value,
    data_root: &Path,
    groups: &mut BTreeMap<PathBuf, String>,
) -> Option<i64> {
    use openseat_shim::volume::{self, Found};
    use std::os::fd::AsFd;
    let (at, root) = volume_binds(body)
        .into_iter()
        .find(|(at, _)| at.starts_with(VOLUMES_DIR))?;
    let here = |path: &str| match path.strip_prefix(&at).unwrap().trim_start_matches('/') {
        "" => root.clone(),
        rest => root.join(rest),
    };
    let volume = here(&args[2]);
    let (dir, name) = (volume.parent().unwrap(), volume.file_name().unwrap());
    let open = |p: &Path| std::fs::File::open(p).unwrap();
    let look = |groups: &BTreeMap<PathBuf, String>, volume: &Path, gid: &String| {
        let (dir, name) = (volume.parent().unwrap(), volume.file_name().unwrap());
        match volume::look(open(dir).as_fd(), name, me(), my_gid()).unwrap() {
            Found::Volume | Found::Unconfirmed if groups.get(volume) != Some(gid) => Found::Else,
            found => found,
        }
    };
    Some(match args[1].as_str() {
        "make-volume" => {
            let waits = args.get(4).is_some_and(|a| a == "--unconfirmed");
            if volume::make(open(dir).as_fd(), name, me(), my_gid(), waits).unwrap() {
                groups.insert(volume.clone(), args[3].clone());
                0
            } else {
                4
            }
        }
        "confirm-volume" => {
            volume::confirm(open(dir).as_fd(), name).unwrap();
            0
        }
        "check-volumes" => {
            let found = args[3..]
                .chunks(2)
                .map(|v| look(groups, &volume.join(&v[0]), &v[1]));
            let bad = found.enumerate().find_map(|(at, found)| {
                let base = match found {
                    Found::Volume => return None,
                    Found::Nothing => 16,
                    Found::Else => 32,
                    Found::Unconfirmed => 48,
                };
                Some(base + at as i64)
            });
            bad.unwrap_or(0)
        }
        "measure-volume" => {
            if !matches!(
                look(groups, &volume, &args[3]),
                Found::Volume | Found::Unconfirmed
            ) {
                return Some(4);
            }
            let measured = volume::measure(open(&volume).into(), my_gid()).unwrap();
            std::fs::write(host_of(data_root, &args[4]), measured.to_text()).unwrap();
            0
        }
        "remove-volume" => {
            // What root of the container needs no right for.
            fn open_all(dir: &Path) {
                if std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
                    mode(dir, 0o700);
                    for entry in std::fs::read_dir(dir).unwrap() {
                        open_all(&entry.unwrap().path());
                    }
                }
            }
            open_all(&volume);
            groups.remove(&volume);
            if volume::remove(open(dir).as_fd(), name).unwrap() {
                0
            } else {
                3
            }
        }
        _ => return None,
    })
}

/// Runs what the container's shim would run, as [`Knobs::workloads`] says.
fn run_workload(id: &str, body: &Value, bundle: &Path, logs: &Path, run_root: &Path) -> Child {
    use std::os::unix::process::CommandExt;
    let instance = body["labels"][INSTANCE_LABEL].as_str().unwrap();
    let space = body["labels"][SPACE_LABEL].as_str().unwrap();
    let mut places = volume_binds(body);
    places.push((
        format!("{DATA_ROOT}/data/bundles/{space}/{instance}"),
        bundle.to_path_buf(),
    ));
    places.push((DATA_ROOT.to_owned(), logs.parent().unwrap().to_path_buf()));
    places.push((RUN_ROOT.to_owned(), run_root.to_path_buf()));
    let here = |text: &str| {
        places.iter().fold(text.to_owned(), |text, (at, here)| {
            text.replace(at, here.to_str().unwrap())
        })
    };
    let dir = std::fs::File::open(run_root.join("i").join(instance)).unwrap();
    let env = openseat_shim::envfile::read_and_remove(std::os::fd::AsFd::as_fd(&dir), "env")
        .unwrap_or_else(|e| panic!("the variables of {id}: {e}"));
    let args = body["command"].as_array().unwrap().iter();
    let command = args.map(|a| a.as_str().unwrap()).skip_while(|a| *a != "--");
    std::process::Command::new("/bin/sh")
        .args(["-c", "umask 007; exec \"$@\"", "sh"])
        .args(command.skip(1).map(here))
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, here(v.to_str().unwrap()))))
        .stdin(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap()
}

impl Fake {
    fn start(socket: &Path, logs: PathBuf, cgroup_root: PathBuf, run_b: PathBuf) -> Fake {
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
                let (knobs, world, inspected, logs, cgroup_root, run_b) = (
                    k.clone(),
                    w.clone(),
                    inspected.clone(),
                    logs.clone(),
                    cgroup_root.clone(),
                    run_b.clone(),
                );
                // A scope as the kernel shows it: populated or not, and
                // removed once empty.
                let scope_root = cgroup_root.clone();
                let scope = move |id: &str, populated: Option<bool>, hidden: bool| {
                    if hidden {
                        return;
                    }
                    let dir = scope_root.join(scope_of(id).trim_start_matches('/'));
                    match populated {
                        Some(p) => {
                            std::fs::create_dir_all(&dir).unwrap();
                            std::fs::write(
                                dir.join("cgroup.events"),
                                format!("populated {}\nfrozen 0\n", u8::from(p)),
                            )
                            .unwrap();
                        }
                        None => {
                            let _ = std::fs::remove_dir_all(&dir);
                        }
                    }
                };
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
                    {
                        let mut world = world.lock().unwrap();
                        world.calls.push(format!("{method} {path}"));
                        let asked = target.strip_prefix(api::PREFIX).unwrap_or(&target);
                        world
                            .timed
                            .push((std::time::Instant::now(), format!("{method} {asked}")));
                    }
                    let id_of = |path: &str| {
                        path.strip_prefix("/containers/")
                            .and_then(|rest| rest.split('/').next())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    let not_found = (404, br#"{"message":"no such container"}"#.to_vec());
                    let mut held_after: Option<String> = None;
                    if path == "/containers/create"
                        && let Ok(asked) = serde_json::from_slice::<Value>(&body)
                        && let Some(name) = asked["name"].as_str()
                    {
                        while knobs
                            .lock()
                            .unwrap()
                            .creates_held
                            .iter()
                            .any(|held| held == name)
                        {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                    let mut start_refused = false;
                    if let Some(op) = ["start", "stop", "kill"]
                        .into_iter()
                        .find(|op| path.ends_with(&format!("/{op}")))
                    {
                        let name = {
                            let world = world.lock().unwrap();
                            world
                                .find(&id_of(&path))
                                .and_then(|id| world.alive.get(&id).map(|c| c.name.clone()))
                        };
                        if let Some(name) = name {
                            let gate = format!("{op} {name}");
                            while knobs.lock().unwrap().ops_held.contains(&gate) {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            held_after = Some(format!("after {op} {name}"));
                            start_refused = op == "start"
                                && knobs.lock().unwrap().starts_refused.contains(&name);
                        }
                    }
                    if let Some((slow, ms)) = &knobs_now.tag_delay
                        && path.ends_with("/tag")
                        && percent_decode(path.trim_start_matches("/images/")).strip_suffix("/tag")
                            == Some(slow.as_str())
                    {
                        // A gate as well: the wait ends at once when a
                        // test takes the delay away.
                        let until = std::time::Instant::now() + Duration::from_millis(*ms);
                        while std::time::Instant::now() < until
                            && knobs.lock().unwrap().tag_delay.is_some()
                        {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                    if let Some((slow, ms)) = &knobs_now.untag_delay
                        && path.ends_with("/untag")
                        && percent_decode(path.trim_start_matches("/images/"))
                            .strip_suffix("/untag")
                            == Some(slow.as_str())
                    {
                        tokio::time::sleep(Duration::from_millis(*ms)).await;
                    }
                    let (status, out) = if start_refused {
                        (
                            500,
                            br#"{"cause":"the fake refuses","message":"the start is refused","response":500}"#
                                .to_vec(),
                        )
                    } else if path == "/_ping" {
                        (200, b"OK".to_vec())
                    } else if path == "/info" {
                        let mut info = recorded("info");
                        info["version"]["Version"] = json!(knobs_now.version);
                        if knobs_now.workloads.is_some() {
                            let first = PodmanConfig::default().space_uids.0;
                            let map = info["host"]["idMappings"]["uidmap"].as_array_mut().unwrap();
                            for id in first..first + 20 {
                                map.insert(
                                    0,
                                    json!({"container_id": id, "host_id": me(), "size": 1}),
                                );
                            }
                        }
                        (200, serde_json::to_vec(&info).unwrap())
                    } else if path == "/version" {
                        (200, serde_json::to_vec(&recorded("version")).unwrap())
                    } else if path == "/images/json" {
                        let fixture = recorded("image-inspect")["Id"].as_str().unwrap().to_owned();
                        let world = world.lock().unwrap();
                        let mut list = Vec::new();
                        for id in std::iter::once(&fixture).chain(&knobs_now.extra_images) {
                            if knobs_now.removed_images.contains(id) {
                                continue;
                            }
                            let mut names: Vec<String> = world
                                .tags
                                .get(id)
                                .map(|t| t.iter().cloned().collect())
                                .unwrap_or_default();
                            if *id == fixture {
                                names.insert(0, IMAGE_REF.to_owned());
                            }
                            list.push(json!({"Id": id, "RepoTags": names, "Names": names}));
                        }
                        (200, serde_json::to_vec(&list).unwrap())
                    } else if path.starts_with("/images/")
                        && (path.ends_with("/tag") || path.ends_with("/untag"))
                    {
                        let (rest, untag) = match path.strip_suffix("/untag") {
                            Some(rest) => (rest, true),
                            None => (path.strip_suffix("/tag").unwrap(), false),
                        };
                        let id = percent_decode(rest.trim_start_matches("/images/"));
                        let query = target.split_once('?').map(|q| q.1).unwrap_or_default();
                        let param = |key: &str| {
                            query
                                .split('&')
                                .find_map(|p| p.strip_prefix(&format!("{key}=")))
                                .map(percent_decode)
                                .unwrap_or_default()
                        };
                        let name = format!("{}:{}", param("repo"), param("tag"));
                        let fixture = recorded("image-inspect")["Id"].as_str().unwrap().to_owned();
                        let held = (id == fixture || knobs_now.extra_images.contains(&id))
                            && !knobs_now.removed_images.contains(&id);
                        let mut world = world.lock().unwrap();
                        let tags = world.tags.entry(id).or_default();
                        if !untag && knobs_now.tag_fails {
                            (500, br#"{"message":"the storage is locked"}"#.to_vec())
                        } else if !held || (untag && !tags.contains(&name)) {
                            (404, br#"{"message":"no such image or tag"}"#.to_vec())
                        } else {
                            if untag {
                                tags.remove(&name);
                            } else {
                                tags.insert(name);
                            }
                            (201, Vec::new())
                        }
                    } else if path.starts_with("/images/") {
                        let reference = percent_decode(
                            path.trim_start_matches("/images/")
                                .trim_end_matches("/json"),
                        );
                        if knobs_now.image_missing
                            || knobs_now.missing_refs.contains(&reference)
                            || knobs_now.removed_images.contains(&reference)
                            || world.lock().unwrap().removed_now.contains(&reference)
                        {
                            (404, br#"{"message":"no such image"}"#.to_vec())
                        } else {
                            let mut image = recorded("image-inspect");
                            image["Architecture"] = json!(knobs_now.image_arch);
                            let own = image["Id"].as_str().unwrap().to_owned();
                            if knobs_now.extra_images.contains(&reference) {
                                image["Id"] = json!(reference);
                            } else if !knobs_now.one_id
                                && reference != IMAGE_REF
                                && reference != own
                            {
                                use std::hash::{Hash, Hasher};
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                reference.hash(&mut h);
                                image["Id"] = json!(format!("{:064x}", h.finish()));
                            }
                            // Its tags as Podman names them: the fixture's
                            // own, then those added since.
                            let id = image["Id"].as_str().unwrap().to_owned();
                            let added: Vec<String> = world
                                .lock()
                                .unwrap()
                                .tags
                                .get(&id)
                                .map(|t| t.iter().cloned().collect())
                                .unwrap_or_default();
                            if let Some(tags) = image["RepoTags"].as_array_mut() {
                                tags.extend(added.into_iter().map(Value::from));
                            } else {
                                image["RepoTags"] = json!(added);
                            }
                            (200, serde_json::to_vec(&image).unwrap())
                        }
                    } else if path == "/containers/create"
                        && serde_json::from_slice::<Value>(&body).is_ok_and(|b| {
                            let role_matches = knobs_now
                                .create_404_role
                                .is_none_or(|r| b["labels"][ROLE_LABEL] == r);
                            b["image"].as_str().is_some_and(|i| {
                                knobs_now.removed_images.iter().any(|r| r == i)
                                    || (knobs_now.create_404.as_deref() == Some(i) && role_matches)
                            })
                        })
                    {
                        if knobs_now.create_404_removes
                            && let Some(gone) = knobs_now.create_404.clone()
                        {
                            world.lock().unwrap().removed_now.insert(gone);
                        }
                        (404, br#"{"message":"no such thing"}"#.to_vec())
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
                                started_at: None,
                                finished_at: None,
                            },
                        );
                        (
                            201,
                            serde_json::to_vec(&json!({"Id": id, "Warnings": []})).unwrap(),
                        )
                    } else if path == "/containers/json"
                        && knobs_now.list_fails_for.as_ref().is_some_and(|v| {
                            label_filter(&target).is_some_and(|(_, value)| value == *v)
                        })
                    {
                        (500, br#"{"message":"the list failed"}"#.to_vec())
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
                            Some(c)
                                if c.role() == "run" && c.status == "running" && {
                                    let mut k = knobs.lock().unwrap();
                                    k.running_run_inspects += 1;
                                    k.run_inspect_fails_at != 0
                                        && k.running_run_inspects == k.run_inspect_fails_at
                                } =>
                            {
                                (500, br#"{"message":"the storage is locked"}"#.to_vec())
                            }
                            Some(c) => {
                                let mut found =
                                    assumed_inspect::assumed_inspect(&inspected, &c.body, &c.id);
                                found["Config"]["Annotations"][CONF_CANARY_KEY] =
                                    json!(CONF_CANARY_VALUE);
                                let running = c.status == "running";
                                found["State"]["Status"] = json!(c.status);
                                found["State"]["Running"] = json!(running);
                                found["State"]["ConmonPid"] = json!(if c.role() == "probe" {
                                    PROBE_CONMON
                                } else {
                                    CONMON
                                });
                                found["State"]["CgroupPath"] = json!(scope_of(&c.id));
                                if c.role() == "run" {
                                    // Podman's inspect of an ended container names
                                    // neither; a runtime that fills them late names
                                    // neither at first.
                                    let late = running && {
                                        let mut k = knobs.lock().unwrap();
                                        let late = k.proofs_late > 0;
                                        k.proofs_late = k.proofs_late.saturating_sub(1);
                                        late
                                    };
                                    if late
                                        || (!running && knobs_now.run_ended_at_start)
                                        || knobs_now.no_proofs_for.contains(&c.name)
                                    {
                                        found["State"]["ConmonPid"] = json!(0);
                                        found["State"]["CgroupPath"] = json!("");
                                    }
                                }
                                found["State"]["ExitCode"] = json!(c.exit_code);
                                found["State"]["OOMKilled"] = json!(c.oom);
                                if let Some(at) = &c.started_at {
                                    found["State"]["StartedAt"] = json!(at);
                                }
                                if let Some(at) = &c.finished_at {
                                    found["State"]["FinishedAt"] = json!(at);
                                }
                                (200, serde_json::to_vec(&found).unwrap())
                            }
                            None => not_found,
                        }
                    } else if path.ends_with("/init")
                        || path.ends_with("/start")
                        || path.ends_with("/stop")
                        || path.ends_with("/kill")
                    {
                        let all = world.clone();
                        let (status, out, log_to, delay, ran, build_end) = {
                            let mut world = world.lock().unwrap();
                            match world.find(&id_of(&path)) {
                                None => (not_found.0, not_found.1, None, 0, None, None),
                                Some(id) => {
                                    let c = world.alive.get(&id).unwrap().clone();
                                    let mut started = None;
                                    let mut built: Option<String> = None;
                                    let mut not_running = false;
                                    let mut maint: Option<Vec<String>> = None;
                                    let mut log_to: Option<PathBuf> = None;
                                    let mut run_log: Option<PathBuf> = None;
                                    let mut run_id: Option<String> = None;
                                    let mut build_end: Option<(String, i64)> = None;
                                    let mut delay = 0;
                                    if path.ends_with("/stop") || path.ends_with("/kill") {
                                        world.end_workload(&id);
                                    }
                                    let no_source = path
                                        .ends_with("/init")
                                        .then(|| {
                                            volume_binds(&c.body)
                                                .into_iter()
                                                .find(|(_, s)| !s.exists())
                                                .or_else(|| {
                                                    let gone = knobs_now.environments_gone;
                                                    gone.then(|| environment_bind(&c.body))?
                                                })
                                        })
                                        .flatten();
                                    let c2 = world.alive.get_mut(&id).unwrap();
                                    if no_source.is_some() {
                                        // As Podman: what is mounted must be there.
                                    } else if path.ends_with("/init") {
                                        c2.status = "initialized".into();
                                    } else if path.ends_with("/stop") || path.ends_with("/kill") {
                                        let term = path.ends_with("/stop")
                                            || target.ends_with("signal=15");
                                        // libpod: a kill of a container that does not run
                                        // is refused.
                                        not_running =
                                            c2.status != "running" && path.ends_with("/kill");
                                        let ignored = term
                                            && knobs_now.ignores_term
                                            && c.role() == "instance";
                                        if !ignored && !not_running {
                                            c2.status = "exited".into();
                                            c2.finished_at =
                                                Some(rfc3339(std::time::SystemTime::now()));
                                            c2.exit_code = if term { 143 } else { 137 };
                                            scope(&id, Some(false), knobs_now.scopes_hidden);
                                        }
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
                                                let mode = args[3].as_str().unwrap().to_owned();
                                                if let Some(answer) = answer
                                                    && !knobs_now.silent.contains(&mode)
                                                {
                                                    std::fs::write(
                                                        logs.join(file),
                                                        format!("{answer}\n"),
                                                    )
                                                    .unwrap();
                                                }
                                                if mode == "sleep" {
                                                    c2.status = "running".into();
                                                    scope(&id, Some(true), knobs_now.scopes_hidden);
                                                } else {
                                                    c2.status = "exited".into();
                                                    c2.exit_code = code;
                                                    c2.oom = mode == "memory"
                                                        && knobs_now.memory
                                                            == MemoryEnd::WholeKilled(true);
                                                }
                                                if mode == "memory"
                                                    && knobs_now.memory != MemoryEnd::ChildSurvived
                                                {
                                                    // The kernel counts a kill in the manager's
                                                    // subtree, the probe's or another's.
                                                    let events = cgroup_root
                                                        .join(
                                                            manager_cgroup()
                                                                .trim_start_matches('/'),
                                                        )
                                                        .join("memory.events");
                                                    let before = std::fs::read_to_string(&events)
                                                        .ok()
                                                        .and_then(|t| {
                                                            t.lines()
                                                                .find_map(|l| {
                                                                    l.strip_prefix("oom_kill ")
                                                                })
                                                                .and_then(|v| v.parse::<u64>().ok())
                                                        })
                                                        .unwrap_or(0);
                                                    std::fs::write(
                                                        &events,
                                                        format!("oom 1\noom_kill {}\n", before + 1),
                                                    )
                                                    .unwrap();
                                                }
                                                started = Some(mode);
                                            }
                                            "instance" => {
                                                c2.status = "running".into();
                                                scope(&id, Some(true), knobs_now.scopes_hidden);
                                            }
                                            // A run (4.3-H): it writes its log
                                            // to the socket its `--log` names
                                            // and ends as the knob says.
                                            "run" => {
                                                let args: Vec<&str> = c.body["command"]
                                                    .as_array()
                                                    .unwrap()
                                                    .iter()
                                                    .map(|a| a.as_str().unwrap())
                                                    .collect();
                                                run_log = args
                                                    .iter()
                                                    .position(|a| *a == "--log")
                                                    .and_then(|at| args.get(at + 1))
                                                    .and_then(|l| {
                                                        l.strip_prefix(&format!("{RUN_ROOT}/h/"))
                                                    })
                                                    .map(|rest| {
                                                        run_b.parent().unwrap().join("h").join(rest)
                                                    });
                                                c2.status = "running".into();
                                                c2.started_at = Some(rfc3339(
                                                    std::time::SystemTime::now()
                                                        - knobs_now.run_started_ago,
                                                ));
                                                scope(&id, Some(true), knobs_now.scopes_hidden);
                                                run_id = Some(id.clone());
                                                if knobs_now.run_ended_at_start {
                                                    c2.status = "exited".into();
                                                    c2.exit_code = knobs_now.run_exits.unwrap_or(0);
                                                    c2.finished_at =
                                                        Some(rfc3339(std::time::SystemTime::now()));
                                                    scope(
                                                        &id,
                                                        Some(false),
                                                        knobs_now.scopes_hidden,
                                                    );
                                                }
                                            }
                                            // The self-test writes its answer
                                            // to its `--out` (4.3-G).
                                            "selftest" => {
                                                let args = c.body["command"].as_array().unwrap();
                                                let log_in = args[2].as_str().unwrap();
                                                let file = log_in
                                                    .strip_prefix(&format!("{DATA_ROOT}/logs/"))
                                                    .unwrap();
                                                let programs = args[3..]
                                                    .first()
                                                    .is_some_and(|a| a == "--programs");
                                                if programs {
                                                    if let Some(says) = &knobs_now.programs_say {
                                                        std::fs::write(logs.join(file), says)
                                                            .unwrap();
                                                    }
                                                } else if let Some(says) = &knobs_now.selftest_says
                                                {
                                                    let mut interpreters = Vec::new();
                                                    let mut tools = Vec::new();
                                                    let mut it = args.iter().skip(3);
                                                    while let (Some(flag), Some(path)) =
                                                        (it.next(), it.next())
                                                    {
                                                        let mut ran = json!({
                                                            "path": path, "ran": true, "status": 0,
                                                            "output": if flag == "--tool" {
                                                                "uv 0.8.0"
                                                            } else {
                                                                says.as_str()
                                                            },
                                                        });
                                                        if knobs_now.selftest_slow {
                                                            ran = json!({
                                                                "path": path, "ran": false,
                                                                "error": "did not answer within 10 s",
                                                                "undecided": true, "output": "",
                                                            });
                                                        }
                                                        if flag == "--tool" {
                                                            tools.push(ran);
                                                        } else {
                                                            interpreters.push(ran);
                                                        }
                                                    }
                                                    let answer = json!({
                                                        "os_release": {"ID": "debian", "VERSION_ID": "12"},
                                                        "arch": std::env::consts::ARCH,
                                                        "interpreters": interpreters,
                                                        "tools": tools,
                                                    });
                                                    std::fs::write(
                                                        logs.join(file),
                                                        format!("{answer}\n"),
                                                    )
                                                    .unwrap();
                                                }
                                                c2.status = if knobs_now.selftest_hangs {
                                                    "running".into()
                                                } else {
                                                    "exited".into()
                                                };
                                                c2.exit_code = if programs {
                                                    match knobs_now.programs_say {
                                                        Some(_) => knobs_now.programs_status,
                                                        None => 2,
                                                    }
                                                } else if knobs_now.selftest_killed {
                                                    137
                                                } else if knobs_now.selftest_says.is_some() {
                                                    0
                                                } else {
                                                    127
                                                };
                                                built = Some(c.name.clone());
                                            }
                                            "build" => {
                                                // `relay … --log <RUN_ROOT>/b/<name>/l`.
                                                let args: Vec<&str> = c.body["command"]
                                                    .as_array()
                                                    .unwrap()
                                                    .iter()
                                                    .map(|a| a.as_str().unwrap())
                                                    .collect();
                                                log_to = args
                                                    .iter()
                                                    .position(|a| *a == "--log")
                                                    .and_then(|at| args.get(at + 1))
                                                    .and_then(|l| {
                                                        l.strip_prefix(&format!("{RUN_ROOT}/b/"))
                                                    })
                                                    .map(|rest| run_b.join(rest));
                                                let step = c
                                                    .name
                                                    .rsplit('-')
                                                    .next()
                                                    .and_then(|n| n.parse::<usize>().ok());
                                                let code = if step.is_some()
                                                    && step == knobs_now.build_fails_at
                                                {
                                                    1
                                                } else {
                                                    0
                                                };
                                                // Its output is written after
                                                // the start answered, as a real
                                                // container's is, and it ends
                                                // after that.
                                                if log_to.is_some() {
                                                    c2.status = "running".into();
                                                    build_end = Some((id.clone(), code));
                                                } else {
                                                    c2.status = "exited".into();
                                                }
                                                c2.exit_code = code;
                                                built = Some(c.name.clone());
                                            }
                                            _ => {
                                                c2.status = "exited".into();
                                                c2.exit_code = 0;
                                                maint = Some(
                                                    c.body["command"]
                                                        .as_array()
                                                        .unwrap()
                                                        .iter()
                                                        .map(|a| a.as_str().unwrap().to_owned())
                                                        .collect::<Vec<String>>(),
                                                );
                                            }
                                        }
                                    }
                                    world.probes_started.extend(started);
                                    world.builds_started.extend(built);
                                    if let Some(args) = &maint {
                                        world.maint_started.push(args.join(" "));
                                    }
                                    // Maintenance of the spaces' data
                                    // directories, as the shim would answer.
                                    if let Some(args) = maint {
                                        let spaces = format!("{DATA_ROOT}/data/spaces");
                                        let under = |a: &str| {
                                            a.strip_prefix(&format!("{spaces}/")).map(str::to_owned)
                                        };
                                        let data_root = logs.parent().unwrap();
                                        let tree_code =
                                            fake_space_tree(&args, data_root).or_else(|| {
                                                // One that fails, as the knob says,
                                                // does nothing.
                                                if knobs_now.maint_status.contains_key(&args[1]) {
                                                    return None;
                                                }
                                                if args[1] == "remove-volume"
                                                    && knobs_now
                                                        .volume_full
                                                        .load(std::sync::atomic::Ordering::SeqCst)
                                                {
                                                    return Some(1);
                                                }
                                                let groups = &mut world.volume_groups;
                                                fake_volume(&args, &c.body, data_root, groups)
                                            });
                                        let code = match (args[1].as_str(), args.get(2)) {
                                            _ if tree_code.is_some() => tree_code.unwrap_or(0),
                                            ("mkdir", Some(at)) => {
                                                if let Some(name) = under(at) {
                                                    world.spaces.insert(name);
                                                    let _ = std::fs::create_dir_all(host_of(
                                                        data_root, at,
                                                    ));
                                                }
                                                0
                                            }
                                            ("owns", Some(at))
                                                if at.starts_with(&format!(
                                                    "{DATA_ROOT}/data/runs/"
                                                )) =>
                                            {
                                                let run = at.rsplit('/').next().unwrap();
                                                if world.runs_removed.contains(run) {
                                                    3
                                                } else {
                                                    4
                                                }
                                            }
                                            ("check-dir", Some(at))
                                                if knobs_now.environments_gone
                                                    && at.starts_with(&format!(
                                                        "{DATA_ROOT}/data/envs/"
                                                    )) =>
                                            {
                                                3
                                            }
                                            ("check-dir" | "owns", Some(at)) => match under(at) {
                                                Some(name) if !world.spaces.contains(&name) => 3,
                                                _ => 0,
                                            },
                                            ("remove-owned", _) => {
                                                if let Some((run_h, name, runtime, host)) =
                                                    &knobs_now.appears_during_removal
                                                {
                                                    openseat_exec::podman::rundir::make_socket_dir(
                                                        run_h, name, *runtime, *host,
                                                    )
                                                    .unwrap();
                                                }
                                                0
                                            }
                                            ("pack", Some(tree))
                                                if tree.starts_with(&format!(
                                                    "{DATA_ROOT}/data/runs/"
                                                )) =>
                                            {
                                                let gone = world.runs_removed.iter().any(|r| {
                                                    tree.starts_with(&format!(
                                                        "{DATA_ROOT}/data/runs/{r}/"
                                                    ))
                                                });
                                                fake_pack(&args, &knobs_now, &logs, gone)
                                            }
                                            ("remove", Some(tree))
                                                if *tree == format!("{DATA_ROOT}/data/runs") =>
                                            {
                                                world.runs_removed.insert(args[3].clone());
                                                0
                                            }
                                            ("remove", Some(tree))
                                                if *tree == spaces
                                                    && knobs_now.space_removal_cut.is_some() =>
                                            {
                                                cut_removal(
                                                    &host_of(data_root, tree).join(&args[3]),
                                                    knobs_now.space_removal_cut.unwrap_or(0),
                                                );
                                                1
                                            }
                                            ("remove", Some(tree)) if *tree == spaces => {
                                                if !knobs_now.space_dirs_stay {
                                                    world.spaces.remove(&args[3]);
                                                    let _ = std::fs::remove_dir_all(
                                                        host_of(data_root, tree).join(&args[3]),
                                                    );
                                                }
                                                0
                                            }
                                            _ => 0,
                                        };
                                        let code = knobs_now
                                            .maint_status
                                            .get(&args[1])
                                            .copied()
                                            .unwrap_or(code);
                                        world.alive.get_mut(&id).unwrap().exit_code = code;
                                        if let Some((word, ms)) = &knobs_now.maint_delay {
                                            let (op, holds) =
                                                word.split_once(' ').unwrap_or((word, ""));
                                            let matching = |c: &String| {
                                                c.split(' ').nth(1) == Some(op) && c.contains(holds)
                                            };
                                            let line = args.join(" ");
                                            let nth = world
                                                .maint_started
                                                .iter()
                                                .filter(|c| matching(c))
                                                .count();
                                            if matching(&line) && nth >= knobs_now.maint_delay_from
                                            {
                                                delay = *ms;
                                            }
                                        }
                                    }

                                    if let Some(bundle) = &knobs_now.workloads
                                        && path.ends_with("/start")
                                        && matches!(c.role(), "instance" | "run")
                                    {
                                        let run_root = run_b.parent().unwrap();
                                        let mut child =
                                            run_workload(&id, &c.body, bundle, &logs, run_root);
                                        let pid = rustix::process::Pid::from_child(&child);
                                        world.workloads.insert(id.clone(), pid);
                                        let (ended, id) = (all.clone(), id.clone());
                                        std::thread::spawn(move || {
                                            let code = child.wait().unwrap().code();
                                            let mut world = ended.lock().unwrap();
                                            world.workloads.remove(&id);
                                            if let Some(c) = world.alive.get_mut(&id)
                                                && c.status == "running"
                                            {
                                                c.status = "exited".into();
                                                c.exit_code = code.unwrap_or(137).into();
                                                c.finished_at =
                                                    Some(rfc3339(std::time::SystemTime::now()));
                                            }
                                        });
                                    }

                                    if let Some((_, source)) = no_source {
                                        let why =
                                            format!("statfs {}: no such file", source.display());
                                        let why = json!({"message": why}).to_string().into_bytes();
                                        (500, why, log_to, delay, None, None)
                                    } else if not_running {
                                        (
                                            409,
                                            br#"{"message":"not running"}"#.to_vec(),
                                            log_to,
                                            delay,
                                            None,
                                            None,
                                        )
                                    } else {
                                        (
                                            204,
                                            Vec::new(),
                                            log_to,
                                            delay,
                                            run_log.map(|l| (l, run_id)),
                                            build_end,
                                        )
                                    }
                                }
                            }
                        };
                        // A gate as well: the wait ends at once when a
                        // test takes the delay away.
                        if delay > 0 {
                            let until = std::time::Instant::now() + Duration::from_millis(delay);
                            while std::time::Instant::now() < until
                                && knobs.lock().unwrap().maint_delay.is_some()
                            {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                        // The build step's output and a run's log are
                        // written after the start answered, as a real
                        // container writes them, so that no call waits
                        // for them (a loaded machine wrote 17 MiB past the
                        // call limit). The container ends after that.
                        if log_to.is_some() || ran.is_some() {
                            let (world, knobs_now) = (world.clone(), knobs_now.clone());
                            tokio::spawn(async move {
                                if let Some(log) = log_to
                                    && let Ok(mut out) = tokio::net::UnixStream::connect(&log).await
                                {
                                    let line: &[u8] = b"0123456789abcdef0123456789abcdef\n";
                                    let chunk = line.repeat(2048);
                                    let mut left = knobs_now.build_writes;
                                    while left > 0 {
                                        let n = left.min(chunk.len());
                                        if out.write_all(&chunk[chunk.len() - n..]).await.is_err() {
                                            break;
                                        }
                                        left -= n;
                                    }
                                    let _ = out.shutdown().await;
                                }
                                if let Some((id, code)) = build_end {
                                    let mut world = world.lock().unwrap();
                                    if let Some(c) = world.alive.get_mut(&id)
                                        && c.status == "running"
                                    {
                                        c.status = "exited".into();
                                        c.exit_code = code;
                                    }
                                }
                                // A run's log, then its end as the knob says.
                                if let Some((log, run_id)) = ran {
                                    if let Ok(mut out) = tokio::net::UnixStream::connect(&log).await
                                    {
                                        let _ = out.write_all(&knobs_now.run_writes).await;
                                        let _ = out.shutdown().await;
                                    }
                                    if let (Some(code), Some(id)) = (knobs_now.run_exits, run_id) {
                                        let mut world = world.lock().unwrap();
                                        if let Some(c) = world.alive.get_mut(&id)
                                            && c.status == "running"
                                        {
                                            c.status = "exited".into();
                                            c.exit_code = code;
                                            c.finished_at =
                                                Some(rfc3339(std::time::SystemTime::now()));
                                        }
                                    }
                                }
                            });
                        }
                        (status, out)
                    } else if path.ends_with("/wait") {
                        // An instance's wait answers once it has exited.
                        let deadline = std::time::Instant::now() + Duration::from_secs(30);
                        loop {
                            let found = {
                                let world = world.lock().unwrap();
                                world
                                    .find(&id_of(&path))
                                    .and_then(|id| world.alive.get(&id))
                                    .map(|c| {
                                        (
                                            matches!(
                                                c.role(),
                                                "instance" | "run" | "build" | "selftest"
                                            ) && c.status == "running",
                                            c.exit_code,
                                        )
                                    })
                            };
                            match found {
                                Some((true, _)) if std::time::Instant::now() < deadline => {
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                Some((_, code)) => break (200, code.to_string().into_bytes()),
                                None => break not_found,
                            }
                        }
                    } else if method == "DELETE" {
                        let mut world = world.lock().unwrap();
                        let fails = |id: &str| {
                            knobs_now.delete_fails.as_deref().is_some_and(|prefix| {
                                world
                                    .alive
                                    .get(id)
                                    .is_some_and(|c| c.name.starts_with(prefix))
                            })
                        };
                        match world.find(&id_of(&path)) {
                            Some(id) if fails(&id) => {
                                (500, br#"{"message":"the delete failed"}"#.to_vec())
                            }
                            Some(id) => {
                                world.end_workload(&id);
                                world.alive.remove(&id);
                                // Deleted with force: its processes killed,
                                // and its scope removed once empty.
                                if !knobs_now.scope_outlives {
                                    scope(&id, None, false);
                                }
                                (200, serde_json::to_vec(&json!([{"Id": id}])).unwrap())
                            }
                            None => not_found,
                        }
                    } else {
                        (599, Vec::new())
                    };
                    if let Some((slow, ms)) = &knobs_now.inspect_reply_delay
                        && path.starts_with("/images/")
                        && percent_decode(path.trim_start_matches("/images/")).strip_suffix("/json")
                            == Some(slow.as_str())
                    {
                        tokio::time::sleep(Duration::from_millis(*ms)).await;
                    }
                    if let Some(gate) = held_after {
                        while knobs.lock().unwrap().ops_held.contains(&gate) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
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

    /// The calls with their query, and when each came.
    fn timed(&self) -> Vec<(std::time::Instant, String)> {
        self.world.lock().unwrap().timed.clone()
    }

    /// Removes a tag behind the Hub's back, as `podman untag` would.
    fn untag_behind(&self, id: &str, name: &str) {
        if let Some(tags) = self.world.lock().unwrap().tags.get_mut(id) {
            tags.remove(name);
        }
    }

    /// The tags the Hub added, by image id (4.3-I).
    fn tags(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut tags = self.world.lock().unwrap().tags.clone();
        tags.retain(|_, t| !t.is_empty());
        tags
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
                started_at: None,
                finished_at: None,
            },
        );
        id
    }

    /// A container made from the create body `like`, with another name,
    /// labels and `user`.
    fn plant_as(&self, name: &str, like: &Value, labels: Value, user: &str) -> String {
        let id = self.plant(name, labels.clone(), "running");
        let mut body = like.clone();
        body["name"] = json!(name);
        body["labels"] = labels;
        body["user"] = json!(user);
        self.world.lock().unwrap().alive.get_mut(&id).unwrap().body = body;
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

    /// Podman's state of the container is lost, as after a restart of
    /// the host: a container that ran is reported `created` again.
    fn forget_state(&self, name: &str) {
        let mut world = self.world.lock().unwrap();
        let id = world.find(name).unwrap();
        world.alive.get_mut(&id).unwrap().status = "created".into();
    }

    fn id_of(&self, name: &str) -> Option<String> {
        self.world.lock().unwrap().find(name)
    }

    /// The status Podman reports for the container `id`, if it is there.
    fn status_of(&self, id: &str) -> Option<String> {
        self.world
            .lock()
            .unwrap()
            .alive
            .get(id)
            .map(|c| c.status.clone())
    }

    /// Removes a container as another party would.
    fn remove(&self, name: &str) {
        let mut world = self.world.lock().unwrap();
        let id = world.find(name).unwrap();
        world.alive.remove(&id);
    }
}

// ---------------------------------------------------------------------
// The host under a temporary directory

/// The address rules `systemctl show` gives, by unit and property.
type Props = Arc<Mutex<BTreeMap<(String, &'static str), String>>>;

/// What `kill(pid, 0)` answers for a pid, where the test says; elsewhere
/// it follows the fake `/proc`.
type Signals = Arc<Mutex<BTreeMap<i32, Presence>>>;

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
    /// The host's addresses cannot be read.
    unreadable: Arc<std::sync::atomic::AtomicBool>,
    bundle: PathBuf,
    signals: Signals,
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
        (
            (format!("user@{uid}.service"), "ControlGroup"),
            format!("/user.slice/user-{uid}.slice/user@{uid}.service"),
        ),
        (
            (
                format!("user@{uid}.service"),
                "ExecMainStartTimestampMonotonic",
            ),
            "5000000".into(),
        ),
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
        std::fs::write(r.join("if_inet6"), "").unwrap();
        std::fs::create_dir_all(r.join("proc")).unwrap();
        // The runtime user's slice accounts swap; its manager's cgroup
        // counts the kills for memory.
        let slice = r.join(format!("cgroup/user.slice/user-{}.slice", me()));
        std::fs::create_dir_all(&slice).unwrap();
        std::fs::write(slice.join("memory.swap.max"), "max\n").unwrap();
        let manager = r
            .join("cgroup")
            .join(manager_cgroup().trim_start_matches('/'));
        std::fs::create_dir_all(&manager).unwrap();
        std::fs::write(manager.join("memory.events"), "oom 0\noom_kill 0\n").unwrap();
        std::fs::write(r.join("boot_id"), "0b7c3f5e-0000-4000-8000-000000000001\n").unwrap();
        // The live probe's conmon, the runtime user's (this test's user).
        stat(&r.join("proc"), PROBE_CONMON, "conmon", 3);
        std::fs::create_dir(r.join("hub-data")).unwrap();
        let signals: Signals = Arc::new(Mutex::new(BTreeMap::new()));
        let (answers, proc_seen) = (signals.clone(), r.join("proc"));
        let runtime = (me(), my_gid());
        let props: Props = Arc::new(Mutex::new(rules(runtime.0, "192.0.2.7/32")));
        let shown = props.clone();
        let addresses = Arc::new(Mutex::new(vec![
            "127.0.0.1".parse().unwrap(),
            "192.0.2.7".parse().unwrap(),
        ]));
        let listed = addresses.clone();
        let unreadable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unreadable_now = unreadable.clone();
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
            boot_id: r.join("boot_id"),
            signal: Arc::new(move |pid| {
                if let Some(answer) = answers.lock().unwrap().get(&pid) {
                    return *answer;
                }
                if proc_seen.join(pid.to_string()).exists() {
                    Presence::There
                } else {
                    Presence::NoSuch
                }
            }),
            selinux_enforce: r.join("selinux-enforce"),
            route: r.join("route"),
            if_inet6: r.join("if_inet6"),
            show: Arc::new(move |unit, property| {
                let found = shown
                    .lock()
                    .unwrap()
                    .get(&(unit, property))
                    .cloned()
                    .unwrap_or_default();
                Box::pin(async move { Ok(found) })
            }),
            addresses: Arc::new(move || {
                if unreadable_now.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("the test made them unreadable".into());
                }
                Ok(listed.lock().unwrap().clone())
            }),
            // The documentation address stands for the host's own: its
            // listener is opened on the loopback, which the fake runs
            // nothing against.
            walk_waits: (Duration::from_millis(300), Duration::from_secs(20)),
            looks: openseat_types::shared::volumes::Looks::new(Duration::from_millis(400)),
            listen: Arc::new(|a| {
                let at = if a == "192.0.2.7".parse::<IpAddr>().unwrap() {
                    "127.0.0.1".parse().unwrap()
                } else {
                    a
                };
                std::net::TcpListener::bind((at, 0))
            }),
            gate_wait: openseat_exec::podman::GATE_WAIT,
            proofs_wait: Duration::from_secs(5),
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
                rust: Vec::new(),
                tools: BTreeMap::new(),
                r_platform: None,
            }],
            layout,
            bundle_limits: openseat_shim::Limits {
                max_bytes: 1 << 20,
                max_entries: 100,
                max_depth: 16,
            },
            keys_dir: r.join("keys"),
            observe: false,
            builds: openseat_exec::env::BuildSettings {
                backend: "podman".into(),
                ..openseat_exec::env::BuildSettings::default()
            },
            slots: openseat_exec::env::BuildSlots::new(2),
            build_limits: openseat_exec::podman::kind::build_limits(
                &openseat_types::config::BuildsConfig::default(),
            ),
            output_limits: openseat_exec::runs::OutputLimits {
                size: 1 << 20,
                files: 100,
            },
            // Small, so that the cut is shown quickly (C139(3)).
            run_log_limit: 1 << 20,
        };
        let bundle = r.join("bundle");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("app.py"), "print('hello')\n").unwrap();
        let fake = Fake::start(
            &settings.podman.socket,
            trees.logs.clone(),
            r.join("cgroup"),
            trees.run_b.clone(),
        );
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
            unreadable,
            bundle,
            signals,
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
            BTreeMap::from([(
                "APP_SECRET".to_owned(),
                "secret-of-the-spec-0451".to_owned(),
            )]),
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

    /// An instance's spec in the space `space`.
    fn spec_in(&self, space: SpaceId, network: Network) -> openseat_types::spec::InstanceSpec {
        let mut spec = self.spec(network);
        spec.space_id = space;
        self.records.add_space(space);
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
    // C134(5): the versions, and a digest of what else could change an
    // answer.
    let version = backend.kind_version();
    let inputs = version
        .strip_prefix(&format!("podman 4.9.3; setup {SETUP_VERSION}; inputs "))
        .unwrap_or_else(|| panic!("{version}"));
    assert!(
        inputs.len() == 16 && inputs.bytes().all(|b| b.is_ascii_hexdigit()),
        "{version}"
    );
    let started = place.fake.probes_started();
    for probe in [
        "limits", "userns", "open", "labels", "write", "ids", "cpu", "memory", "fork", "links",
        "net", "sleep", "connect",
    ] {
        assert!(started.iter().any(|p| p == probe), "{probe} in {started:?}");
    }
    // The image's root, the read-only binds and the peer's directory;
    // shaped as a build (C138(7)), the image's root and the peer's; and
    // shaped as a run (C139(2)), the image's root, a read-only tree and the
    // Hub socket directory, in one probe.
    assert_eq!(started.iter().filter(|p| *p == "write").count(), 6);
    // Every source of liveness saw the live probe (C134(1)).
    let note = caps.note.clone().unwrap_or_default();
    assert!(
        note.contains("conmon's entry under /proc, kill(pid, 0), the container's cgroup"),
        "{note}"
    );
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
    // The attempts are kept for `check`, every one refused as it must be.
    let attempts = backend.attempts().unwrap();
    for name in [
        "seccomp-filter",
        "user-namespace",
        "open-1",
        "open-2",
        "read-labels",
        "inspect-labels",
        "write-image",
        "write-bundle",
        "write-environment",
        "own-id",
        "write-other-space",
        "cpu-quota",
        "memory-limit",
        "process-limit",
        "deny-interfaces",
        "allow-reach",
        "run-write-outside",
        "run-log-socket-of-another-space",
    ] {
        let found = attempts
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("no attempt {name}: {attempts:?}"));
        assert_eq!(
            found.outcome,
            openseat_types::helper_protocol::ProbeOutcome::Refused,
            "{found:?}"
        );
    }
}

/// [C139(2)] The runs' column: the probes shaped as a run decide
/// `fs_isolation` and `peer_isolation` (`Tested`), the others are the
/// instances' reused by name (`Derived`, saying so), and `resource_limits`
/// is `Partial`, naming the unbounded trees. A run that writes into the
/// Hub socket directory, or reaches another space's log socket, makes the
/// runs' column missing and leaves the instances' as it was. Mutation
/// caught: the runs' column copied from the instances'.
#[tokio::test]
async fn the_runs_have_probes_of_their_own() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let caps = place.backend().establish().await.unwrap();
    for report in &caps.protections {
        match report.protection {
            Protection::FsIsolation | Protection::PeerIsolation => {
                assert_eq!(report.runs, Established::Tested, "{report:?}");
            }
            Protection::SurvivesHubRestart => {
                assert!(
                    matches!(report.runs, Established::Derived { .. }),
                    "{report:?}"
                );
            }
            _ => match &report.runs {
                Established::Derived { from } => assert!(
                    from.contains(openseat_exec::podman::establish::RUNS_AS_INSTANCES),
                    "{report:?}"
                ),
                other => panic!("{:?}: {other:?}", report.protection),
            },
        }
    }
    for (knob, protection, attempt) in [
        (
            "socket",
            Protection::PeerIsolation,
            "run-log-socket-of-another-space",
        ),
        ("write", Protection::FsIsolation, "run-write-outside"),
    ] {
        let place = Place::new();
        place.fake.set(|k| {
            if knob == "socket" {
                k.run_socket_reached = true;
            } else {
                k.run_writes_outside = true;
            }
        });
        let backend = place.backend();
        let caps = backend.establish().await.unwrap();
        let report = caps
            .protections
            .iter()
            .find(|r| r.protection == protection)
            .unwrap();
        assert_eq!(report.instances, Established::Tested, "{report:?}");
        assert_eq!(report.builds, Established::Tested, "{report:?}");
        match &report.runs {
            Established::Missing { reason } => assert!(reason.contains(attempt), "{reason}"),
            other => panic!("{knob}: {other:?}"),
        }
        assert!(
            caps.missing_for(&[protection], openseat_exec::Work::Runs)
                .contains(&protection),
            "{knob}"
        );
        assert!(
            caps.missing_for(&[protection], openseat_exec::Work::Instances)
                .is_empty(),
            "{knob}"
        );
    }
}

/// [4.3-G] The builds' protections come from probes shaped as a build
/// (C138(7)): run as an id of `build_uids`, without network, with a
/// directory of sockets of the Hub's mounted read-only; among them a
/// direct connection outside, which must fail while the build's socket is
/// reached. A reached outside makes the builds' `network_policy` missing,
/// the instances' unchanged; a socket not reached leaves it pending.
/// Mutation caught: the builds' reports derived from the instances'
/// (`builds_of`), or the build probes run in the instances' shape.
#[tokio::test]
async fn the_builds_have_probes_of_their_own() {
    if as_root() {
        return;
    }
    use openseat_types::helper_protocol::{ProbeOutcome, ProbeScope};
    let place = Place::new();
    let backend = place.backend();
    let caps = backend.establish().await.unwrap();
    for report in &caps.protections {
        if report.protection == Protection::SurvivesHubRestart {
            assert!(matches!(report.builds, Established::Derived { .. }));
        } else {
            assert_eq!(report.builds, Established::Tested, "{report:?}");
        }
    }
    let attempts = backend.attempts().unwrap();
    for name in [
        "build-seccomp-filter",
        "build-write-image",
        "build-own-id",
        "build-write-other-space",
        "build-cpu-quota",
        "build-memory-limit",
        "build-process-limit",
        "build-deny-interfaces",
        "build-outside",
        "build-relay",
    ] {
        let found = attempts
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("no attempt {name}: {attempts:?}"));
        assert_eq!(found.scope, ProbeScope::Builds, "{found:?}");
        assert_eq!(found.outcome, ProbeOutcome::Refused, "{found:?}");
    }
    // Their containers: the first id of `build_uids`, no network, the
    // sockets' directory read-only; `connect` given the socket.
    let (first, _) = place.settings.podman.build_uids;
    let shaped: Vec<Value> = place
        .fake
        .bodies()
        .into_iter()
        .filter(|b| b["user"] == format!("{first}:{first}"))
        .collect();
    assert!(shaped.len() >= 10, "{}", shaped.len());
    for body in &shaped {
        assert_eq!(body["netns"]["nsmode"], "none");
        let sockets = body["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| {
                m["destination"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{RUN_ROOT}/b/"))
            })
            .unwrap_or_else(|| panic!("{body}"));
        assert!(
            sockets["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "ro")
        );
    }
    let connect = shaped
        .iter()
        .find(|b| b["command"][3] == "connect")
        .unwrap();
    assert!(
        connect["command"][4].as_str().unwrap().ends_with("/p"),
        "{connect}"
    );
    // The outside: the host's listener and the metadata addresses.
    let outside = shaped.iter().find(|b| b["command"][3] == "net").unwrap();
    assert!(outside.to_string().contains("169.254.169.254"), "{outside}");
    // Nothing of theirs is left.
    assert!(
        std::fs::read_dir(&place.trees.run_b)
            .unwrap()
            .next()
            .is_none()
    );

    // A build reaches the outside directly: the builds' network policy
    // is missing, the instances' is not.
    let place = Place::new();
    place.fake.set(|k| k.outside_reaches = true);
    let caps = place.backend().establish().await.unwrap();
    let net = caps
        .protections
        .iter()
        .find(|r| r.protection == Protection::NetworkPolicy)
        .unwrap();
    assert!(matches!(net.builds, Established::Missing { .. }), "{net:?}");
    assert_eq!(net.instances, Established::Tested);

    // The socket is not reached: pending, not tested.
    let place = Place::new();
    place.fake.set(|k| k.relay_unreached = true);
    let caps = place.backend().establish().await.unwrap();
    let net = caps
        .protections
        .iter()
        .find(|r| r.protection == Protection::NetworkPolicy)
        .unwrap();
    assert!(matches!(net.builds, Established::Pending { .. }), "{net:?}");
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
    // [C140(1)] A record of C139, whose runs' `resource_limits` was
    // `partial` for the runs' trees, is decided again, not taken (and so
    // runs are not refused for ever by it).
    let mut old = last.clone();
    for r in &mut old.capabilities.protections {
        if r.protection == Protection::ResourceLimits {
            r.runs = Established::Partial {
                limit: "the runs' trees are not bounded".into(),
            };
        }
    }
    assert!(place.backend().establish_needed(Some(old)).await);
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

/// DL-18: on a host of set-up 1 everything works as before but volumes, and
/// the backend says so once, with the command. A set-up run since counts
/// for volumes at once; a version this release does not know refuses the
/// backend. Mutations caught: the version compared for equality; the note
/// left out; a note at each establishment.
#[tokio::test]
async fn a_host_of_set_up_1_goes_on_without_volumes() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    let record = place.root.path().join("etc/podman-setup");
    // Volumes outside the data directory, as the set-up makes the place.
    let volumes = place.root.path().canonicalize().unwrap().join("volumes");
    place.settings.layout = place.settings.layout.clone().with_volumes_dir(&volumes);
    let root = volumes.join("podman").join(&place.settings.name);
    std::fs::create_dir_all(&root).unwrap();
    mode(&root, 0o700);

    std::fs::write(&record, "1\n").unwrap();
    let backend = place.backend();
    let caps = backend.establish().await.unwrap();
    for protection in &caps.protections {
        assert!(protection.instances.is_present(), "{protection:?}");
    }
    assert_eq!(caps.warning, None);
    assert!(backend.kind_version().contains("; setup 1; "));
    let again = backend.establish().await.unwrap();
    for caps in [&caps, &again] {
        let note = caps.note.clone().unwrap_or_default();
        assert_eq!(note.matches("version 1").count(), 1, "{note}");
        assert_eq!(note.matches(PRINT_SETUP).count(), 1, "{note}");
    }
    let support = backend.volume_support().await;
    assert!(!support.volumes);
    let reason = support.reason.unwrap();
    assert!(reason.contains(PRINT_SETUP), "{reason}");
    // The record of an establishment on version 1 is taken as before.
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: backend.kind_version(),
        capabilities: again,
    };
    assert!(!place.backend().establish_needed(Some(last)).await);

    // Version 2, without a restart of the Hub.
    std::fs::write(&record, "2\n").unwrap();
    let support = backend.volume_support().await;
    assert!(support.volumes, "{support:?}");
    let note = place
        .backend()
        .establish()
        .await
        .unwrap()
        .note
        .unwrap_or_default();
    assert!(!note.contains("volumes"), "{note}");

    // The default place (DL-19): said, and nothing else changes.
    let data = place.settings.layout.data_dir().join("volumes");
    place.settings.layout = place.settings.layout.clone().with_volumes_dir(data);
    let caps = place.backend().establish().await.unwrap();
    let note = caps.note.unwrap_or_default();
    assert_eq!(note.matches("storage.volumes_dir").count(), 2, "{note}");

    for version in ["0", "3"] {
        std::fs::write(&record, format!("{version}\n")).unwrap();
        let e = place.backend().establish().await.unwrap_err();
        assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
        assert!(e.message.contains(&format!("version {version}")), "{e}");
    }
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
    assert!(!body.to_string().contains("secret-of-the-spec-0451"));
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
    // The scope, where Podman reports it, still holds a process after the
    // delete with force.
    place.fake.set(|k| k.scope_outlives = true);
    let events = place
        .host
        .cgroup_root
        .join(scope_of(&id).trim_start_matches('/'))
        .join("cgroup.events");
    assert!(
        std::fs::read_to_string(&events)
            .unwrap()
            .contains("populated 1")
    );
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
    place.fake.set(|k| k.scope_outlives = false);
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
    // Deleted with force, its scope is removed: lost at once (the scope was
    // seen at its path, and its parent is read without it).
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
    // C137(2): the mark makes the kind look again. conmon alive: kept,
    // nothing deleted.
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    let name = container_name(&spec.instance_id);
    let id = place.fake.id_of(&name).unwrap();
    assert!(
        !place
            .fake
            .calls()
            .iter()
            .any(|c| c.starts_with("DELETE") && (c.contains(&id) || c.contains(&name)))
    );
    // Marked again, and its conmon cannot be told: busy, nothing deleted.
    place.peer_started(300);
    backend.housekeeping().await.unwrap();
    std::fs::remove_dir_all(place.host.proc_root.join(CONMON.to_string())).unwrap();
    place
        .signals
        .lock()
        .unwrap()
        .insert(i32::try_from(CONMON).unwrap(), Presence::Unknown);
    let e = backend.status(&instance).await.unwrap_err();
    assert!(e.message.contains("cannot be told"), "{e}");
    assert!(place.fake.id_of(&name).is_some());
    // Seen gone: deleted with force; its scope is gone, so it is lost.
    place
        .signals
        .lock()
        .unwrap()
        .insert(i32::try_from(CONMON).unwrap(), Presence::NoSuch);
    assert_eq!(
        backend.status(&instance).await.unwrap(),
        Status::Exited {
            code: None,
            reason: ExitReason::Lost
        }
    );
    assert!(place.fake.id_of(&name).is_none());
}

/// [C137(2), F2 of the second review of 4.3-F] A container the kind
/// deleted with force is noted with its scope in the Hub's own data
/// directory, so that a Hub restarted meanwhile does not take Podman's
/// "not found" for a loss while the scope still holds a process. The
/// workload's runtime directory holds no part of it: emptied, the note
/// still decides. Mutations caught: no note (the second object then
/// answers lost at once), or the note in the runtime directory (emptying
/// it removes the note).
#[tokio::test]
async fn a_force_deleted_container_is_decided_by_its_scope_after_a_restart() {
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
    place.fake.set(|k| k.scope_outlives = true);
    std::fs::remove_dir_all(place.host.proc_root.join(CONMON.to_string())).unwrap();
    assert!(backend.status(&instance).await.is_err());
    assert!(place.fake.id_of(&name).is_none(), "deleted with force");
    // The workload empties its runtime directory, as it may.
    for entry in std::fs::read_dir(place.instance_dir(&spec)).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    // The Hub restarts: a second object, with nothing in memory.
    let second = established(&place).await;
    let e = second.status(&instance).await.unwrap_err();
    assert!(e.message.contains("scope is not empty"), "{e}");
    // The housekeeping keeps the runtime directory and the note meanwhile.
    second.housekeeping().await.unwrap();
    assert!(place.instance_dir(&spec).exists());
    let notes = place
        .settings
        .layout
        .data_dir()
        .join(openseat_exec::podman::rundir::DELETED_DIR);
    let note = notes.join(spec.instance_id.as_str());
    assert!(note.exists());
    // A note with a second link is not the Hub's alone: refused, never
    // taken as none.
    std::fs::hard_link(&note, notes.join("other")).unwrap();
    let e = second.status(&instance).await.unwrap_err();
    assert!(e.message.contains("cannot be read"), "{e}");
    std::fs::remove_file(notes.join("other")).unwrap();
    // Empty: lost.
    let events = place
        .host
        .cgroup_root
        .join(scope_of(&id).trim_start_matches('/'))
        .join("cgroup.events");
    std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
    assert_eq!(
        second.status(&instance).await.unwrap(),
        Status::Exited {
            code: None,
            reason: ExitReason::Lost
        }
    );
    // Then the housekeeping removes the runtime directory and the note.
    second.housekeeping().await.unwrap();
    assert!(!place.instance_dir(&spec).exists());
    assert!(!note.exists());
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
        moved_deadline: false,
        tree_limit: None,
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
    // ... and named (C134(2)).
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("openseat-other"), "{note}");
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

/// A start whose environment is not in the runtime user's trees fails when
/// Podman mounts it. The kind then looks, and says so with a code of its
/// own: no crash of an instance, and a run that was not started. A failure
/// for another reason keeps its own words.
#[tokio::test]
async fn a_start_without_its_environment_says_so() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let env = place.settings.layout.environment(&"a".repeat(64));
    let mut spec = place.spec(Network::Deny);
    spec.env_path = env.clone();
    let mut run = run_spec(&place, &["/bin/true"]);
    run.env_path = Some(env);
    place.fake.set(|k| k.environments_gone = true);
    let e = backend.start(spec.clone()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendEnvironmentMissing, "{e}");
    assert!(openseat_exec::error::start_failed_without_crash(&e), "{e}");
    assert!(!e.message.contains('/'), "no path: {e}");
    let e = backend.start_run(run.clone()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendEnvironmentMissing, "{e}");
    assert!(openseat_exec::error::refused_before_start(&e), "{e}");
    // Maintenance cannot say: what Podman said stands.
    place.fake.set(|k| {
        k.maint_status.insert("check-dir".into(), 1);
    });
    let mut other = spec.clone();
    other.instance_id = openseat_types::id::InstanceId::new();
    let e = backend.start(other).await.unwrap_err();
    assert_ne!(e.code, ErrorCode::BackendEnvironmentMissing, "{e}");
    // There again: the next start goes on.
    place.fake.set(|k| {
        k.maint_status.clear();
        k.environments_gone = false;
    });
    spec.instance_id = openseat_types::id::InstanceId::new();
    backend.start(spec).await.unwrap();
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
    // Another installation's container of the same space is not this
    // Hub's: never touched, and the space is not removed while it is
    // there (C134(2)); everything of this Hub's is removed meanwhile.
    place.fake.plant(
        "openseat-elsewhere",
        json!({HUB_LABEL: "hub-other", SPACE_LABEL: space.to_string(), ROLE_LABEL: "instance"}),
        "running",
    );
    let e = backend.remove_space(space).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("openseat-elsewhere"), "{e}");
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
    // Gone: the removal succeeds.
    place.fake.remove("openseat-elsewhere");
    backend.remove_space(space).await.unwrap();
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

// ---------------------------------------------------------------------
// The first review's fixes (C134)

/// [C134(1), C134(9)] The Hub's unit as packaged: `ProtectProc=invisible`
/// hides conmon's entry under `/proc`, and signal 0 and the cgroup still
/// see it. A Hub that starts with a live instance (the record taken)
/// tests its sources on that instance and deletes nothing at its first
/// status check; with signal 0 unknown too, the cgroup alone decides
/// nothing is gone. Mutation caught: a conmon not found under `/proc`
/// taken as gone (the instance is then deleted with force).
#[tokio::test]
async fn the_packaged_unit_with_a_live_instance_deletes_nothing() {
    if as_root() {
        return;
    }
    let place = Place::new();
    // The Hub sees no process of the runtime user's under /proc.
    std::fs::remove_dir_all(place.host.proc_root.join(PROBE_CONMON.to_string())).unwrap();
    place.signals.lock().unwrap().extend([
        (PROBE_CONMON as i32, Presence::There),
        (CONMON as i32, Presence::There),
    ]);
    let first = place.backend();
    let caps = first.establish().await.unwrap();
    let note = caps.note.clone().unwrap_or_default();
    assert!(
        note.contains("decided from: kill(pid, 0), the container's cgroup"),
        "{note}"
    );
    let spec = place.spec(Network::Deny);
    let instance = InstanceRef::new(spec.instance_id.clone());
    let name = container_name(&spec.instance_id);
    first.start(spec.clone()).await.unwrap();
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    assert_eq!(first.status(&instance).await.unwrap(), Status::Running);
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: first.kind_version(),
        capabilities: caps,
    };
    drop(first);
    // The Hub restarts with the instance running: the record is taken.
    let second = place.backend();
    assert!(!second.establish_needed(Some(last.clone())).await);
    let started = place.fake.probes_started().len();
    let caps = second.establish().await.unwrap();
    assert_eq!(place.fake.probes_started().len(), started);
    assert!(
        caps.note
            .unwrap_or_default()
            .contains("decided from: kill(pid, 0), the container's cgroup")
    );
    assert_eq!(second.status(&instance).await.unwrap(), Status::Running);
    // Signal 0 answers nothing it can be sure of: still nothing is gone.
    place
        .signals
        .lock()
        .unwrap()
        .insert(CONMON as i32, Presence::Unknown);
    assert_eq!(second.status(&instance).await.unwrap(), Status::Running);
    assert!(place.fake.id_of(&name).is_some());
    assert!(
        !place
            .fake
            .calls()
            .iter()
            .any(|c| c.starts_with("DELETE") && c.contains(&place.fake.id_of(&name).unwrap())),
        "{:?}",
        place.fake.calls()
    );
    assert_eq!(second.list().await.unwrap().len(), 1);
}

/// [C134(1)] No source of liveness sees the live probe: the kind refuses
/// to start and names the settings of the Hub's unit that hide them.
/// Mutation caught: establishment that does not test the sources (it then
/// succeeds).
#[tokio::test]
async fn a_hub_that_sees_no_source_of_liveness_is_refused() {
    if as_root() {
        return;
    }
    let place = Place::new();
    std::fs::remove_dir_all(place.host.proc_root.join(PROBE_CONMON.to_string())).unwrap();
    place
        .signals
        .lock()
        .unwrap()
        .insert(PROBE_CONMON as i32, Presence::NoSuch);
    place.fake.set(|k| k.scopes_hidden = true);
    let backend = place.backend();
    let e = backend.establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    for setting in ["ProtectProc", "PrivatePIDs", "ProtectControlGroups"] {
        assert!(e.message.contains(setting), "{setting}: {e}");
    }
    // The live probe was deleted.
    assert!(
        !place
            .fake
            .alive_names()
            .iter()
            .any(|n| n.starts_with("openseat-probe-"))
    );
    // One source is enough: the cgroup alone.
    place.fake.set(|k| k.scopes_hidden = false);
    let backend = place.backend();
    let caps = backend.establish().await.unwrap();
    assert!(
        caps.note
            .unwrap_or_default()
            .contains("decided from: the container's cgroup"),
    );
}

/// [C134(1)] A Hub that took its record, with nothing running, tests its
/// sources of liveness at the next start. A run that has ended when its
/// start answers proves nothing: Podman names no conmon pid and no cgroup
/// for an ended container. Before the fix the kind tested the sources on
/// it, found none, failed the run's start (recorded lost) and refused
/// every start after it; seen on the hosted aarch64 job with a run that
/// exits at once. Now the sources stay untested, and the next start tests
/// them on a container that runs, waiting within a bound for the conmon
/// pid and the cgroup Podman fills late. Mutations caught: the sources
/// tested on an ended container (the first run fails), and no wait for
/// late proofs (the second run fails and the backend refuses).
#[tokio::test]
async fn the_sources_are_tested_only_on_a_container_that_runs() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let first = place.backend();
    let caps = first.establish().await.unwrap();
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: first.kind_version(),
        capabilities: caps,
    };
    drop(first);
    let second = place.backend();
    assert!(!second.establish_needed(Some(last)).await);
    let caps = second.establish().await.unwrap();
    let note = caps.note.unwrap_or_default();
    assert!(!note.contains("decided from"), "untested yet: {note}");

    // A run that has ended when its start answers.
    place.fake.set(|k| {
        k.run_ended_at_start = true;
        k.run_exits = Some(1);
    });
    let ended = run_spec(&place, &["/bin/sh", "-c", "exit 1"]);
    second
        .start_run(ended.clone())
        .await
        .expect("a run that ended at once proves nothing and is not refused");
    let note = second.capabilities().note.unwrap_or_default();
    assert!(!note.contains("decided from"), "still untested: {note}");

    // A run that runs, whose proofs Podman names only at the third look.
    place.fake.set(|k| {
        k.run_ended_at_start = false;
        k.run_exits = None;
        k.proofs_late = 2;
    });
    let running = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    second
        .start_run(running.clone())
        .await
        .expect("the proofs named late are waited for");
    let note = second.capabilities().note.unwrap_or_default();
    assert!(
        note.contains("decided from: ") && note.contains("the container's cgroup"),
        "tested on the running run: {note}"
    );
    // The backend goes on starting.
    let more = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    second.start_run(more).await.unwrap();
}

/// A backend that took its record, with nothing running: its sources of
/// liveness are untested until a start tests them.
async fn untested(place: &Place) -> PodmanBackend {
    untested_with_record(place).await.0
}

/// [`untested`], with the record it took.
async fn untested_with_record(place: &Place) -> (PodmanBackend, LastEstablished) {
    let first = place.backend();
    let caps = first.establish().await.unwrap();
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: first.kind_version(),
        capabilities: caps,
    };
    drop(first);
    let backend = from_record(place, &last).await;
    assert!(backend.runtime_refusal().is_none());
    (backend, last)
}

/// A backend of a Hub that starts and takes the record: nothing is
/// probed, and its sources of liveness are untried.
async fn from_record(place: &Place, last: &LastEstablished) -> PodmanBackend {
    let backend = place.backend();
    untried_again(&backend, last).await;
    backend
}

/// The backend established again from its record: with no instance
/// running, its sources of liveness are untried again.
async fn untried_again(backend: &PodmanBackend, last: &LastEstablished) {
    assert!(!backend.establish_needed(Some(last.clone())).await);
    backend.establish().await.unwrap();
}

/// No source of liveness sees a container from now on.
fn hide_sources(place: &Place) {
    place.fake.set(|k| {
        k.scopes_hidden = true;
        k.run_exits = None;
    });
    place
        .signals
        .lock()
        .unwrap()
        .insert(i32::try_from(CONMON).unwrap(), Presence::NoSuch);
}

/// A backend that refuses its runtime: its record taken with nothing
/// running, and a first run that no source saw, stopped and removed.
async fn refusing(place: &Place) -> PodmanBackend {
    let backend = untested(place).await;
    hide_sources(place);
    let spec = run_spec(place, &["/bin/sh", "-c", "sleep 600"]);
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    let e = backend.start_run(spec).await.unwrap_err();
    assert!(openseat_exec::error::started_and_refused(&e), "{e}");
    backend.remove_run(&run).await.unwrap();
    assert!(backend.runtime_refusal().is_some());
    assert!(!backend.runtime_test());
    backend
}

/// The containers of instances and runs that Podman reports running.
fn running_of(place: &Place) -> Vec<String> {
    place
        .fake
        .alive_names()
        .into_iter()
        .filter(|name| {
            place
                .fake
                .id_of(name)
                .and_then(|id| place.fake.status_of(&id))
                .as_deref()
                == Some("running")
        })
        .collect()
}

/// [C146(4), C148(1), C150(3)] A run whose container was started before
/// the kind refused its runtime has run: the kind stops it and keeps what
/// it made for the Hub, and answers the refusal's own code marked as a
/// run that started and was stopped. The first start at untried sources
/// is their test, and is marked as the test: it uses no attempt of its
/// run. While the refusal stands nothing more starts,
/// refused before anything is made and marked so. Mutations caught: the
/// container deleted at the refusal (the Hub could then not store the end
/// before the removal), the mark missing (the Hub records the run lost
/// and gives it up), the refusal not standing, the standing refusal
/// unmarked.
#[tokio::test]
async fn a_run_whose_runtime_is_refused_after_its_start_is_stopped_and_kept() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = untested(&place).await;
    // No source sees the run's container, which runs on.
    hide_sources(&place);
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    let name = container_name(&spec.instance_id);
    let e = backend.start_run(spec).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(openseat_exec::error::started_and_refused(&e), "{e}");
    // The first start at untried sources is their test (C150(3)).
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
    assert!(!openseat_exec::error::refused_before_start(&e), "{e}");
    assert!(e.message.contains("had started, and was stopped"), "{e}");
    // Stopped, not deleted: the Hub stores the end, then removes it.
    let id = place
        .fake
        .id_of(&name)
        .expect("the run's container is kept");
    assert_ne!(place.fake.status_of(&id).as_deref(), Some("running"));
    assert!(matches!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::Ended { .. }
    ));
    // The refusal stands: nothing more starts, and nothing is made.
    let why = backend.runtime_refusal().expect("the refusal stands");
    assert!(why.contains("starts as a test"), "{why}");
    let containers = place.fake.alive_names().len();
    let other = backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap_err();
    assert_eq!(other.code, ErrorCode::BackendRuntimeRefused, "{other}");
    assert!(
        !openseat_exec::error::started_and_refused(&other),
        "{other}"
    );
    // Made before anything: the run waits for the backend, and an
    // instance's start is no crash (C148(1)).
    assert!(
        openseat_exec::error::refused_before_start(&other),
        "{other}"
    );
    assert!(openseat_exec::error::refused_for_runtime(&other), "{other}");
    let instance = backend.start(place.spec(Network::Deny)).await.unwrap_err();
    assert_eq!(
        instance.code,
        ErrorCode::BackendRuntimeRefused,
        "{instance}"
    );
    assert!(
        openseat_exec::error::refused_before_start(&instance),
        "{instance}"
    );
    assert_eq!(place.fake.alive_names().len(), containers);
    // The Hub removes the stopped run.
    backend.remove_run(&run).await.unwrap();
    assert!(place.fake.id_of(&name).is_none());
}

/// [C149(1)] A refusal of the runtime that is tried again with nothing
/// running stands, however often it is tried: each try starts nothing and
/// lets exactly one start through as the test. A test run that no source
/// sees is stopped and kept for the Hub, marked as the test, and the
/// refusal stands with no further start let through until the next try. A
/// test run that a source sees ends the refusal. Mutations caught: the
/// try withdrawing the refusal (every held start then goes through); a
/// second start let through beside the test; the refusal ended by a test
/// that was not seen.
#[tokio::test]
async fn a_refusal_tried_with_nothing_running_lets_one_start_through_as_the_test() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = refusing(&place).await;
    let containers = place.fake.alive_names().len();
    // Several tries with nothing running: the refusal stands, nothing is
    // started, and one start is offered.
    for _ in 0..3 {
        backend.retry_runtime().await.unwrap();
        assert!(backend.runtime_refusal().is_some());
        assert!(backend.runtime_test());
        assert_eq!(place.fake.alive_names().len(), containers);
    }
    // The test start, which no source sees.
    let test = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let test_run = openseat_exec::RunRef {
        run_id: test.run_id,
        instance_id: test.instance_id.clone(),
    };
    let test_name = container_name(&test.instance_id);
    let e = backend.start_run(test).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
    assert!(openseat_exec::error::started_and_refused(&e), "{e}");
    let id = place.fake.id_of(&test_name).expect("kept for the Hub");
    assert_ne!(place.fake.status_of(&id).as_deref(), Some("running"));
    // The refusal stands, and no second start goes through after the
    // three tries: there was one test, not three.
    assert!(backend.runtime_refusal().is_some());
    assert!(!backend.runtime_test());
    let made = place.fake.alive_names().len();
    let held = backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap_err();
    assert!(openseat_exec::error::refused_for_runtime(&held), "{held}");
    assert_eq!(place.fake.alive_names().len(), made);
    backend.remove_run(&test_run).await.unwrap();
    assert!(running_of(&place).is_empty(), "{:?}", running_of(&place));

    // A source sees again. The refusal still stands until a start is
    // seen: a try with nothing running proves nothing.
    place.fake.set(|k| k.scopes_hidden = false);
    backend.retry_runtime().await.unwrap();
    assert!(backend.runtime_refusal().is_some());
    assert!(backend.runtime_test());
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .expect("the test start is seen");
    assert!(backend.runtime_refusal().is_none());
    assert!(!backend.runtime_test());
    // Runs start again, with no new establishment.
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(backend.runtime_refusal().is_none());
}

/// [C149(1)] While one start is the test of the refusal, every other
/// start is refused before anything is made; a test that ends without a
/// verdict (the run's container ended before it was tested) leaves the
/// refusal and gives the test to the next start. Mutations caught: two
/// starts let through at once; the test lost when it decided nothing (no
/// start could then end the refusal before the next try).
#[tokio::test]
async fn one_start_at_a_time_is_the_test_of_a_refusal() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = Arc::new(refusing(&place).await);
    backend.retry_runtime().await.unwrap();
    // The test start waits for its image's look; another start meanwhile
    // is refused, and makes nothing.
    place
        .fake
        .set(|k| k.inspect_reply_delay = Some((IMAGE_REF.to_owned(), 1200)));
    let test = {
        let (backend, spec) = (
            Arc::clone(&backend),
            run_spec(&place, &["/bin/sh", "-c", "sleep 600"]),
        );
        tokio::spawn(async move { backend.start_run(spec).await })
    };
    let asked = std::time::Instant::now();
    while backend.runtime_test() {
        assert!(asked.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    place.fake.set(|k| k.inspect_reply_delay = None);
    let other = backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap_err();
    assert!(openseat_exec::error::refused_for_runtime(&other), "{other}");
    // A try while the test is under way changes nothing.
    backend.retry_runtime().await.unwrap();
    assert!(!backend.runtime_test());
    // The test's container has ended when its start answers: nothing is
    // decided, the run started, and the next start is the test.
    place.fake.set(|k| {
        k.run_ended_at_start = true;
        k.run_exits = Some(0);
    });
    test.await
        .unwrap()
        .expect("a run that ended at once is not refused");
    assert!(backend.runtime_refusal().is_some());
    assert!(backend.runtime_test());
}

/// [C149(1)] An instance's start that is the test of the refusal and that
/// no source sees is stopped and its container removed; its error says
/// that nothing is left started, so it is no crash of the application. One
/// that a source sees ends the refusal and runs. Mutations caught: the
/// container left running under the refused runtime; the error unmarked
/// (the dispatcher then counts a crash).
#[tokio::test]
async fn an_instance_that_is_the_test_of_a_refusal_is_no_crash_when_unseen() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = refusing(&place).await;
    backend.retry_runtime().await.unwrap();
    let spec = place.spec(Network::Deny);
    let name = container_name(&spec.instance_id);
    let e = backend.start(spec).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(openseat_exec::error::refused_for_runtime(&e), "{e}");
    assert!(openseat_exec::error::refused_before_start(&e), "{e}");
    assert!(e.message.contains("was stopped and removed"), "{e}");
    assert!(place.fake.id_of(&name).is_none(), "the container is gone");
    assert!(backend.runtime_refusal().is_some());
    assert!(!backend.runtime_test());

    place.fake.set(|k| k.scopes_hidden = false);
    backend.retry_runtime().await.unwrap();
    let spec = place.spec(Network::Deny);
    let name = container_name(&spec.instance_id);
    backend.start(spec).await.expect("the test start is seen");
    assert!(backend.runtime_refusal().is_none());
    let id = place.fake.id_of(&name).unwrap();
    assert_eq!(place.fake.status_of(&id).as_deref(), Some("running"));
}

/// [C149(1), C149(3)] With an instance or a run of this Hub running when
/// the refusal is tried, the sources are tested on it and no start is let
/// through as a test: while none sees it, the try fails and the refusal
/// stands; once one sees it, the refusal ends at the try. Mutations
/// caught: a run that runs not tested (the refusal then stood until a new
/// start); the refusal withdrawn though no source saw what runs.
#[tokio::test]
async fn a_refusal_is_tried_on_what_runs() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = untested(&place).await;
    // No source sees a container. A run whose look fails while it is
    // tested runs on, untested.
    hide_sources(&place);
    place.fake.set(|k| {
        k.proofs_late = 1;
        k.running_run_inspects = 0;
        k.run_inspect_fails_at = 2;
    });
    let kept = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let kept_name = container_name(&kept.instance_id);
    backend.start_run(kept).await.unwrap();
    assert!(backend.runtime_refusal().is_none());
    place.fake.set(|k| k.run_inspect_fails_at = 0);
    // The next run is tested, and no source sees it: the refusal.
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    let e = backend.start_run(spec).await.unwrap_err();
    assert!(openseat_exec::error::started_and_refused(&e), "{e}");
    backend.remove_run(&run).await.unwrap();
    assert_eq!(running_of(&place), std::slice::from_ref(&kept_name));
    // Tried on the run that runs: not seen, so the refusal stands, and no
    // start is offered as a test.
    let e = backend.retry_runtime().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(backend.runtime_refusal().is_some());
    assert!(!backend.runtime_test());
    // Its conmon is seen: the refusal ends at the try, on the run that
    // runs.
    place
        .signals
        .lock()
        .unwrap()
        .insert(i32::try_from(CONMON).unwrap(), Presence::There);
    backend.retry_runtime().await.unwrap();
    assert!(backend.runtime_refusal().is_none());
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("decided from: "), "{note}");
    assert_eq!(running_of(&place), [kept_name]);
}

/// Waits until `done`, as long as a loaded machine may need.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let asked = std::time::Instant::now();
    while !done() {
        assert!(asked.elapsed() < Duration::from_secs(20), "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A place whose calls of the API have 30 seconds: for a test that holds
/// a call at a gate, so that no step of it depends on the call's limit.
fn patient() -> Place {
    let mut place = Place::new();
    place.settings.podman.api_timeout = openseat_types::units::Duration::from_secs(30);
    place
}

/// A place whose first start at untried sources can be held for as long
/// as a test needs, by withholding its proofs (`no_proofs_for`): the
/// kind asks for them for 60 seconds here, so that no step of the test
/// has to be over before that wait is.
fn holding() -> Place {
    let mut place = patient();
    place.host.proofs_wait = Duration::from_secs(60);
    place
}

/// Whether Podman reports the container `name` running.
fn runs(place: &Place, name: &str) -> bool {
    place
        .fake
        .id_of(name)
        .and_then(|id| place.fake.status_of(&id))
        .as_deref()
        == Some("running")
}

/// Whether the kind asked Podman for the operation `op` (`init`, `start`,
/// `kill`) on the container `name`, by its id or by its name.
fn asked_to(place: &Place, name: &str, op: &str) -> bool {
    place.fake.id_of(name).is_some_and(|id| {
        let calls = place.fake.calls();
        calls.contains(&format!("POST /containers/{id}/{op}"))
            || calls.contains(&format!("POST /containers/{name}/{op}"))
    })
}

/// [C149(3), C150(3), C151(1)] A start that was already past the gate (a
/// source had seen a container when its container was to be started),
/// and whose container starts after the sources were tried anew and a
/// test start stored that no source sees, is under the refusal too: its
/// container is stopped, and the run is answered as one that started and
/// was stopped (C146(4)), not as the test. The late start is held at a
/// gate of the fake runtime, not by a delay. Mutation caught: the start
/// answered without a look at the stored verdict (its container ran on,
/// and its loss could not be seen).
#[tokio::test]
async fn a_start_that_finds_the_refusal_stored_by_another_is_stopped() {
    if as_root() {
        return;
    }
    let place = patient();
    let (backend, last) = untested_with_record(&place).await;
    let backend = Arc::new(backend);
    // A run is seen: a start is like any other from now on.
    place.fake.set(|k| k.run_exits = None);
    let seen = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let seen_name = container_name(&seen.instance_id);
    backend.start_run(seen).await.unwrap();
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("decided from: "), "{note}");
    hide_sources(&place);
    // The late start passes the gate, and Podman is slow to start its
    // container.
    let late = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let (late_name, late_run) = (
        container_name(&late.instance_id),
        openseat_exec::RunRef {
            run_id: late.run_id,
            instance_id: late.instance_id.clone(),
        },
    );
    place
        .fake
        .set(|k| k.ops_held = vec![format!("start {late_name}")]);
    let starting = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(late).await })
    };
    until("the late start to ask for its container's start", || {
        asked_to(&place, &late_name, "start")
    })
    .await;
    // Meanwhile the sources are untried again, and the next start is
    // their test: it stores that no source sees.
    untried_again(&backend, &last).await;
    let first = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let first_run = openseat_exec::RunRef {
        run_id: first.run_id,
        instance_id: first.instance_id.clone(),
    };
    let e = backend.start_run(first).await.unwrap_err();
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
    assert!(backend.runtime_refusal().is_some());
    backend.remove_run(&first_run).await.unwrap();
    assert!(!starting.is_finished(), "the late start still waits");
    place.fake.set(|k| k.ops_held.clear());
    let e = starting.await.unwrap().unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(openseat_exec::error::started_and_refused(&e), "{e}");
    assert!(!openseat_exec::error::test_start_refused(&e), "{e}");
    assert!(e.message.contains("had started, and was stopped"), "{e}");
    // Stopped and kept for the Hub; only the run that was seen runs.
    let id = place.fake.id_of(&late_name).expect("kept for the Hub");
    assert_ne!(place.fake.status_of(&id).as_deref(), Some("running"));
    assert_eq!(running_of(&place), [seen_name]);
    backend.remove_run(&late_run).await.unwrap();
}

/// [C150(1)] What a test start that no source saw left does not cost
/// its run. The Hub queues the run again and then removes what the start
/// left; when that removal failed, the run's next start, under a new
/// instance id, removes the stopped container and the kind's note first
/// and then starts as the run's first. While the container cannot be
/// removed the start is answered busy, before it made anything, and
/// never that the id is in use. Mutations caught: the note of the
/// earlier try answered as an id in use (the Hub records the run lost);
/// a removal that failed answered as anything but busy.
#[tokio::test]
async fn a_runs_start_removes_what_an_earlier_try_left() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = untested(&place).await;
    hide_sources(&place);
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let earlier = container_name(&spec.instance_id);
    let e = backend.start_run(spec.clone()).await.unwrap_err();
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
    let id = place.fake.id_of(&earlier).expect("kept for the Hub");
    assert_ne!(place.fake.status_of(&id).as_deref(), Some("running"));

    // The Hub's removal failed, and the container cannot be deleted yet:
    // the next start of the run is answered busy, and makes nothing.
    let mut again = spec.clone();
    again.instance_id = openseat_types::id::InstanceId::new();
    place.fake.set(|k| k.delete_fails = Some(earlier.clone()));
    let made = place.fake.alive_names().len();
    let e = backend.start_run(again.clone()).await.unwrap_err();
    assert!(
        matches!(
            openseat_exec::error::Error::of(&e),
            Some(openseat_exec::error::Error::Busy(_))
        ),
        "{e}"
    );
    assert!(e.message.contains("an earlier start of the run"), "{e}");
    assert_eq!(place.fake.alive_names().len(), made);
    assert!(place.fake.id_of(&earlier).is_some());

    // It can be deleted again. The refusal stands, so the start is
    // refused as not started, after it removed what was left.
    place.fake.set(|k| k.delete_fails = None);
    let e = backend.start_run(again.clone()).await.unwrap_err();
    assert!(openseat_exec::error::refused_for_runtime(&e), "{e}");
    assert!(place.fake.id_of(&earlier).is_none(), "removed first");

    // A source sees again: the run starts as the test, as its first
    // start would.
    place.fake.set(|k| k.scopes_hidden = false);
    backend.retry_runtime().await.unwrap();
    let run = openseat_exec::RunRef {
        run_id: again.run_id,
        instance_id: again.instance_id.clone(),
    };
    backend
        .start_run(again.clone())
        .await
        .expect("the run starts");
    assert!(backend.runtime_refusal().is_none());
    assert_eq!(
        running_of(&place),
        [container_name(&again.instance_id)],
        "only the new start runs"
    );
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::Running
    );
    // The same start asked twice is still an id in use.
    let e = backend.start_run(again).await.unwrap_err();
    assert!(e.message.contains("in use"), "{e}");
}

/// [C150(1)] A Hub that stopped after its run's test start was not seen,
/// before it removed what the start left: the next Hub's start of the
/// run removes the stopped container and the note, and the run starts.
/// Mutation caught: the note read as an id in use.
#[tokio::test]
async fn the_next_hub_starts_a_run_whose_test_start_was_left_behind() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let (backend, last) = untested_with_record(&place).await;
    hide_sources(&place);
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let earlier = container_name(&spec.instance_id);
    let e = backend.start_run(spec.clone()).await.unwrap_err();
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
    assert!(place.fake.id_of(&earlier).is_some());
    // The Hub stops here. The next one takes the record; a source sees.
    drop(backend);
    place.fake.set(|k| k.scopes_hidden = false);
    let backend = from_record(&place, &last).await;
    assert!(backend.runtime_refusal().is_none());
    let mut again = spec;
    again.instance_id = openseat_types::id::InstanceId::new();
    backend
        .start_run(again.clone())
        .await
        .expect("the run starts");
    assert!(place.fake.id_of(&earlier).is_none(), "removed first");
    assert_eq!(running_of(&place), [container_name(&again.instance_id)]);
}

/// [C150(3), C151(1)] While the sources of liveness are untried, one
/// container at a time is started and tested, and a start beside it
/// waits just before its own container's start: what comes before is
/// made beside the first. When the first is not seen, the second is
/// refused, marked as one that left nothing started, and its container,
/// never started, is deleted: its run waits, and is not stopped and
/// charged. When the first is seen, the second starts like any other.
/// The first is held by its proofs, which the fake runtime withholds
/// until the test lets them show. Mutations caught: the second start let
/// through beside the first (it is then stopped, and its run has used an
/// attempt); the second refused though the first was seen; the gate
/// taken before the start prepared anything.
#[tokio::test]
async fn a_start_beside_the_test_of_untried_sources_waits_for_it() {
    if as_root() {
        return;
    }
    for hidden in [true, false] {
        let place = holding();
        let backend = Arc::new(untested(&place).await);
        if hidden {
            hide_sources(&place);
        } else {
            place.fake.set(|k| k.run_exits = None);
        }
        // The first start's container runs, and is being tested.
        let first_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
        let first_name = container_name(&first_spec.instance_id);
        place
            .fake
            .set(|k| k.no_proofs_for = vec![first_name.clone()]);
        let first = {
            let backend = Arc::clone(&backend);
            tokio::spawn(async move { backend.start_run(first_spec).await })
        };
        until("the first container to run", || runs(&place, &first_name)).await;
        // The second start makes its container beside the first, and
        // waits before it starts it.
        let second_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
        let second_name = container_name(&second_spec.instance_id);
        let second = {
            let backend = Arc::clone(&backend);
            tokio::spawn(async move { backend.start_run(second_spec).await })
        };
        until("the second container to be made", || {
            asked_to(&place, &second_name, "init")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!second.is_finished(), "the second start waits");
        assert!(
            !asked_to(&place, &second_name, "start"),
            "its container is not started beside the test"
        );
        // The first container's proofs show: the verdict.
        place.fake.set(|k| k.no_proofs_for.clear());
        let first = first.await.unwrap();
        let second = second.await.unwrap();
        if hidden {
            let e = first.unwrap_err();
            assert!(openseat_exec::error::test_start_refused(&e), "{e}");
            let e = second.unwrap_err();
            assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
            assert!(openseat_exec::error::refused_for_runtime(&e), "{e}");
            assert!(openseat_exec::error::refused_before_start(&e), "{e}");
            assert!(!openseat_exec::error::started_and_refused(&e), "{e}");
            assert!(place.fake.id_of(&second_name).is_none(), "nothing left");
            assert!(running_of(&place).is_empty(), "{:?}", running_of(&place));
        } else {
            first.expect("the test start is seen");
            second.expect("the start that waited goes on");
            assert!(backend.runtime_refusal().is_none());
            assert_eq!(running_of(&place).len(), 2);
        }
    }
}

/// [C150(3)] A test of untried sources that decides nothing (its
/// container ended before it was tested) leaves them untried: the start
/// that waited is the next test. Mutation caught: the start that waited
/// never woken, or let through untested.
#[tokio::test]
async fn a_start_that_waited_is_the_next_test_of_untried_sources() {
    if as_root() {
        return;
    }
    let place = holding();
    let backend = Arc::new(untested(&place).await);
    place.fake.set(|k| k.run_exits = None);
    let first_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let first_name = container_name(&first_spec.instance_id);
    place
        .fake
        .set(|k| k.no_proofs_for = vec![first_name.clone()]);
    let first = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(first_spec).await })
    };
    until("the first container to run", || runs(&place, &first_name)).await;
    let second_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let second_name = container_name(&second_spec.instance_id);
    let second = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(second_spec).await })
    };
    until("the second container to be made", || {
        asked_to(&place, &second_name, "init")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!second.is_finished(), "the second start waits");
    // The first container ends before it was tested: nothing is decided.
    place.fake.end(&first_name, 0);
    first
        .await
        .unwrap()
        .expect("a run that ended at once has started");
    // The second start's container is started, and tested.
    second.await.unwrap().expect("the next test is seen");
    assert!(runs(&place, &second_name));
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("decided from: "), "{note}");
}

/// [C151(2)] The wait before a container's start is bounded. A run and
/// an instance that waited that long for the test of untried sources are
/// refused with the kind's refusal of its runtime, marked as one that
/// left nothing started: the container each had made is deleted, a run
/// so answered waits again with its attempt, and an instance's start is
/// no crash. The backend refuses nothing for it, and both start once the
/// test is over. Mutations caught: the wait without a bound (an instance
/// then meets its own start's time limit, and is counted a crash); the
/// answer unmarked; the container that was made left behind.
#[tokio::test]
async fn a_start_that_waited_past_the_bound_is_refused_and_leaves_nothing() {
    if as_root() {
        return;
    }
    let mut place = holding();
    place.host.gate_wait = Duration::from_millis(300);
    let backend = Arc::new(untested(&place).await);
    place.fake.set(|k| k.run_exits = None);
    let first_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let first_name = container_name(&first_spec.instance_id);
    place
        .fake
        .set(|k| k.no_proofs_for = vec![first_name.clone()]);
    let first = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(first_spec).await })
    };
    until("the first container to run", || runs(&place, &first_name)).await;

    let run = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let run_name = container_name(&run.instance_id);
    let e = backend.start_run(run.clone()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(openseat_exec::error::refused_for_runtime(&e), "{e}");
    assert!(openseat_exec::error::refused_before_start(&e), "{e}");
    assert!(!openseat_exec::error::started_and_refused(&e), "{e}");
    assert!(e.message.contains("waited"), "{e}");
    assert!(openseat_exec::error::waited_at_gate(&e), "{e}");
    assert!(place.fake.id_of(&run_name).is_none(), "nothing left");

    let instance = place.spec(Network::Deny);
    let instance_name = container_name(&instance.instance_id);
    let e = backend.start(instance.clone()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(openseat_exec::error::refused_for_runtime(&e), "{e}");
    assert!(openseat_exec::error::refused_before_start(&e), "{e}");
    assert!(e.message.contains("waited"), "{e}");
    assert!(place.fake.id_of(&instance_name).is_none(), "nothing left");
    // No refusal stands for it.
    assert!(backend.runtime_refusal().is_none());
    assert!(!first.is_finished(), "the test is still under way");

    // The test is over, and seen: the same run and instance start.
    place.fake.set(|k| k.no_proofs_for.clear());
    first.await.unwrap().expect("the test start is seen");
    backend.start_run(run).await.expect("the run starts");
    backend.start(instance).await.expect("the instance starts");
    assert!(runs(&place, &run_name));
    assert!(runs(&place, &instance_name));
}

/// [C152(1), C153] A Hub that stops while a run's start waits at the gate
/// leaves the run's note, without the mark of the start, and a container
/// that was made and never started. The next Hub's kind says that
/// nothing of the run was
/// started; the run's removal deletes the container and the note; and
/// the run starts again under a new instance id. A start that comes
/// before the removal removes them first, by itself. Mutations caught:
/// the kind answering that the run was started (its Hub then ends it as
/// lost, with an attempt used); the made container counted as an id in
/// use.
#[tokio::test]
async fn a_hub_stopped_at_the_gate_leaves_a_run_that_was_never_started() {
    if as_root() {
        return;
    }
    for removed_first in [true, false] {
        let place = holding();
        let (backend, last) = untested_with_record(&place).await;
        let backend = Arc::new(backend);
        place.fake.set(|k| k.run_exits = None);
        let first_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
        let first_name = container_name(&first_spec.instance_id);
        place
            .fake
            .set(|k| k.no_proofs_for = vec![first_name.clone()]);
        let first = {
            let backend = Arc::clone(&backend);
            tokio::spawn(async move { backend.start_run(first_spec).await })
        };
        until("the first container to run", || runs(&place, &first_name)).await;
        let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
        let name = container_name(&spec.instance_id);
        let waiting = {
            let (backend, spec) = (Arc::clone(&backend), spec.clone());
            tokio::spawn(async move { backend.start_run(spec).await })
        };
        until("the second container to be made", || {
            asked_to(&place, &name, "init")
        })
        .await;
        let run = openseat_exec::RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        // The mark of the start is not written before the gate is
        // passed: nothing of the run was started yet (C153(1)).
        assert_eq!(backend.run_was_started(&run).await, Some(false));

        // The Hub stops: both starts end where they are.
        waiting.abort();
        first.abort();
        let _ = waiting.await;
        let _ = first.await;
        drop(backend);
        assert!(!asked_to(&place, &name, "start"));
        assert!(place.fake.id_of(&name).is_some(), "made, and left");

        // The next Hub. The first run's container still runs, and shows
        // its proofs now.
        place.fake.set(|k| k.no_proofs_for.clear());
        let backend = from_record(&place, &last).await;
        assert_eq!(backend.run_was_started(&run).await, Some(false));
        assert!(matches!(
            backend.run_status(&run).await.unwrap(),
            openseat_types::spec::RunStatus::SetupFailed { .. }
        ));
        // Asked again, the answer is the same.
        assert_eq!(backend.run_was_started(&run).await, Some(false));
        if removed_first {
            backend.remove_run(&run).await.unwrap();
            assert!(place.fake.id_of(&name).is_none(), "deleted");
            assert_eq!(backend.run_was_started(&run).await, Some(false));
        }
        let mut again = spec;
        again.instance_id = openseat_types::id::InstanceId::new();
        backend
            .start_run(again.clone())
            .await
            .expect("the run starts");
        assert!(place.fake.id_of(&name).is_none(), "removed first");
        assert!(runs(&place, &container_name(&again.instance_id)));
        let now = openseat_exec::RunRef {
            run_id: again.run_id,
            instance_id: again.instance_id.clone(),
        };
        assert_eq!(backend.run_was_started(&now).await, Some(true));
        assert_eq!(
            backend.run_status(&now).await.unwrap(),
            openseat_types::spec::RunStatus::Running
        );
    }
}

/// [C153(3)] A Hub that stops while a run's start is still preparing
/// (the note written, the directories made, no container yet) leaves a
/// note without the mark of the start. The next Hub's kind says that
/// nothing of the run was started, and that the run is gone, at once:
/// it does not wait for the run's time limit. The run's removal takes
/// what was made, and the run starts again under a new instance id; a
/// start that comes before the removal removes it first. Mutation
/// caught: the run left undecided for want of a scope (it then holds its
/// job until its time limit, and is lost).
#[tokio::test]
async fn a_hub_stopped_while_a_run_was_prepared_leaves_a_run_that_was_never_started() {
    if as_root() {
        return;
    }
    for removed_first in [true, false] {
        let place = patient();
        let (backend, last) = untested_with_record(&place).await;
        let backend = Arc::new(backend);
        place.fake.set(|k| k.run_exits = None);
        let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
        let name = container_name(&spec.instance_id);
        place.fake.set(|k| k.creates_held = vec![name.clone()]);
        let made = |place: &Place| {
            place
                .fake
                .calls()
                .iter()
                .filter(|call| *call == "POST /containers/create")
                .count()
        };
        let before = made(&place);
        let preparing = {
            let (backend, spec) = (Arc::clone(&backend), spec.clone());
            tokio::spawn(async move { backend.start_run(spec).await })
        };
        until("the start to ask for its container", || {
            made(&place) > before
        })
        .await;
        let run = openseat_exec::RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        // The Hub stops.
        preparing.abort();
        let _ = preparing.await;
        drop(backend);
        assert!(place.fake.id_of(&name).is_none(), "no container was made");

        let backend = from_record(&place, &last).await;
        assert_eq!(backend.run_was_started(&run).await, Some(false));
        assert_eq!(
            backend.run_status(&run).await.unwrap(),
            openseat_types::spec::RunStatus::Lost
        );
        if removed_first {
            backend.remove_run(&run).await.unwrap();
            assert_eq!(backend.run_was_started(&run).await, Some(false));
        }
        let mut again = spec;
        again.instance_id = openseat_types::id::InstanceId::new();
        backend
            .start_run(again.clone())
            .await
            .expect("the run starts");
        assert!(runs(&place, &container_name(&again.instance_id)));
        let now = openseat_exec::RunRef {
            run_id: again.run_id,
            instance_id: again.instance_id.clone(),
        };
        assert_eq!(backend.run_was_started(&now).await, Some(true));
    }
}

/// [C153(2)] Whether a run was started is read from the kind's mark,
/// not from Podman's state. A run that ran, whose container Podman
/// reports `created` again after the host restarted, was started: the
/// next Hub's kind says so, and answers that the run is lost, not that
/// its container was never started. So it is not run a second time with
/// its attempt unused. Mutation caught: the answer taken from Podman's
/// state (a job that must not run twice then does).
#[tokio::test]
async fn a_run_that_ran_is_started_also_when_podman_shows_it_as_created() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let (backend, last) = untested_with_record(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let name = container_name(&spec.instance_id);
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    backend.start_run(spec).await.expect("the run starts");
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    // The host restarts: the Hub is gone, and Podman has lost its state.
    drop(backend);
    place.fake.forget_state(&name);
    let backend = from_record(&place, &last).await;
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::Lost
    );
    assert_eq!(backend.run_was_started(&run).await, Some(true));
}

/// [C154(5), C153(1)] The mark is written before Podman is asked to
/// start the run's container. A Hub that stops between the mark and
/// Podman's answer to the start, with the call still under way, leaves
/// a run that counts as started: the next Hub's kind says so and
/// answers that the run is lost, so it is not run again with its
/// attempt unused. The start is held at a gate of the fake runtime.
/// Mutation caught: the mark written after Podman answered the start (a
/// start that landed after the Hub stopped is then run a second time).
#[tokio::test]
async fn a_hub_stopped_while_podman_starts_a_run_leaves_a_run_that_was_started() {
    if as_root() {
        return;
    }
    let place = patient();
    let (backend, last) = untested_with_record(&place).await;
    let backend = Arc::new(backend);
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let name = container_name(&spec.instance_id);
    place
        .fake
        .set(|k| k.ops_held = vec![format!("start {name}")]);
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    let starting = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(spec).await })
    };
    until("Podman to be asked to start the container", || {
        asked_to(&place, &name, "start")
    })
    .await;
    assert!(!runs(&place, &name), "the start is held");
    // The Hub stops.
    starting.abort();
    let _ = starting.await;
    drop(backend);
    let backend = from_record(&place, &last).await;
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::Lost
    );
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    place.fake.set(|k| k.ops_held.clear());
}

/// [C154(1)] A start that fails after the mark was written may have
/// run: Podman answered the start with an error. The kind removes what
/// it made and keeps its record: the note, the mark and the run's end,
/// stored as lost. So a Hub that stopped before it stored the failure
/// leaves a run that the next Hub reads as started and lost, not as one
/// never started. The Hub's removal, asked after it stored the end,
/// takes the record. Mutation caught: the note removed by the kind
/// itself (the run is then run again with its attempt unused).
#[tokio::test]
async fn a_start_refused_after_the_mark_keeps_the_kinds_record() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let (backend, last) = untested_with_record(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let name = container_name(&spec.instance_id);
    place.fake.set(|k| k.starts_refused = vec![name.clone()]);
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    let note = place
        .settings
        .layout
        .data_dir()
        .join(kind::runs::RUNS_DIR)
        .join(spec.run_id.to_string());
    let refused = backend.start_run(spec.clone()).await.unwrap_err();
    assert!(
        !openseat_exec::error::refused_before_start(&refused),
        "{refused:?}"
    );
    assert!(
        place.fake.id_of(&name).is_none(),
        "the container is deleted"
    );
    assert!(note.join("run.json").exists(), "the note is kept");
    assert!(note.join("started").exists(), "the mark is kept");
    // What the Hub's sweep of left runs reads is kept beside it
    // (C156(1)): the sweep then reaches the note when the Hub's own
    // removal is not done.
    let scratch = place.settings.layout.run_scratch(spec.run_id);
    assert!(scratch.exists(), "the run's scratch directory is kept");
    assert!(
        openseat_exec::runs::scratch_directories(&place.settings.layout)
            .unwrap()
            .0
            .contains(&spec.run_id),
        "the sweep finds the run"
    );
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::Lost
    );
    // The next Hub reads the same.
    drop(backend);
    let backend = from_record(&place, &last).await;
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::Lost
    );
    // The Hub stored the end, and asks for the removal.
    backend
        .remove_run(&run)
        .await
        .expect("the record is removed");
    assert!(!note.exists(), "nothing is left of the note");
    assert!(!scratch.exists(), "nor of the scratch directory");
    assert_eq!(backend.run_was_started(&run).await, Some(false));
    // The run starts again, under another instance id.
    place.fake.set(|k| k.starts_refused.clear());
    let mut again = spec;
    again.instance_id = openseat_types::id::InstanceId::new();
    backend.start_run(again).await.expect("the run starts");
}

/// [C153(2)] A note of an earlier build does not say that the mark of
/// the start is written. A run with such a note counts as started,
/// with or without a mark, and the rules before the mark hold: a
/// container that was made and never started is a run whose setup
/// failed, and the run is not queued again. Mutation caught: the field
/// read as set when it is absent (a run of an earlier build that ran is
/// then run again).
#[tokio::test]
async fn a_run_with_a_note_of_an_earlier_build_counts_as_started() {
    if as_root() {
        return;
    }
    let place = holding();
    let (backend, last) = untested_with_record(&place).await;
    let backend = Arc::new(backend);
    place.fake.set(|k| k.run_exits = None);
    let first_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let first_name = container_name(&first_spec.instance_id);
    place
        .fake
        .set(|k| k.no_proofs_for = vec![first_name.clone()]);
    let first = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(first_spec).await })
    };
    until("the first container to run", || runs(&place, &first_name)).await;
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let name = container_name(&spec.instance_id);
    let waiting = {
        let (backend, spec) = (Arc::clone(&backend), spec.clone());
        tokio::spawn(async move { backend.start_run(spec).await })
    };
    until("the second container to be made", || {
        asked_to(&place, &name, "init")
    })
    .await;
    waiting.abort();
    first.abort();
    let _ = waiting.await;
    let _ = first.await;
    drop(backend);
    // The note as an earlier build wrote it: without the field.
    let note = place
        .settings
        .layout
        .data_dir()
        .join(kind::runs::RUNS_DIR)
        .join(spec.run_id.to_string())
        .join("run.json");
    let mut old: Value = serde_json::from_slice(&std::fs::read(&note).unwrap()).unwrap();
    assert_eq!(old["marks_start"], true);
    old.as_object_mut().unwrap().remove("marks_start");
    std::fs::write(&note, serde_json::to_vec(&old).unwrap()).unwrap();

    place.fake.set(|k| k.no_proofs_for.clear());
    let backend = from_record(&place, &last).await;
    let run = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    assert!(matches!(
        backend.run_status(&run).await.unwrap(),
        openseat_types::spec::RunStatus::SetupFailed { .. }
    ));
}

/// [C151(4)] A test start that gave its verdict does not hand the test
/// on when it ends. The first test start is not seen, and Podman is slow
/// to answer its kill; a try of the refusal finds nothing running and
/// offers the test, and a second start takes it. When the first start
/// then ends, the test stays the second's: no third start is let
/// through beside it. Mutation caught: the guard of the first start
/// giving back a test that was no longer its own.
#[tokio::test]
async fn a_test_that_gave_its_verdict_does_not_hand_the_test_on() {
    if as_root() {
        return;
    }
    let place = patient();
    let backend = Arc::new(untested(&place).await);
    hide_sources(&place);
    let first_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let first_name = container_name(&first_spec.instance_id);
    let second_spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let second_name = container_name(&second_spec.instance_id);
    place.fake.set(|k| {
        k.ops_held = vec![
            format!("after kill {first_name}"),
            format!("start {second_name}"),
        ];
    });
    let first = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(first_spec).await })
    };
    until("the first container to be stopped", || {
        asked_to(&place, &first_name, "kill") && !runs(&place, &first_name)
    })
    .await;
    assert!(backend.runtime_refusal().is_some(), "the verdict is given");
    // A try with nothing running offers the test; the second start
    // takes it.
    backend.retry_runtime().await.unwrap();
    assert!(backend.runtime_test());
    let second = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(second_spec).await })
    };
    until("the second start to ask for its container's start", || {
        asked_to(&place, &second_name, "start")
    })
    .await;
    assert!(!backend.runtime_test());
    // The first start ends now.
    place
        .fake
        .set(|k| k.ops_held.retain(|gate| !gate.starts_with("after kill")));
    let e = first.await.unwrap().unwrap_err();
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
    assert!(!backend.runtime_test(), "the test is the second start's");
    let made = place.fake.alive_names().len();
    let third = backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap_err();
    assert!(openseat_exec::error::refused_for_runtime(&third), "{third}");
    assert_eq!(place.fake.alive_names().len(), made);
    assert!(!second.is_finished());
    place.fake.set(|k| k.ops_held.clear());
    let e = second.await.unwrap().unwrap_err();
    assert!(openseat_exec::error::test_start_refused(&e), "{e}");
}

/// [C150(4)] A test start of a refusal that fails before its container
/// ran (here its image is gone) spends the test: no other start is let
/// through until the refusal is tried again. A passing fault so costs at
/// most the one start, not each held start in turn. Mutation caught: the
/// test handed to the next start after a start that made no container.
#[tokio::test]
async fn a_test_start_that_fails_before_its_container_ran_is_not_handed_on() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = refusing(&place).await;
    backend.retry_runtime().await.unwrap();
    assert!(backend.runtime_test());
    let made = place.fake.alive_names().len();
    place.fake.set(|k| k.tag_fails = true);
    let keep = keep_of(place.settings.layout.data_dir(), &fixture_image_id());
    place.fake.untag_behind(&fixture_image_id(), &keep);
    let e = backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert_eq!(
        place.fake.alive_names().len(),
        made,
        "no container was made"
    );
    // The refusal stands, and the test is not offered.
    assert!(backend.runtime_refusal().is_some());
    assert!(!backend.runtime_test());
    place.fake.set(|k| k.tag_fails = false);
    let held = backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap_err();
    assert!(openseat_exec::error::refused_for_runtime(&held), "{held}");
    assert_eq!(place.fake.alive_names().len(), made);
    // The next try offers it again.
    backend.retry_runtime().await.unwrap();
    assert!(backend.runtime_test());
}

/// [C146(4), C147(5)] What the kind's own check cannot decide is never a
/// refusal: a look at the started run that fails during the bounded wait
/// leaves the sources untested, and the run started. Mutation caught: the
/// look's error answered as the start's (the run is then removed and
/// recorded lost).
#[tokio::test]
async fn a_look_that_fails_while_the_sources_are_tested_refuses_nothing() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = untested(&place).await;
    place.fake.set(|k| {
        k.run_exits = None;
        k.proofs_late = 1;
        k.running_run_inspects = 0;
        k.run_inspect_fails_at = 2;
    });
    let spec = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let name = container_name(&spec.instance_id);
    backend
        .start_run(spec)
        .await
        .expect("a run whose look failed has started");
    let id = place.fake.id_of(&name).unwrap();
    assert_eq!(place.fake.status_of(&id).as_deref(), Some("running"));
    assert!(backend.runtime_refusal().is_none());
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(!note.contains("decided from"), "still untested: {note}");
    // The next start tests them.
    place.fake.set(|k| k.run_inspect_fails_at = 0);
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("decided from: "), "{note}");
}

/// [C147(5), C150(3), C151(1)] A verdict on the sources of liveness that
/// one start stored is not replaced by a concurrent start's. While the
/// sources are untried one container at a time is tested, so the two
/// here are a start that was past the gate when the sources were tried
/// anew, and the test start after it: the first, a run whose proofs
/// Podman never names, tested past the bounded wait, keeps the verdict
/// the test stored meanwhile, and neither it nor the backend is refused.
/// The first is held at a gate of the fake runtime, not by a delay; its
/// own wait for its proofs is the kind's. Mutation caught: the later
/// verdict stored over the first (the backend then refuses every start).
#[tokio::test]
async fn a_verdict_stored_first_is_not_replaced_by_a_concurrent_start() {
    if as_root() {
        return;
    }
    let place = patient();
    let (backend, last) = untested_with_record(&place).await;
    let backend = Arc::new(backend);
    place.fake.set(|k| k.run_exits = None);
    // A run is seen: a start is like any other from now on.
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    let blind = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    let blind_name = container_name(&blind.instance_id);
    // The blind start passes the gate, and Podman is slow to start its
    // container while the sources are untried again.
    place.fake.set(|k| {
        k.no_proofs_for = vec![blind_name.clone()];
        k.ops_held = vec![format!("start {blind_name}")];
    });
    let waiting = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.start_run(blind).await })
    };
    until("the blind start to ask for its container's start", || {
        asked_to(&place, &blind_name, "start")
    })
    .await;
    untried_again(&backend, &last).await;
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(!note.contains("decided from"), "untried again: {note}");
    // Its container starts. Once it has looked at it twice, it has read
    // that nothing is stored, and waits for its proofs.
    let id = place.fake.id_of(&blind_name).unwrap();
    let looks = |place: &Place| {
        place
            .fake
            .calls()
            .iter()
            .filter(|c| **c == format!("GET /containers/{id}/json"))
            .count()
    };
    let before = looks(&place);
    place.fake.set(|k| k.ops_held.clear());
    until("the blind start to wait for its proofs", || {
        looks(&place) >= before + 2
    })
    .await;
    // Meanwhile a run that shows its proofs is the test, and stores its
    // verdict.
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(!waiting.is_finished(), "the blind run still waits");
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("decided from: "), "{note}");
    waiting
        .await
        .unwrap()
        .expect("the verdict stored first stands");
    assert!(backend.runtime_refusal().is_none());
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(note.contains("decided from: "), "{note}");
}

/// [C134(2), C134(9)] The installation id is kept with the Hub's data,
/// not taken from how its path is written: the data directory spelled
/// otherwise keeps every container the Hub's. Mutation caught: a label
/// derived from the data directory's text (the instance is then foreign
/// and never adopted).
#[tokio::test]
async fn a_changed_spelling_of_the_data_directory_keeps_every_container() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    let first = established(&place).await;
    let spec = place.spec(Network::Deny);
    let instance = InstanceRef::new(spec.instance_id.clone());
    first.start(spec.clone()).await.unwrap();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    assert_eq!(first.status(&instance).await.unwrap(), Status::Running);
    drop(first);
    let data = place.settings.layout.data_dir().to_path_buf();
    let id = std::fs::read_to_string(data.join(kind::INSTALLATION_FILE)).unwrap();
    // Through a link, with a `.` and a trailing slash.
    let link = place.root.path().join("data-link");
    std::os::unix::fs::symlink(&data, &link).unwrap();
    for spelled in [
        link.join("."),
        PathBuf::from(format!("{}/", data.display())),
    ] {
        place.settings.layout = Layout::new(spelled, place.root.path().join("hub-run"));
        let backend = established(&place).await;
        assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
        assert_eq!(backend.list().await.unwrap().len(), 1);
        backend.housekeeping().await.unwrap();
        assert!(
            place
                .fake
                .id_of(&container_name(&spec.instance_id))
                .is_some()
        );
        let note = backend.capabilities().note.unwrap_or_default();
        assert!(!note.contains("another installation id"), "{note}");
    }
    // Made once, never again.
    assert_eq!(
        std::fs::read_to_string(data.join(kind::INSTALLATION_FILE)).unwrap(),
        id
    );
}

/// [C134(2), C134(9)] A container of another installation that names a
/// space blocks its start (before anything is made) and is named in the
/// capabilities' note. Mutation caught: `may_start` without the look for
/// other installations' containers.
#[tokio::test]
async fn a_foreign_container_blocks_the_start_of_its_space() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let space = SpaceId::new();
    place.fake.plant(
        "openseat-foreign",
        json!({HUB_LABEL: "hub-00000000000000000000000000000000", SPACE_LABEL: space.to_string(), ROLE_LABEL: "instance"}),
        "running",
    );
    let backend = established(&place).await;
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(
        note.contains(&format!("openseat-foreign (space {space})")),
        "{note}"
    );
    let creates = place.fake.bodies().len();
    let e = backend
        .start(place.spec_in(space, Network::Deny))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("openseat-foreign"), "{e}");
    assert_eq!(place.fake.bodies().len(), creates, "nothing was made");
    // Another space starts.
    backend.start(place.spec(Network::Deny)).await.unwrap();
    // Gone: the space starts.
    place.fake.remove("openseat-foreign");
    backend
        .start(place.spec_in(space, Network::Deny))
        .await
        .unwrap();
}

/// [C134(3), C134(9)] A start of a space while its removal runs is
/// refused; a removal waits for a start under way and removes what it
/// made; once the removal ended the space may start again. Mutation
/// caught: no mark at the removal's start (the start then succeeds and
/// its container outlives the removal).
#[tokio::test]
async fn a_start_during_a_removal_is_refused() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.start(spec.clone()).await.unwrap();
    // The removal is under way (its maintenance runs) when the start comes.
    let later = place.spec_in(space, Network::Deny);
    let (removed, started) = tokio::join!(backend.remove_space(space), async {
        tokio::task::yield_now().await;
        backend.start(later.clone()).await
    });
    removed.unwrap();
    let e = started.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("being removed"), "{e}");
    assert!(
        place
            .fake
            .id_of(&container_name(&later.instance_id))
            .is_none()
    );
    // The other way round: a start under way, then the removal, which
    // waits for it to end: the start is refused at its next step (before
    // its create or its start), or it ends first and the removal removes
    // what it made. Either way nothing of it is left.
    let again = place.spec_in(space, Network::Deny);
    let (started, removed) = tokio::join!(backend.start(again.clone()), async {
        tokio::task::yield_now().await;
        backend.remove_space(space).await
    });
    removed.unwrap();
    if let Err(e) = started {
        assert!(e.message.contains("being removed"), "{e}");
    }
    assert!(
        place
            .fake
            .id_of(&container_name(&again.instance_id))
            .is_none()
    );
    // The removal ended: the space may come back.
    backend
        .start(place.spec_in(space, Network::Deny))
        .await
        .unwrap();
}

/// [C134(5), C134(9)] The record is taken only when nothing that could
/// change an answer changed: each of the set-up's files, the entry, the
/// images, the host's addresses, the user manager's start, the boot and
/// Podman's version, changed alone, makes the Hub probe again; a record
/// with an answer that was not `Tested` or `Derived` is never taken.
/// Mutation caught: a key without one of these parts (that case then
/// takes the record).
#[tokio::test]
async fn each_key_of_the_record_changed_alone_probes_again() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    let first = place.backend();
    let caps = first.establish().await.unwrap();
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: first.kind_version(),
        capabilities: caps.clone(),
    };
    drop(first);
    let taken = |place: &Place| {
        let last = last.clone();
        let backend = place.backend();
        async move { !backend.establish_needed(Some(last)).await }
    };
    assert!(taken(&place).await);
    let etc = place.root.path().join("etc");
    for file in [
        "podman-setup",
        "containers.conf",
        "mounts.conf",
        "seccomp.json",
    ] {
        let path = etc.join(file);
        let before = std::fs::read(&path).unwrap();
        // Another text; for the set-up's file, of the same version.
        let mut changed = before.clone();
        changed.push(b'\n');
        std::fs::write(&path, &changed).unwrap();
        assert!(!taken(&place).await, "{file}");
        std::fs::write(&path, &before).unwrap();
        assert!(taken(&place).await, "{file} put back");
    }
    // The entry, and the images.
    let settings = place.settings.clone();
    place.settings.podman.space_uids.1 -= 1;
    assert!(!taken(&place).await, "the entry");
    place.settings = settings.clone();
    place.settings.images[0]
        .tools
        .insert("t".into(), PathBuf::from("/usr/bin/t"));
    assert!(!taken(&place).await, "the images");
    place.settings = settings;
    assert!(taken(&place).await);
    // The host's addresses.
    place
        .addresses
        .lock()
        .unwrap()
        .push("198.51.100.9".parse().unwrap());
    assert!(!taken(&place).await, "the addresses");
    place.addresses.lock().unwrap().pop();
    // The user manager's start.
    let key = (
        format!("user@{}.service", me()),
        "ExecMainStartTimestampMonotonic",
    );
    let started = place.props.lock().unwrap()[&key].clone();
    place
        .props
        .lock()
        .unwrap()
        .insert(key.clone(), "5000001".into());
    assert!(!taken(&place).await, "the manager's start");
    place.props.lock().unwrap().insert(key, started);
    // The boot.
    let boot = place.root.path().join("boot_id");
    let before = std::fs::read(&boot).unwrap();
    std::fs::write(&boot, "0b7c3f5e-0000-4000-8000-000000000002\n").unwrap();
    assert!(!taken(&place).await, "the boot");
    std::fs::write(&boot, &before).unwrap();
    // Podman's version.
    place.fake.set(|k| k.version = "4.9.4".into());
    assert!(!taken(&place).await, "Podman's version");
    place.fake.set(|k| k.version = "4.9.3".into());
    assert!(taken(&place).await, "all put back");
    // A record that holds an answer not tested: never taken.
    let mut pending = last.clone();
    pending.capabilities.protections[0].instances = Established::pending("no answer");
    assert!(place.backend().establish_needed(Some(pending)).await);
    let mut refused = last.clone();
    refused.capabilities.note = Some(format!("x. {ALLOW_REFUSED} until y"));
    assert!(place.backend().establish_needed(Some(refused)).await);
}

/// [C134(6), C134(9)] A probe that gives no answer leaves its protection
/// `Pending`, never `Tested` and never "refused as it should be": each
/// probe of the table silent alone, and the memory probe's kill (it gives
/// no answer when killed) not counted in its own cgroup while the
/// manager's count rises (C137(6), F9 of the second review of 4.3-F).
/// Mutation caught: an attempt without an answer judged `Refused` (the
/// protection is then `Tested`), or the kill judged by the manager's count.
#[tokio::test]
async fn a_silent_probe_leaves_its_protection_pending() {
    if as_root() {
        return;
    }
    for (mode, protections) in [
        ("userns", &[Protection::FsIsolation][..]),
        ("open", &[Protection::FsIsolation]),
        ("labels", &[Protection::FsIsolation]),
        (
            "write",
            &[Protection::FsIsolation, Protection::PeerIsolation],
        ),
        ("ids", &[Protection::DistinctIdentity]),
        ("cpu", &[Protection::ResourceLimits]),
        ("fork", &[Protection::ResourceLimits]),
        ("links", &[Protection::NetworkPolicy]),
        ("net", &[Protection::NetworkPolicy]),
        ("memory", &[Protection::ResourceLimits]),
        ("uncounted", &[Protection::ResourceLimits]),
    ] {
        let place = Place::new();
        if mode == "uncounted" {
            place
                .fake
                .set(|k| k.memory = MemoryEnd::ChildKilledUncounted);
        } else {
            place.fake.set(|k| k.silent = vec![mode.to_owned()]);
        }
        let backend = place.backend();
        let caps = backend.establish().await.unwrap();
        for report in &caps.protections {
            let silent = protections.contains(&report.protection);
            if silent {
                assert!(
                    matches!(report.instances, Established::Pending { .. }),
                    "{mode}: {report:?}"
                );
            } else if report.protection != Protection::SurvivesHubRestart {
                assert_eq!(report.instances, Established::Tested, "{mode}: {report:?}");
            }
        }
        // The allowed network not shown: `allow` refused.
        if mode == "net" {
            assert!(caps.note.unwrap_or_default().contains(ALLOW_REFUSED));
        }
        // And such a record is never taken.
        let last = LastEstablished {
            hub_version: openseat_types::VERSION.to_owned(),
            kind_version: backend.kind_version(),
            capabilities: Backend::capabilities(&backend),
        };
        assert!(place.backend().establish_needed(Some(last)).await, "{mode}");
    }
}

/// [C137(6)] The memory probe is judged by evidence that is its own: its
/// allocating child killed with the kill counted in the probe's own cgroup
/// is `Tested`, even though Podman's `OOMKilled` is false (as a real
/// Podman 4.9.3 showed); without the count it is `Pending`; a child that
/// held all it asked is `Missing`; with no answer at all, only Podman's
/// `OOMKilled` makes the kill one for memory. The manager's count rises in
/// every case and decides nothing. Mutations caught: the kill judged
/// without the probe's own count, the old judgment by `OOMKilled` alone
/// (the first case fails), and a child that survived taken as refused.
#[tokio::test]
async fn the_memory_probe_is_judged_by_its_own_evidence() {
    if as_root() {
        return;
    }
    for (end, expected) in [
        (MemoryEnd::ChildKilled, "tested"),
        (MemoryEnd::ChildKilledUncounted, "pending"),
        (MemoryEnd::ChildSurvived, "missing"),
        (MemoryEnd::WholeKilled(true), "tested"),
        (MemoryEnd::WholeKilled(false), "pending"),
    ] {
        let place = Place::new();
        place.fake.set(|k| k.memory = end);
        let caps = place.backend().establish().await.unwrap();
        let report = caps
            .protections
            .iter()
            .find(|r| r.protection == Protection::ResourceLimits)
            .unwrap();
        let found = match &report.instances {
            Established::Tested => "tested",
            Established::Pending { .. } => "pending",
            Established::Missing { .. } => "missing",
            other => panic!("{end:?}: {other:?}"),
        };
        assert_eq!(found, expected, "{end:?}: {report:?}");
        // An answer that cannot be judged says what the probe and Podman
        // said.
        if let Established::Pending { reason } = &report.instances {
            assert!(reason.contains("its answer: "), "{end:?}: {reason}");
            assert!(reason.contains("Podman: status "), "{end:?}: {reason}");
        }
    }
}

/// [C134(6)] Probe containers are labelled with the Hub's id and their
/// maker, and the housekeeping removes those whose maker is gone; a living
/// maker's are left. Mutation caught: the housekeeping skipping probes.
#[tokio::test]
async fn housekeeping_removes_the_probes_of_a_maker_that_is_gone() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let probe = place
        .fake
        .bodies()
        .into_iter()
        .find(|b| b["labels"][ROLE_LABEL] == "probe")
        .unwrap();
    let hub = probe["labels"][HUB_LABEL].clone();
    let maker = probe["labels"]["openseat.maker"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        maker.starts_with(&format!("{}-", std::process::id())),
        "{maker}"
    );
    place.fake.plant(
        "openseat-probe-gone",
        json!({HUB_LABEL: hub, ROLE_LABEL: "probe", "openseat.maker": "99999999-1-0badc0de"}),
        "exited",
    );
    let pid = std::process::id();
    let start =
        openseat_exec::podman::lifetime::read_process(Path::new("/proc"), i64::from(pid), None)
            .unwrap()
            .start_time;
    place.fake.plant(
        "openseat-probe-living",
        json!({HUB_LABEL: hub, ROLE_LABEL: "probe", "openseat.maker": format!("{pid}-{start}-0badc0de")}),
        "exited",
    );
    // One of this backend's own, held by no establishment.
    place.fake.plant(
        "openseat-probe-mine",
        json!({HUB_LABEL: hub, ROLE_LABEL: "probe", "openseat.maker": maker}),
        "exited",
    );
    backend.housekeeping().await.unwrap();
    assert!(place.fake.id_of("openseat-probe-gone").is_none());
    assert!(place.fake.id_of("openseat-probe-mine").is_none());
    assert!(place.fake.id_of("openseat-probe-living").is_some());
}

/// [C134(6), 4.3-F on a real Podman] Through pasta a target the cgroup's
/// filter refuses gives the container no answer (`ETIMEDOUT`), never
/// `EPERM`; no route is not reached either. Those are judged not reached:
/// `network_policy` is `Tested`, `allow` is not refused and the record is
/// taken at the next start. A reset (`ECONNREFUSED`) came from somewhere:
/// unknown. Mutation caught: only `EPERM` taken as not reached (the real
/// host's answer leaves `network_policy` pending and every start probes
/// again).
#[tokio::test]
async fn an_allowed_network_that_gets_no_answer_through_pasta_is_not_reached() {
    if as_root() {
        return;
    }
    for (errno, judged) in [
        ("ETIMEDOUT", true),
        ("ENETUNREACH", true),
        ("ECONNREFUSED", false),
    ] {
        let place = Place::new();
        place.fake.set(|k| k.net_errno = errno);
        let backend = place.backend();
        let caps = backend.establish().await.unwrap();
        let net = caps
            .protections
            .iter()
            .find(|r| r.protection == Protection::NetworkPolicy)
            .unwrap();
        let note = caps.note.clone().unwrap_or_default();
        if judged {
            assert_eq!(net.instances, Established::Tested, "{errno}: {net:?}");
            assert!(!note.contains(ALLOW_REFUSED), "{errno}: {note}");
            let last = LastEstablished {
                hub_version: openseat_types::VERSION.to_owned(),
                kind_version: backend.kind_version(),
                capabilities: caps.clone(),
            };
            assert!(
                !place.backend().establish_needed(Some(last)).await,
                "{errno}: the record is taken"
            );
        } else {
            assert!(
                matches!(net.instances, Established::Pending { .. }),
                "{errno}: {net:?}"
            );
            assert!(note.contains(ALLOW_REFUSED), "{errno}: {note}");
        }
    }
}

/// On a host without IPv6 no socket can be made for the metadata addresses
/// of IPv6 (`EAFNOSUPPORT`), so they are not reached, by an allowed network
/// and by a build. That holds only for an IPv6 target and only when the
/// Hub finds no IPv6 on the host itself; in the three other cases nothing is
/// judged and `allow` is refused. Mutations caught, for each probe:
/// either condition left out, and the error taken as not reached always.
#[tokio::test]
async fn an_unsupported_family_is_not_reached_only_for_ipv6_on_a_host_without_it() {
    if as_root() {
        return;
    }
    for (family, host_has_ipv6, judged) in [
        ("[", false, true),
        ("[", true, false),
        ("169.254.", false, false),
        ("169.254.", true, false),
    ] {
        let case = format!("{family}, the host has IPv6: {host_has_ipv6}");
        let place = Place::new();
        place.fake.set(|k| k.no_family = Some(family));
        if !host_has_ipv6 {
            std::fs::remove_file(&place.host.if_inet6).unwrap();
        }
        let caps = place.backend().establish().await.unwrap();
        let mut protections = caps.protections.iter();
        let net = protections
            .find(|r| r.protection == Protection::NetworkPolicy)
            .unwrap();
        let note = caps.note.clone().unwrap_or_default();
        assert_eq!(note.contains(ALLOW_REFUSED), !judged, "{case}: {note}");
        for (probe, found) in [("allow", &net.instances), ("a build", &net.builds)] {
            if judged {
                assert_eq!(*found, Established::Tested, "{case}, {probe}");
            } else {
                assert!(
                    matches!(found, Established::Pending { .. }),
                    "{case}, {probe}: {found:?}"
                );
            }
        }
    }
}

/// [4.3-F, the conformance suite] `path_in_instance` answers what the
/// kind made: the working directory of the create body (the instance's
/// own copy of the bundle), the runtime directory and the socket where the
/// container has them, and a path the spec does not name unchanged.
/// Mutation caught: an answer by another rule than the create body's.
#[tokio::test]
async fn the_paths_of_an_instance_are_where_its_container_has_them() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let id = spec.instance_id.clone();
    backend.start(spec.clone()).await.unwrap();
    let body = instance_body(&place, &container_name(&id));
    let workdir = backend.path_in_instance(&spec, &spec.workdir);
    assert_eq!(body["work_dir"], workdir.to_string_lossy().as_ref());
    assert_eq!(
        workdir,
        Path::new(&format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id))
    );
    let layout = &place.settings.layout;
    assert_eq!(
        backend.path_in_instance(&spec, &layout.instance_run_dir(&id)),
        Path::new(&format!("{RUN_ROOT}/i/{id}"))
    );
    let socket = backend.path_in_instance(&spec, &layout.instance_socket(&id));
    assert!(
        socket.starts_with(format!("{RUN_ROOT}/i/{id}")),
        "{}",
        socket.display()
    );
    assert_eq!(
        backend.path_in_instance(&spec, Path::new("/etc/hostname")),
        Path::new("/etc/hostname")
    );
}

/// [4.3-F, A1 of the sixth run on a real Podman] A stop of an instance
/// that ignores `TERM` sends `TERM` at once and `KILL` once its grace has
/// passed, measured from the stop request: never before, and not much
/// after, also for a grace shorter than a second. Mutation caught: the
/// stop handed to Podman's own stop (whole seconds; no kill of the kind's
/// at the grace), or a kill before the grace.
#[tokio::test]
async fn a_stop_kills_only_once_its_grace_has_passed() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.ignores_term = true);
    for grace in [Duration::from_millis(800), Duration::from_millis(1300)] {
        let spec = place.spec(Network::Deny);
        let name = container_name(&spec.instance_id);
        let instance = backend.start(spec.clone()).await.unwrap();
        let asked = std::time::Instant::now();
        backend.stop(&instance, grace).await.unwrap();
        let took = asked.elapsed();
        let timed = place.fake.timed();
        let at = |what: &str| {
            timed
                .iter()
                .find(|(_, call)| call == &format!("POST /containers/{name}/kill?signal={what}"))
                .map(|(when, _)| when.duration_since(asked))
        };
        let term = at("15").expect("TERM is sent");
        let kill = at("9").expect("KILL is sent once TERM did not end it");
        assert!(term < grace, "TERM came after {term:?}");
        assert!(
            kill >= grace,
            "KILL came after {kill:?}, before the grace {grace:?}"
        );
        assert!(
            kill < grace + Duration::from_millis(500),
            "KILL came after {kill:?}, long after the grace {grace:?}"
        );
        assert!(took >= grace, "the stop took {took:?}");
        assert!(
            !timed
                .iter()
                .any(|(_, call)| call.contains(&format!("{name}/stop"))),
            "Podman's own stop is not used: {timed:?}"
        );
        assert!(place.fake.id_of(&name).is_none());
    }
    // One that ends on TERM is not killed.
    place.fake.set(|k| k.ignores_term = false);
    let spec = place.spec(Network::Deny);
    let name = container_name(&spec.instance_id);
    let instance = backend.start(spec).await.unwrap();
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
    let timed = place.fake.timed();
    assert!(
        timed
            .iter()
            .any(|(_, c)| c == &format!("POST /containers/{name}/kill?signal=15"))
    );
    assert!(
        !timed
            .iter()
            .any(|(_, c)| c == &format!("POST /containers/{name}/kill?signal=9"))
    );
}

/// [4.3-F, A2 of the sixth run on a real Podman] A start with the id of
/// an instance that runs is refused and touches nothing of it: its
/// container is not deleted, no maintenance runs (which would remove its
/// bundle copy), its runtime directory and environment file stay, it is
/// still listed and its status is unchanged.
/// Mutation caught: no check of the id before the start makes anything
/// (the refused start's clean-up then removes the first's directories).
#[tokio::test]
async fn a_second_start_of_an_id_in_use_touches_nothing_of_the_first() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let id = spec.instance_id.clone();
    let name = container_name(&id);
    let instance = backend.start(spec.clone()).await.unwrap();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    std::fs::write(place.instance_dir(&spec).join("s"), "").unwrap();
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    let other = established(&place).await;
    let calls = place.fake.calls().len();
    let creates = place.fake.bodies().len();

    let mut again = place.spec_in(spec.space_id, Network::Deny);
    again.instance_id = id.clone();
    again.metadata.instance_id = id.clone();
    let e = backend.start(again.clone()).await.unwrap_err();
    assert!(e.message.contains("used once"), "{e}");
    // A second object, as after a restart of the Hub, holds nothing in
    // memory: the container and the runtime directory refuse it.
    let e = other.start(again).await.unwrap_err();
    assert!(e.message.contains("used once"), "{e}");

    let after: Vec<String> = place.fake.calls()[calls..].to_vec();
    assert!(
        !after.iter().any(|c| c.starts_with("DELETE")),
        "nothing is deleted: {after:?}"
    );
    // No container is made, a maintenance container (which would remove
    // the bundle copy) included.
    assert_eq!(place.fake.bodies().len(), creates, "nothing is made");
    assert!(place.fake.id_of(&name).is_some());
    assert!(place.instance_dir(&spec).join("env").exists());
    assert!(place.instance_dir(&spec).join("s").exists());
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    assert!(
        backend
            .list()
            .await
            .unwrap()
            .iter()
            .any(|l| l.instance == instance)
    );
}

/// [C137(1), F1 of the second review of 4.3-F] The allowed network is
/// judged not reached only with a listener of the Hub on an address of the
/// host among its targets: with no address but the loopback, or with
/// addresses that cannot be read, `network_policy` stays pending and
/// `allow` is refused, though the metadata addresses time out. Mutation
/// caught: `Refused` without a listener target, or an unreadable list
/// taken as empty.
#[tokio::test]
async fn the_allowed_network_needs_a_listener_of_the_hub() {
    if as_root() {
        return;
    }
    for unreadable in [false, true] {
        let place = Place::new();
        place.fake.set(|k| k.net_errno = "ETIMEDOUT");
        if unreadable {
            place
                .unreadable
                .store(true, std::sync::atomic::Ordering::SeqCst);
        } else {
            place.addresses.lock().unwrap().retain(IpAddr::is_loopback);
        }
        let caps = place.backend().establish().await.unwrap();
        let net = caps
            .protections
            .iter()
            .find(|r| r.protection == Protection::NetworkPolicy)
            .unwrap();
        assert!(
            matches!(net.instances, Established::Pending { .. }),
            "unreadable {unreadable}: {net:?}"
        );
        let note = caps.note.clone().unwrap_or_default();
        assert!(
            note.contains(ALLOW_REFUSED),
            "unreadable {unreadable}: {note}"
        );
    }
    // With the listener: tested.
    let place = Place::new();
    place.fake.set(|k| k.net_errno = "ETIMEDOUT");
    let caps = place.backend().establish().await.unwrap();
    let net = caps
        .protections
        .iter()
        .find(|r| r.protection == Protection::NetworkPolicy)
        .unwrap();
    assert_eq!(net.instances, Established::Tested, "{net:?}");
}

/// [C137(3), F6 of the second review of 4.3-F] A removal is whole: while
/// it runs, preparing the space and its socket directory are refused, and
/// its second look finds a data directory left. Mutation caught: no check
/// of the removal in `prepare_space` (it then makes the directory again),
/// or a second look without the data directory.
#[tokio::test]
async fn a_removal_refuses_what_makes_the_space_and_finds_its_data_directory() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.start(spec.clone()).await.unwrap();
    let (removed, prepared, socket_dir) = tokio::join!(
        backend.remove_space(space),
        async {
            tokio::task::yield_now().await;
            backend.prepare_space(space).await
        },
        async {
            tokio::task::yield_now().await;
            backend
                .hub_socket_dir(space, &openseat_types::id::InstanceId::new())
                .await
        },
    );
    removed.unwrap();
    for e in [prepared.unwrap_err(), socket_dir.unwrap_err()] {
        assert!(e.message.contains("being removed"), "{e}");
    }
    // The data directory stays where maintenance removed it: the removal
    // does not answer success.
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.start(spec).await.unwrap();
    place.fake.set(|k| k.space_dirs_stay = true);
    let e = backend.remove_space(space).await.unwrap_err();
    assert!(e.message.contains("data directory is still there"), "{e}");
    place.fake.set(|k| k.space_dirs_stay = false);
    backend.remove_space(space).await.unwrap();
}

/// [C137(5), F8 of the second review of 4.3-F] `check` before the first
/// start makes no installation id and runs its probes under the kind's
/// fixed label; a serving Hub never counts those foreign, and its
/// housekeeping removes those whose maker is gone. Mutation caught: a
/// random label per `check` (its probes are then foreign for ever), or
/// no look at the fixed label in the housekeeping.
#[tokio::test]
async fn the_probes_of_a_check_before_the_first_start_are_cleaned() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    place.settings.observe = true;
    let check = place.backend();
    check.establish().await.unwrap();
    let probes: Vec<Value> = place
        .fake
        .bodies()
        .into_iter()
        .filter(|b| b["labels"][ROLE_LABEL] == "probe")
        .collect();
    assert!(!probes.is_empty());
    for probe in &probes {
        assert_eq!(probe["labels"][HUB_LABEL], kind::CHECK_LABEL);
    }
    assert!(
        !place
            .settings
            .layout
            .data_dir()
            .join(kind::INSTALLATION_FILE)
            .exists(),
        "check makes no installation id"
    );
    // Left by a crashed check, and one of a check that still runs.
    place.fake.plant(
        "openseat-probe-check-gone",
        json!({HUB_LABEL: kind::CHECK_LABEL, ROLE_LABEL: "probe", "openseat.maker": "99999999-1-0badc0de"}),
        "exited",
    );
    let pid = std::process::id();
    let start =
        openseat_exec::podman::lifetime::read_process(Path::new("/proc"), i64::from(pid), None)
            .unwrap()
            .start_time;
    place.fake.plant(
        "openseat-probe-check-living",
        json!({HUB_LABEL: kind::CHECK_LABEL, ROLE_LABEL: "probe", "openseat.maker": format!("{pid}-{start}-0badc0de")}),
        "exited",
    );
    place.settings.observe = false;
    let backend = established(&place).await;
    let note = backend.capabilities().note.unwrap_or_default();
    assert!(!note.contains("openseat-probe-check"), "{note}");
    backend.housekeeping().await.unwrap();
    assert!(place.fake.id_of("openseat-probe-check-gone").is_none());
    assert!(place.fake.id_of("openseat-probe-check-living").is_some());
}

/// [C134(3), F11 of the second review of 4.3-F] The removal's second
/// look: a container of no space label that runs as the space's id (of
/// another installation, never touched), and a socket directory given to
/// the space's host id that appeared after the first look, each keep the
/// removal from answering success. Mutation caught: a second look without
/// `runs_as`, or without the directories.
#[tokio::test]
async fn the_second_look_finds_a_container_running_as_the_space_and_a_directory_left() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.start(spec.clone()).await.unwrap();
    let uid = place.records.container_uid(space).await.unwrap().unwrap();
    let host = openseat_exec::podman::rundir::named_users(
        &openseat_exec::podman::rundir::read_acl(
            &place.instance_dir(&spec),
            "system.posix_acl_access",
        )
        .unwrap(),
    )
    .unwrap()
    .into_iter()
    .map(|(id, _)| id)
    .find(|id| *id != me())
    .unwrap();
    let like = instance_body(&place, &container_name(&spec.instance_id));
    place.fake.plant_as(
        "openseat-as-the-space",
        &like,
        json!({HUB_LABEL: "hub-other", ROLE_LABEL: "instance"}),
        &format!("{uid}:{uid}"),
    );
    let e = backend.remove_space(space).await.unwrap_err();
    assert!(e.message.contains("openseat-as-the-space"), "{e}");
    assert!(place.fake.id_of("openseat-as-the-space").is_some());
    place.fake.remove("openseat-as-the-space");
    // A directory given to the space appears after the first look.
    let late = openseat_types::id::InstanceId::new().to_string();
    let (run_h, runtime) = (place.trees.run_h.clone(), me());
    place.fake.set(|k| {
        k.appears_during_removal = Some((run_h, late.clone(), runtime, host));
    });
    let e = backend.remove_space(space).await.unwrap_err();
    assert!(e.message.contains("still name its host id"), "{e}");
    place.fake.set(|k| k.appears_during_removal = None);
    backend.remove_space(space).await.unwrap();
}

// ---------------------------------------------------------------------
// Images and environments (4.3-G)

/// The place's image with a Python 3.12 and uv, as `[[images]]` gives it.
fn with_python_image(place: &mut Place) {
    let image = &mut place.settings.images[0];
    image.python = vec![openseat_types::config::Interpreter {
        version: "3.12".into(),
        path: "/usr/bin/python3.12".into(),
    }];
    image.tools = BTreeMap::from([("uv".to_owned(), PathBuf::from("/opt/uv"))]);
}

fn started_of(place: &Place) -> Vec<String> {
    place.fake.world.lock().unwrap().builds_started.clone()
}

fn bodies_of(place: &Place, role: &str) -> Vec<Value> {
    place
        .fake
        .bodies()
        .into_iter()
        .filter(|b| b["labels"][ROLE_LABEL] == role)
        .collect()
}

/// [4.3-G] `images()`: the reference resolved to an id, the id examined
/// by a self-test container (no network, the probes' id, the Hub's and
/// the maker's labels, `shim selftest --out` with each interpreter and
/// tool), its platform from the answer; once per id in a process.
#[tokio::test]
async fn an_image_is_resolved_and_self_tested_once() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    let image = &found[0];
    assert_eq!(
        image.state,
        openseat_types::api::images::ImageState::Usable,
        "{image:?}"
    );
    assert_eq!(image.id.as_deref().map(str::len), Some(64));
    let platform = image.platform.clone().unwrap();
    assert_eq!(
        (platform.os.as_str(), platform.os_version.as_str()),
        ("debian", "12")
    );
    assert_eq!(platform.arch, std::env::consts::ARCH);
    assert_eq!(image.interpreters.python.len(), 1);
    let tests = bodies_of(&place, "selftest");
    assert_eq!(tests.len(), 1);
    let body = &tests[0];
    assert_eq!(body["netns"]["nsmode"], "none");
    assert_ne!(body["user"], "0:0");
    assert!(
        body["labels"][HUB_LABEL]
            .as_str()
            .unwrap()
            .starts_with("hub-")
    );
    assert!(body["labels"]["openseat.maker"].is_string());
    let command: Vec<&str> = body["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(command[..2], ["selftest", "--out"]);
    assert!(command.contains(&"/usr/bin/python3.12"), "{command:?}");
    assert!(command.contains(&"/opt/uv/uv"), "{command:?}");
    // Its directory and log are gone, and it is deleted.
    assert!(
        place
            .fake
            .alive_names()
            .iter()
            .all(|n| !n.contains("selftest"))
    );
    // Asked again: no second self-test.
    backend.images().await.unwrap();
    assert_eq!(bodies_of(&place, "selftest").len(), 1);
}

/// [4.3-G] An image whose interpreter reports another version, or whose
/// self-test gives no answer, is `unusable` with the reason; one the
/// runtime does not hold has no id, and no self-test runs for it.
#[tokio::test]
async fn an_image_that_fails_its_self_test_is_unusable() {
    if as_root() {
        return;
    }
    use openseat_types::api::images::ImageState;
    let mut place = Place::new();
    with_python_image(&mut place);
    place
        .fake
        .set(|k| k.selftest_says = Some("Python 3.11.2".into()));
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert_eq!(found[0].state, ImageState::Unusable);
    assert!(
        found[0].reason.as_deref().unwrap().contains("3.11.2"),
        "{found:?}"
    );

    let mut place = Place::new();
    with_python_image(&mut place);
    place.fake.set(|k| k.selftest_says = None);
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert_eq!(found[0].state, ImageState::Unusable);
    assert!(
        found[0].reason.as_deref().unwrap().contains("shim"),
        "{found:?}"
    );

    let mut place = Place::new();
    with_python_image(&mut place);
    place.fake.set(|k| k.image_arch = "riscv64".into());
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert!(
        found[0].reason.as_deref().unwrap().contains("riscv64"),
        "{found:?}"
    );

    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    place.fake.set(|k| k.image_missing = true);
    let found = backend.images().await.unwrap();
    assert_eq!(found[0].id, None);
    assert_eq!(found[0].state, ImageState::Unusable);
    assert!(bodies_of(&place, "selftest").is_empty());
}

/// A Python that did not answer in time on a busy host, and a shim that was
/// killed, are no facts of the image: nothing is recorded. Until now the image
/// stayed unusable until `check --again`. What was slow is not tried again by
/// each deployment; a Hub that starts again tries it.
#[tokio::test]
async fn a_self_test_that_decided_nothing_is_not_recorded() {
    use openseat_types::api::images::ImageState;
    if as_root() {
        return;
    }
    for (slow, tests) in [(true, 1), (false, 2)] {
        let mut place = Place::new();
        with_python_image(&mut place);
        place.fake.set(|k| {
            k.selftest_slow = slow;
            k.selftest_killed = !slow;
            if !slow {
                k.selftest_says = None;
            }
        });
        let backend = established(&place).await;
        for _ in 0..2 {
            let found = backend.images().await.unwrap().remove(0);
            assert!(found.undecided && found.state == ImageState::Unusable);
            let why = found.reason.unwrap();
            assert!(why.contains(if slow { "10 s" } else { "137" }), "{why}");
        }
        assert_eq!(bodies_of(&place, "selftest").len(), tests);
        let id = backend.images_listed().await.unwrap()[0]
            .id
            .clone()
            .unwrap();
        let dir = place.root.path().join("hub-data/podman-images");
        assert!(!dir.join(format!("{id}.json")).exists());
        place.fake.set(|k| {
            k.selftest_slow = false;
            k.selftest_killed = false;
            k.selftest_says = Some("Python 3.12.3".into());
        });
        let backend = established(&place).await;
        let found = backend.images().await.unwrap();
        assert_eq!(found[0].state, ImageState::Usable, "{found:?}");
    }
}

/// The plan of the fixture's `uv.lock` in the place's image.
async fn planned(
    place: &Place,
    backend: &kind::PodmanBackend,
    space: SpaceId,
) -> openseat_exec::backend::EnvironmentSpec {
    use openseat_exec::backend::Environments;
    let found = backend.images().await.unwrap().remove(0);
    let bundle = place.root.path().join("env-bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/uv/uv.lock"),
        bundle.join("uv.lock"),
    )
    .unwrap();
    let image = openseat_exec::ImageUse {
        backend: place.settings.name.clone(),
        id: found.id.clone().unwrap(),
        platform: found.platform.clone().unwrap(),
        interpreters: found.interpreters.clone(),
        tools: found.tools.clone(),
        r_platform: None,
        programs: None,
    };
    let plan = openseat_types::plan::EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    };
    backend
        .plan_on_image(&plan, &bundle, space, &[], "b", &image)
        .unwrap()
}

/// [4.3-G] A Python environment is built in its image: build containers
/// of a build id (no network, the build's own id from `build_uids`, the
/// Hub's labels, `shim relay` to the proxy's socket in `b/<build>`), the
/// environment's tree the build's while it runs, `finish-build` after the
/// last step, the Hub's record; a second prepare reuses it, and its
/// removal removes the record and the tree.
#[tokio::test]
async fn a_python_environment_is_built_in_its_image() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    assert_eq!(spec.image.as_deref().map(str::len), Some(64));
    assert_eq!(spec.interpreter.path, Path::new("/usr/bin/python3.12"));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let heard = lines.clone();
    let sink =
        openseat_exec::backend::LogSink::new(move |l| heard.lock().unwrap().push(l.to_owned()));
    let made = backend.prepare(spec.clone(), sink.clone()).await.unwrap();
    assert!(!made.reused);
    assert!(made.path.ends_with(&spec.key));
    let builds = bodies_of(&place, "build");
    assert_eq!(builds.len(), 2, "uv venv and uv sync");
    assert_eq!(
        started_of(&place)
            .iter()
            .filter(|n| n.starts_with("openseat-build-"))
            .count(),
        2
    );
    let (first, last) = place.settings.podman.build_uids;
    for body in &builds {
        assert_eq!(body["netns"]["nsmode"], "none");
        assert_eq!(body["user"], format!("{first}:{first}"));
        assert!(first <= last);
        assert_eq!(body["labels"]["openseat.build"], spec.build_id.to_string());
        let command: Vec<&str> = body["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert_eq!(command[0], "relay");
        assert!(
            command[2].starts_with(&format!("{RUN_ROOT}/b/")),
            "{command:?}"
        );
        assert!(command.contains(&"/opt/uv/uv"), "{command:?}");
        // C140(2): the build's scratch tree is watched while the step runs.
        let at = command.iter().position(|a| *a == "--watch").unwrap();
        assert!(
            command[at + 1].starts_with(&format!(
                "{}:{}:{DATA_ROOT}/data/envs/",
                openseat_exec::podman::kind::build::BUILD_SCRATCH_BYTES,
                openseat_exec::podman::kind::build::BUILD_SCRATCH_ENTRIES
            )),
            "{command:?}"
        );
    }
    // `uv venv` makes the environment at its place in the kind's tree,
    // which the build mounts writable.
    let venv = builds[0]["command"].to_string();
    assert!(
        venv.contains(&format!("{DATA_ROOT}/data/envs/{}", spec.key)),
        "{venv}"
    );
    // Maintenance made the trees and finished the environment.
    let maint: Vec<String> = bodies_of(&place, "maint")
        .iter()
        .map(|b| b["command"].to_string())
        .collect();
    assert!(
        maint.iter().any(|c| c.contains("finish-build")),
        "{maint:?}"
    );
    assert!(maint.iter().any(|c| c.contains("\"unpack\"")), "{maint:?}");
    // Everything of the build is gone, but the environment and its record.
    let records = place.root.path().join("hub-data/podman-envs");
    assert!(records.join(format!("{}.json", spec.key)).is_file());
    assert!(!records.join(format!("building-{}.json", spec.key)).exists());
    assert!(
        std::fs::read_dir(&place.trees.run_b)
            .unwrap()
            .next()
            .is_none()
    );
    assert!(
        place
            .fake
            .alive_names()
            .iter()
            .all(|n| !n.starts_with("openseat-build-"))
    );
    assert!(!lines.lock().unwrap().is_empty());
    assert_eq!(backend.platform_changed(&spec.key), Some(false));
    // Reused.
    let again = backend.prepare(spec.clone(), sink).await.unwrap();
    assert!(again.reused);
    assert_eq!(bodies_of(&place, "build").len(), 2);
    // Removed: the record goes, and maintenance removes the tree.
    backend.remove(&spec.key, None).await.unwrap();
    assert!(!records.join(format!("{}.json", spec.key)).exists());
    assert_eq!(backend.platform_changed(&spec.key), None);
    let removes = bodies_of(&place, "maint")
        .iter()
        .filter(|b| b["command"].to_string().contains(&spec.key))
        .filter(|b| b["command"].to_string().contains("\"remove\""))
        .count();
    assert!(removes >= 1);
}

/// [4.3-G] A failed step: `restore.package_build_failed`, and nothing of
/// the build is left: no record, no note, no container, its trees
/// removed by maintenance.
#[tokio::test]
async fn a_failed_build_leaves_nothing() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    place.fake.set(|k| k.build_fails_at = Some(1));
    let e = backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed, "{e}");
    let records = place.root.path().join("hub-data/podman-envs");
    assert!(!records.join(format!("{}.json", spec.key)).exists());
    assert!(!records.join(format!("building-{}.json", spec.key)).exists());
    assert!(
        place
            .fake
            .alive_names()
            .iter()
            .all(|n| !n.starts_with("openseat-build-"))
    );
    assert!(
        std::fs::read_dir(&place.trees.run_b)
            .unwrap()
            .next()
            .is_none()
    );
    // The next build takes the same id again.
    place.fake.set(|k| k.build_fails_at = None);
    backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let (first, _) = place.settings.podman.build_uids;
    assert!(
        bodies_of(&place, "build")
            .iter()
            .all(|b| b["user"] == format!("{first}:{first}"))
    );
}

/// [E8] Rust is refused on a `podman` backend at plan, before anything is
/// made, in each of the ways a plan is asked for.
#[tokio::test]
async fn a_rust_plan_is_refused_on_podman_at_plan() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    let rust = openseat_types::plan::EnvironmentPlan::RustCargo {
        lockfile: "Cargo.lock".into(),
        package: None,
        bin: "app".into(),
        features: Vec::new(),
        default_features: true,
        profile: "release".into(),
        rust: None,
        vendor: None,
    };
    let image = openseat_exec::ImageUse {
        backend: place.settings.name.clone(),
        id: "a".repeat(64),
        platform: openseat_exec::env::Platform {
            os: "debian".into(),
            os_version: "12".into(),
            arch: std::env::consts::ARCH.into(),
            libc: None,
        },
        interpreters: Default::default(),
        tools: BTreeMap::new(),
        r_platform: None,
        programs: None,
    };
    let creates = place.fake.bodies().len();
    let e = backend
        .plan_on_image(&rust, &place.bundle, space, &[], "b", &image)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    assert!(e.message.contains("`podman`"), "{e}");
    assert!(e.message.contains("`systemd`"), "{e}");
    let e = backend.refused_on_image(&rust, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    // An uploaded program is refused in the same ways (RS6).
    let uploaded = openseat_types::plan::EnvironmentPlan::PrebuiltBinary {
        path: "dist/hello".into(),
        checked: None,
    };
    for e in [
        backend
            .plan_on_image(&uploaded, &place.bundle, space, &[], "b", &image)
            .unwrap_err(),
        backend.refused_on_image(&uploaded, &[]).unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
        assert!(e.message.contains("an uploaded program"), "{e}");
    }
    // Elixir too (EL-20).
    let elixir = openseat_types::plan::EnvironmentPlan::ElixirMix {
        lockfile: "mix.lock".into(),
        elixir: None,
        tool_versions: None,
        release: None,
        assets: None,
    };
    for e in [
        backend
            .plan_on_image(&elixir, &place.bundle, space, &[], "b", &image)
            .unwrap_err(),
        backend.refused_on_image(&elixir, &[]).unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
        assert!(e.message.contains("Elixir content"), "{e}");
        assert!(e.message.contains("`podman`"), "{e}");
    }
    assert_eq!(place.fake.bodies().len(), creates, "nothing was made");
}

/// [4.3-G] A `podman` backend plans on an image only; an R environment
/// is refused with `backend.image_unusable` until the R image exists
/// (C108); a spec without image is refused before anything is made.
#[tokio::test]
async fn plans_without_an_image_and_r_are_refused() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    let plan = openseat_types::plan::EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    };
    let e = backend.plan(&plan, &place.bundle, space).unwrap_err();
    assert_eq!(
        openseat_exec::error::Error::of(&e),
        Some(openseat_exec::error::Error::Unsupported),
        "{e}"
    );
    let image = openseat_exec::ImageUse {
        backend: place.settings.name.clone(),
        id: "a".repeat(64),
        platform: openseat_exec::env::Platform {
            os: "debian".into(),
            os_version: "12".into(),
            arch: std::env::consts::ARCH.into(),
            libc: None,
        },
        interpreters: Default::default(),
        tools: BTreeMap::new(),
        r_platform: None,
        programs: None,
    };
    let r = openseat_types::plan::EnvironmentPlan::RRenv {
        lockfile: "renv.lock".into(),
        r: None,
    };
    let e = backend
        .plan_on_image(&r, &place.bundle, space, &[], "b", &image)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageUnusable, "{e}");
    let mut spec = planned(&place, &backend, space).await;
    spec.image = None;
    let creates = place.fake.bodies().len();
    let e = backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(
        openseat_exec::error::Error::of(&e),
        Some(openseat_exec::error::Error::Unsupported),
        "{e}"
    );
    assert_eq!(place.fake.bodies().len(), creates);
}

/// [C139(8), G2-3, R15, R17] The sweep of builds' leftovers and a build
/// under way exclude each other: while a build runs, the housekeeping
/// sweeps none of the Hub's directories of builds (a build that began
/// after the sweep read the notes would lose its own), and the next pass
/// after the build sweeps what no note names. The build is held by a gate,
/// not by time. A build that begins while a sweep holds the lock waits
/// for it and keeps its directories. After [`SWEEP_SKIPS`] skipped passes
/// the sweep waits for the build instead of skipping again (R17).
/// Mutation caught: the sweep not waiting for the builds under way.
#[tokio::test]
async fn the_sweep_of_builds_leftovers_waits_for_a_build_under_way() {
    use openseat_exec::podman::kind::build::SWEEP_SKIPS;
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = Arc::new(established(&place).await);
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    let stray_log = place.trees.logs.join("openseat-build-0123456789abcdee.log");
    std::fs::write(&stray_log, "x").unwrap();
    // The build waits in its last step of maintenance, until the gate opens.
    place
        .fake
        .set(|k| k.maint_delay = Some(("finish-build".into(), 600_000)));
    let building = {
        let backend = backend.clone();
        let spec = spec.clone();
        tokio::spawn(async move {
            backend
                .prepare(spec, openseat_exec::backend::LogSink::discard())
                .await
        })
    };
    let started = std::time::Instant::now();
    while !place
        .fake
        .world
        .lock()
        .unwrap()
        .maint_started
        .iter()
        .any(|c| c.contains("finish-build"))
    {
        assert!(started.elapsed() < Duration::from_secs(60), "no finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for _ in 0..SWEEP_SKIPS {
        backend.housekeeping().await.unwrap();
        assert!(stray_log.exists(), "swept while a build was under way");
    }
    // The next pass waits for the build: it ends only after the gate opens.
    let sweeping = {
        let backend = backend.clone();
        tokio::spawn(async move { backend.housekeeping().await })
    };
    tokio::task::yield_now().await;
    assert!(stray_log.exists(), "swept while a build was under way");
    place.fake.set(|k| k.maint_delay = None);
    building.await.unwrap().unwrap();
    sweeping.await.unwrap().unwrap();
    assert!(!stray_log.exists());
    // A build begun while the sweep holds the lock keeps what it made.
    let held = backend.builds_sweep_lock().write_owned().await;
    let again = planned(&place, &backend, space).await;
    let building = {
        let backend = backend.clone();
        tokio::spawn(async move {
            backend
                .prepare(again, openseat_exec::backend::LogSink::discard())
                .await
        })
    };
    // It waits: no note of it is written while the sweep holds the lock.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let records = place.root.path().join("hub-data/podman-envs");
    let notes = || {
        std::fs::read_dir(&records)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with("building-"))
                    .count()
            })
            .unwrap_or(0)
    };
    assert_eq!(notes(), 0, "a build began under the sweep");
    drop(held);
    building.await.unwrap().unwrap();
}

/// [C139(5), G2-5] A note of a build written by an earlier release names
/// no space: it may be any space's, so a space's removal is refused while
/// it is there, naming the build; once it is gone the removal ends.
/// Mutation caught: such a note matched to no space.
#[tokio::test]
async fn a_build_note_without_a_space_holds_every_spaces_removal() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.start(spec.clone()).await.unwrap();
    backend
        .stop(&InstanceRef::new(spec.instance_id.clone()), Duration::ZERO)
        .await
        .unwrap();
    let records = place.root.path().join("hub-data/podman-envs");
    std::fs::create_dir_all(&records).unwrap();
    let key = "ab".repeat(32);
    let note = records.join(format!("building-{key}.json"));
    // As an earlier release wrote it: no `space`.
    std::fs::write(
        &note,
        format!(r#"{{"key": "{key}", "build": "00000000000000bf", "uid": 4000000000}}"#),
    )
    .unwrap();
    let e = backend.remove_space(space).await.unwrap_err();
    assert!(e.message.contains("openseat-build-00000000000000bf"), "{e}");
    std::fs::remove_file(&note).unwrap();
    backend.remove_space(space).await.unwrap();
}

/// The note of a build of `key`, and the record of its environment.
fn env_files(place: &Place, key: &str) -> (PathBuf, PathBuf) {
    let records = place.root.path().join("hub-data/podman-envs");
    (
        records.join(format!("building-{key}.json")),
        records.join(format!("{key}.json")),
    )
}

/// The maintenance `remove` operations that named `key`.
fn removes_of(place: &Place, key: &str) -> usize {
    bodies_of(place, "maint")
        .iter()
        .filter(|b| {
            let c = b["command"].to_string();
            c.contains(key) && c.contains("\"remove\"")
        })
        .count()
}

/// [4.3-G, C138(1)] A build's output reaches the Hub through a socket the
/// Hub listens on, and is cut at 16 MiB with a line saying so; nothing of
/// the Hub's is mounted writable into a build but the environment being
/// made and its own scratch tree, and no log at all. Mutation caught: the
/// log file mounted writable into the build, or the output kept past the
/// cap.
#[tokio::test]
async fn a_builds_output_is_bounded_and_nothing_of_the_hubs_is_writable() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    // 17 MiB from the first step, more from the second.
    place.fake.set(|k| k.build_writes = 17 << 20);
    let heard = Arc::new(Mutex::new((0usize, Vec::<String>::new())));
    let into = heard.clone();
    let sink = openseat_exec::backend::LogSink::new(move |l| {
        let mut heard = into.lock().unwrap();
        heard.0 += l.len() + 1;
        if l.contains("openseat:") {
            heard.1.push(l.to_owned());
        }
    });
    backend.prepare(spec.clone(), sink).await.unwrap();
    let (bytes, said) = heard.lock().unwrap().clone();
    assert!(
        bytes <= (16 << 20) + 4096,
        "{bytes} bytes of the build's output passed on"
    );
    assert!(bytes >= 16 << 20, "{bytes}");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("cut here, at 16 MiB"), "{said:?}");
    for body in bodies_of(&place, "build") {
        for m in body["mounts"].as_array().unwrap() {
            let at = m["destination"].as_str().unwrap();
            if m["type"] == "tmpfs" {
                continue;
            }
            let read_only = m["options"].as_array().unwrap().iter().any(|o| o == "ro");
            assert!(!at.starts_with(&format!("{DATA_ROOT}/logs")), "{m}");
            if !read_only {
                assert!(
                    at == format!("{DATA_ROOT}/data/envs/{}", spec.key)
                        || at.starts_with(&format!("{DATA_ROOT}/data/envs/build-")),
                    "a writable mount {at}"
                );
            }
        }
        let command = body["command"].to_string();
        assert!(command.contains("\"--log\""), "{command}");
        assert!(command.contains(&format!("{RUN_ROOT}/b/")), "{command}");
    }
}

/// [4.3-G, C138(2)] An unsure read removes nothing finished: a record of
/// the environment that cannot be parsed, or maintenance answering other
/// than "there" or "not there" when it is checked, is an error of the call
/// and no `remove` of its tree is asked. Mutation caught: an unreadable
/// record taken as "no record" (the build then removes the tree first),
/// or any status of `check-dir` but 0 taken as "not there".
#[tokio::test]
async fn an_unsure_read_removes_nothing_finished() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let (_, record) = env_files(&place, &spec.key);
    let kept = std::fs::read(&record).unwrap();
    let removes = removes_of(&place, &spec.key);
    // A record cut short.
    std::fs::write(&record, &kept[..kept.len() / 2]).unwrap();
    let e = backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("nothing is removed"), "{e}");
    let e = backend.remove(&spec.key, None).await.unwrap_err();
    assert!(e.message.contains("nothing is removed"), "{e}");
    assert_eq!(removes_of(&place, &spec.key), removes);
    assert!(record.is_file());
    // Maintenance cannot say: status 1 of `check-dir`.
    std::fs::write(&record, &kept).unwrap();
    place.fake.set(|k| {
        k.maint_status.insert("check-dir".into(), 1);
    });
    let e = backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert!(e.message.contains("nothing is removed"), "{e}");
    assert_eq!(removes_of(&place, &spec.key), removes);
    assert!(record.is_file());
    // Answered plainly again: reused.
    place.fake.set(|k| k.maint_status.clear());
    let again = backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    assert!(again.reused);
}

/// [4.3-G, C138(9)] A removal of an environment asked of a backend that
/// is not established is an error, never a success without looking.
#[tokio::test]
async fn a_removal_on_a_backend_not_established_is_an_error() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let place = Place::new();
    let backend = place.backend();
    let e = backend.remove(&"a".repeat(64), None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(place.fake.bodies().is_empty());
}

/// [4.3-G, C138(4)] The verdict on an image id is stored with its inputs:
/// another backend object (a restart) asks no second self-test; changed
/// inputs or an unreadable record examine it again; `check` stores
/// nothing. Mutation caught: the verdict kept in memory only.
#[tokio::test]
async fn the_verdict_on_an_image_is_stored() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    backend.images().await.unwrap();
    assert_eq!(bodies_of(&place, "selftest").len(), 1);
    drop(backend);
    // A restart: the record answers.
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert_eq!(
        found[0].state,
        openseat_types::api::images::ImageState::Usable
    );
    assert_eq!(bodies_of(&place, "selftest").len(), 1);
    // Its inputs changed (another self-test's version): examined again.
    let dir = place.root.path().join("hub-data/podman-images");
    let file = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["inputs"] = json!("an older self-test's inputs");
    std::fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
    let backend = established(&place).await;
    backend.images().await.unwrap();
    assert_eq!(bodies_of(&place, "selftest").len(), 2);
    // Unreadable: examined again, and written anew.
    std::fs::write(&file, b"{").unwrap();
    let backend = established(&place).await;
    backend.images().await.unwrap();
    assert_eq!(bodies_of(&place, "selftest").len(), 3);
    let again: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(again["verdict"]["state"], "usable", "{again}");
    // `check` (observe): examines what has no record, stores nothing.
    std::fs::remove_file(&file).unwrap();
    let mut observing = place.settings.clone();
    observing.observe = true;
    let check = PodmanBackend::new(observing, place.host.clone(), place.records.clone());
    check.establish().await.unwrap();
    check.images().await.unwrap();
    assert_eq!(bodies_of(&place, "selftest").len(), 4);
    assert!(!file.exists());
}

/// [4.3-G, C138(4)] Two entries that resolve to one id are refused,
/// naming both. Mutation caught: the second entry taken silently.
#[tokio::test]
async fn two_entries_of_one_id_are_refused() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let mut other = place.settings.images[0].clone();
    other.name = "another".into();
    other.reference = "localhost/openseat-test:another".into();
    place.settings.images.push(other);
    place.fake.set(|k| k.one_id = true);
    let backend = established(&place).await;
    let e = backend.images().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageUnusable, "{e}");
    assert!(
        e.message.contains("`default`") && e.message.contains("`another`"),
        "{e}"
    );
    // Ids of their own: both listed.
    place.fake.set(|k| k.one_id = false);
    let found = backend.images().await.unwrap();
    assert_eq!(found.len(), 2, "{found:?}");
    assert_ne!(found[0].id, found[1].id);
}

/// [4.3-G, C138(4)] A build takes its tools from the record of the image
/// id, as first seen, never from today's configuration; the change is
/// said. Mutation caught: the build's `uv` read from the settings.
#[tokio::test]
async fn the_record_of_an_image_id_wins() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    drop(backend);
    // The configuration now says another place for uv.
    place.settings.images[0].tools =
        BTreeMap::from([("uv".to_owned(), PathBuf::from("/elsewhere"))]);
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert_eq!(found[0].tools["uv"], PathBuf::from("/opt/uv"), "{found:?}");
    assert!(
        found[0].notes.iter().any(|n| n.contains("its tools")),
        "{found:?}"
    );
    backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    for body in bodies_of(&place, "build") {
        let command = body["command"].to_string();
        assert!(command.contains("/opt/uv/uv"), "{command}");
        assert!(!command.contains("/elsewhere"), "{command}");
    }
}

/// [4.3-G, C138(5)] An environment whose image the runtime no longer
/// holds is `backend.image_missing`, for a reuse too; the kind never says
/// the platform changed, and refuses a hold for replacing. Mutation
/// caught: a reuse that does not look at the image, or a hold dropped.
#[tokio::test]
async fn a_gone_image_is_said_and_a_hold_for_replacing_is_refused() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    place.fake.set(|k| k.image_missing = true);
    let e = backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert_eq!(backend.platform_changed(&spec.key), Some(false));
    place.fake.set(|k| k.image_missing = false);
    let mut held = spec.clone();
    held.before_replacing = Some(openseat_exec::backend::ReplaceCheck::new(|| {
        Box::pin(async { Ok(()) })
    }));
    let creates = place.fake.bodies().len();
    let e = backend
        .prepare(held, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("aside"), "{e}");
    assert_eq!(place.fake.bodies().len(), creates);
}

/// [4.3-G, C138(8)] A build container whose delete failed keeps its id
/// held (another build takes the next) until the housekeeping deleted it,
/// healed the build's note and gave the id back. Mutation caught: the id
/// given back before the containers are confirmed gone, or a housekeeping
/// that leaves build containers of this process.
#[tokio::test]
async fn a_build_container_whose_delete_failed_is_deleted_by_the_housekeeping() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    let (first, _) = place.settings.podman.build_uids;
    place
        .fake
        .set(|k| k.delete_fails = Some("openseat-build-".into()));
    backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let (note, record) = env_files(&place, &spec.key);
    assert!(record.is_file());
    assert!(note.is_file(), "the note stays while its containers do");
    assert!(
        place
            .fake
            .alive_names()
            .iter()
            .any(|n| n.starts_with("openseat-build-"))
    );
    // Another build meanwhile: the next id.
    place.fake.set(|k| k.delete_fails = None);
    let mut other = spec.clone();
    other.key = "b".repeat(64);
    other.build_id = openseat_types::id::BuildId::new();
    let before = bodies_of(&place, "build").len();
    backend
        .prepare(other, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let next = format!("{}:{}", first + 1, first + 1);
    assert!(
        bodies_of(&place, "build")[before..]
            .iter()
            .all(|b| b["user"] == next.as_str()),
        "{:?}",
        bodies_of(&place, "build")[before..]
            .iter()
            .map(|b| b["user"].clone())
            .collect::<Vec<_>>()
    );
    backend.housekeeping().await.unwrap();
    assert!(
        place
            .fake
            .alive_names()
            .iter()
            .all(|n| !n.starts_with("openseat-build-")),
        "{:?}",
        place.fake.alive_names()
    );
    assert!(!note.exists());
    assert!(record.is_file(), "the finished environment is kept");
    // The id is free again.
    let mut third = spec.clone();
    third.key = "c".repeat(64);
    third.build_id = openseat_types::id::BuildId::new();
    let before = bodies_of(&place, "build").len();
    backend
        .prepare(third, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let own = format!("{first}:{first}");
    assert!(
        bodies_of(&place, "build")[before..]
            .iter()
            .all(|b| b["user"] == own.as_str())
    );
}

/// [4.3-G, C138(8)] After a restart, the ids of build containers a Hub
/// before left are reserved until the housekeeping removed them; the
/// housekeeping sweeps the directories of builds no note names.
/// Mutation caught: a build after a restart that takes the id of a build
/// container still there.
#[tokio::test]
async fn the_ids_of_builds_before_a_restart_are_reserved() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    let hub = bodies_of(&place, "selftest")[0]["labels"][HUB_LABEL].clone();
    drop(backend);
    let (first, _) = place.settings.podman.build_uids;
    place.fake.plant(
        "openseat-build-0123456789abcdef-0",
        json!({
            HUB_LABEL: hub,
            ROLE_LABEL: "build",
            "openseat.build": "0123456789abcdef",
            "openseat.build-uid": first.to_string(),
            "openseat.maker": "99999999-1-0badc0de",
        }),
        "running",
    );
    // What a build left of the Hub's own, which no note names.
    let stray_project = place
        .root
        .path()
        .join("hub-data/podman-builds/0123456789abcdee");
    std::fs::create_dir_all(&stray_project).unwrap();
    let stray_log = place.trees.logs.join("openseat-build-0123456789abcdee.log");
    std::fs::write(&stray_log, "x").unwrap();
    let backend = established(&place).await;
    backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let next = format!("{}:{}", first + 1, first + 1);
    assert!(
        bodies_of(&place, "build")
            .iter()
            .all(|b| b["user"] == next.as_str())
    );
    backend.housekeeping().await.unwrap();
    assert!(
        place
            .fake
            .id_of("openseat-build-0123456789abcdef-0")
            .is_none()
    );
    assert!(!stray_project.exists());
    assert!(!stray_log.exists());
    // Read anew: the first id is free.
    backend.remove(&spec.key, None).await.unwrap();
    let before = bodies_of(&place, "build").len();
    backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    let own = format!("{first}:{first}");
    assert!(
        bodies_of(&place, "build")[before..]
            .iter()
            .all(|b| b["user"] == own.as_str())
    );
}

/// [4.3-G, C138(9)] A build belongs to its space: its containers carry
/// the space's label; a build for a space whose removal began is refused;
/// the removal's second look finds what a build of the space left.
/// Mutation caught: a build container without the space's label, or a
/// removal that answers success while a build's note names the space.
#[tokio::test]
async fn a_build_belongs_to_its_space() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = Arc::new(established(&place).await);
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    backend
        .prepare(spec.clone(), openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    for body in bodies_of(&place, "build") {
        assert_eq!(body["labels"][SPACE_LABEL], space.to_string(), "{body}");
    }
    // A note of a build of the space, as a build cut off leaves it.
    let (note, _) = env_files(&place, &"d".repeat(64));
    std::fs::write(
        &note,
        serde_json::to_vec(&json!({
            "key": "d".repeat(64),
            "build": "00000000000000aa",
            "uid": place.settings.podman.build_uids.0,
            "space": space.to_string(),
        }))
        .unwrap(),
    )
    .unwrap();
    let e = backend.remove_space(space).await.unwrap_err();
    assert!(e.message.contains("openseat-build-00000000000000aa"), "{e}");
    std::fs::remove_file(&note).unwrap();
    // While the removal runs, a build of the space is refused (an
    // instance of the space first, so that the removal has its id).
    backend
        .start(place.spec_in(space, Network::Deny))
        .await
        .unwrap();
    place
        .fake
        .set(|k| k.maint_delay = Some(("remove-owned".into(), 400)));
    let removing = {
        let backend = backend.clone();
        tokio::spawn(async move { backend.remove_space(space).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut during = spec.clone();
    during.key = "e".repeat(64);
    let e = backend
        .prepare(during, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert!(e.message.contains("being removed"), "{e}");
    let _ = removing.await.unwrap();
}

/// [4.3-G, C138(10)] Build steps are refused when the deployment is
/// planned, with the plan's code for a project the backend cannot build;
/// R with `backend.image_unusable`. Mutation caught: steps accepted at
/// plan and refused only at the build.
#[tokio::test]
async fn build_steps_are_refused_at_plan() {
    if as_root() {
        return;
    }
    use openseat_exec::backend::Environments;
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    let found = backend.images().await.unwrap().remove(0);
    let image = openseat_exec::ImageUse {
        backend: place.settings.name.clone(),
        id: found.id.clone().unwrap(),
        platform: found.platform.clone().unwrap(),
        interpreters: found.interpreters.clone(),
        tools: found.tools.clone(),
        r_platform: None,
        programs: None,
    };
    let plan = openseat_types::plan::EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    };
    let steps = [openseat_types::plan::PlanStep {
        command: vec!["{env}/bin/python".into(), "-c".into(), "pass".into()],
        env: BTreeMap::new(),
    }];
    let e = backend
        .plan_on_image(&plan, &place.bundle, space, &steps, "b", &image)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    assert!(e.message.contains("podman"), "{e}");
}

/// [4.3-G, C138(7), C138(8)] On a fresh start the ids builds before it
/// left are reserved before any is lent, also to the probes shaped as a
/// build; a listing of build containers that fails leaves the
/// establishment undecided. Mutation caught: the probe's id lent before
/// the leftovers are read, or a failed listing taken as "none left".
#[tokio::test]
async fn the_probes_never_take_the_id_of_a_build_left_from_before() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let (first, _) = place.settings.podman.build_uids;
    place.fake.plant(
        "openseat-build-0123456789abcdef-0",
        json!({
            HUB_LABEL: "hub-of-before",
            ROLE_LABEL: "build",
            "openseat.build": "0123456789abcdef",
            "openseat.build-uid": first.to_string(),
            "openseat.maker": "99999999-1-0badc0de",
        }),
        "running",
    );
    place.backend().establish().await.unwrap();
    let shaped: Vec<Value> = place
        .fake
        .bodies()
        .into_iter()
        .filter(|b| b["labels"][ROLE_LABEL] == "probe")
        .filter(|b| {
            b["mounts"].as_array().is_some_and(|m| {
                m.iter().any(|m| {
                    m["destination"]
                        .as_str()
                        .unwrap()
                        .starts_with(&format!("{RUN_ROOT}/b/"))
                })
            })
        })
        .collect();
    assert!(!shaped.is_empty());
    let next = format!("{}:{}", first + 1, first + 1);
    for body in &shaped {
        assert_eq!(body["user"], next.as_str(), "{body}");
    }

    // The leftovers cannot be listed: undecided, no probe started.
    let place = Place::new();
    place.fake.set(|k| k.list_fails_for = Some("build".into()));
    let e = place.backend().establish().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(place.fake.probes_started().is_empty());
}

/// Runs `prepare` of `spec` on a backend of its own, in a runtime of its
/// own, until `inside` says the fake is in the maintenance operation the
/// test waits for; then the runtime is shut down with every task of it,
/// as a killed Hub's: no clean-up runs.
async fn killed_inside(
    place: &Place,
    spec: openseat_exec::backend::EnvironmentSpec,
    inside: impl Fn(&[String]) -> bool + Send + 'static,
) {
    let (settings, host, records) = (
        place.settings.clone(),
        place.host.clone(),
        place.records.clone(),
    );
    let world = place.fake.world.clone();
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            // Leaked, as a killed process drops nothing.
            let backend: &'static PodmanBackend =
                Box::leak(Box::new(PodmanBackend::new(settings, host, records)));
            backend.establish().await.unwrap();
            let mut build =
                Box::pin(backend.prepare(spec, openseat_exec::backend::LogSink::discard()));
            loop {
                tokio::select! {
                    ended = &mut build => panic!(
                        "the build ended before the kill: {ended:?} {:?}",
                        world.lock().unwrap().maint_started
                    ),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {
                        if inside(&world.lock().unwrap().maint_started) {
                            break;
                        }
                    }
                }
            }
            std::mem::forget(build);
        });
        rt.shutdown_background();
    })
    .await
    .unwrap();
}

/// [4.3-G, C138(8)] A build's scratch tree never outlives its note: the
/// note is written before the scratch tree is made, and removed only once
/// the scratch tree's removal answered. A Hub killed inside either step
/// leaves the note, and the next Hub's housekeeping removes the scratch
/// tree by it and then the note. So no scratch tree without a note is
/// left by construction, which is why the housekeeping finds them by
/// their notes. Mutation caught: the note removed before its scratch
/// tree, or written after it was made.
#[tokio::test]
async fn a_scratch_tree_never_outlives_its_note() {
    if as_root() {
        return;
    }
    // Killed while the scratch tree is made, and while it is removed after
    // the build (the second `remove` of it: the first is the clean-up
    // before the build).
    let scratch_removes = |started: &[String]| {
        started
            .iter()
            .filter(|c| c.contains(" remove ") && c.contains(" build-"))
            .count()
    };
    for (op, from, at) in [
        (
            "mkdir /build-",
            1,
            Box::new(|s: &[String]| {
                s.iter()
                    .any(|c| c.contains(" mkdir ") && c.contains("/build-"))
            }) as Box<dyn Fn(&[String]) -> bool + Send>,
        ),
        (
            "remove build-",
            2,
            Box::new(move |s: &[String]| scratch_removes(s) >= 2),
        ),
    ] {
        let mut place = Place::new();
        with_python_image(&mut place);
        let backend = established(&place).await;
        let space = SpaceId::new();
        place.records.add_space(space);
        let spec = planned(&place, &backend, space).await;
        drop(backend);
        place.fake.set(|k| {
            k.maint_delay = Some((op.to_owned(), 60_000));
            k.maint_delay_from = from;
        });
        killed_inside(&place, spec.clone(), at).await;
        let (note, _) = env_files(&place, &spec.key);
        assert!(note.is_file(), "killed inside `{op}`: the note is there");
        let noted: Value = serde_json::from_slice(&std::fs::read(&note).unwrap()).unwrap();
        let scratch = format!("build-{}", noted["build"].as_str().unwrap());
        // The next Hub: its housekeeping removes the scratch tree by the
        // note, then the note.
        place.fake.set(|k| k.maint_delay = None);
        let before = place.fake.world.lock().unwrap().maint_started.len();
        let backend = established(&place).await;
        backend.housekeeping().await.unwrap();
        let started = place.fake.world.lock().unwrap().maint_started[before..].to_vec();
        assert!(
            started
                .iter()
                .any(|c| c.contains(" remove ") && c.contains(&scratch)),
            "killed inside `{op}`: {started:?}"
        );
        assert!(!note.exists(), "killed inside `{op}`");
    }
}

/// [C147(1)] A build under a claimed tree name (`<key>.<number>`) may be
/// another member's, on a data directory the members share: the
/// housekeeping of a member that is not building it leaves its note, its
/// scratch tree and its tree alone. Only the removal that retention or a
/// start's release asks for (`remove_environment`) puts it right. A note
/// under a bare name, which no member builds under any more, is still put
/// right by the housekeeping and by `heal_bare` at a start. Mutation
/// caught: the housekeeping healing every noted key.
#[tokio::test]
async fn a_housekeeping_leaves_the_build_of_a_claimed_tree_to_the_removal_that_asks() {
    use openseat_exec::backend::Environments;
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let mut spec = planned(&place, &backend, space).await;
    let bare = spec.key.clone();
    spec.key = format!("{bare}.1");
    drop(backend);
    place.fake.set(|k| {
        k.maint_delay = Some(("mkdir /build-".to_owned(), 60_000));
        k.maint_delay_from = 1;
    });
    killed_inside(&place, spec.clone(), |s: &[String]| {
        s.iter()
            .any(|c| c.contains(" mkdir ") && c.contains("/build-"))
    })
    .await;
    let (note, _) = env_files(&place, &spec.key);
    assert!(note.is_file(), "the note of the build is there");
    // Another member's housekeeping, and the start's heal of bare names.
    place.fake.set(|k| k.maint_delay = None);
    let before = place.fake.world.lock().unwrap().maint_started.len();
    let backend = established(&place).await;
    backend.housekeeping().await.unwrap();
    assert!(backend.heal_bare().await.is_empty());
    let started = place.fake.world.lock().unwrap().maint_started[before..].to_vec();
    assert!(note.is_file(), "the housekeeping left the note");
    assert!(
        !started.iter().any(|c| c.contains(" remove ")),
        "nothing was removed: {started:?}"
    );
    // The removal that is asked for puts it right.
    backend.remove(&spec.key, None).await.unwrap();
    assert!(!note.exists(), "the removal put the build right");
}

// ---------------------------------------------------------------------
// Runs (4.3-H)

/// A run's spec in a new space, of the configured image, with a working
/// copy and an output directory named by `OUT`.
fn run_spec(place: &Place, command: &[&str]) -> openseat_types::spec::RunSpec {
    use openseat_types::id::{InstanceId, RunId, VersionId};
    let layout = &place.settings.layout;
    let (run_id, space) = (RunId::new(), SpaceId::new());
    place.records.add_space(space);
    let (work, output) = (layout.run_work(run_id), layout.run_output(run_id));
    openseat_types::spec::RunSpec {
        run_id,
        instance_id: InstanceId::new(),
        space_id: space,
        version_id: VersionId::new(),
        command: command.iter().map(|w| (*w).to_owned()).collect(),
        env: BTreeMap::from([
            ("OUT".to_owned(), output.to_string_lossy().into_owned()),
            ("RUN_SECRET".to_owned(), "secret-of-the-run-0451".to_owned()),
        ]),
        workdir: work.clone(),
        bundle_path: place.bundle.clone(),
        env_path: None,
        interpreter_path: None,
        space_data_path: place.root.path().join("space-data"),
        work_path: Some(work),
        output_path: Some(output),
        tool_paths: Vec::new(),
        limits: openseat_types::spec::Limits {
            cpu: 1.0,
            memory: openseat_types::units::ByteSize::from_gib(1),
            pids: 64,
        },
        network: Network::Deny,
        loopback: false,
        timeout: openseat_types::units::Duration::from_secs(60),
        state: None,
        params_file: Some("{\"n\":7}\n".to_owned()),
        image: Some(IMAGE_REF.into()),
        volumes: Vec::new(),
    }
}

fn run_ref(spec: &openseat_types::spec::RunSpec) -> openseat_exec::backend::RunRef {
    openseat_exec::backend::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    }
}

fn run_log_of(place: &Place, spec: &openseat_types::spec::RunSpec) -> String {
    let path = openseat_exec::runs::run_log(&place.settings.layout, spec.run_id);
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

fn note_of(place: &Place, spec: &openseat_types::spec::RunSpec) -> PathBuf {
    place
        .settings
        .layout
        .data_dir()
        .join(kind::runs::RUNS_DIR)
        .join(spec.run_id.to_string())
}

/// Waits a little for a status other than running.
async fn ended_status(
    backend: &PodmanBackend,
    run: &openseat_exec::backend::RunRef,
) -> openseat_types::spec::RunStatus {
    // Up to 60 s: the fake writes a run's log after its start answered.
    for _ in 0..3000 {
        let status = backend.run_status(run).await.unwrap();
        if status != openseat_types::spec::RunStatus::Running {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("run {run} still running");
}

fn binds(body: &Value) -> Vec<(String, bool)> {
    body["mounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["type"] == "bind")
        .map(|m| {
            let ro = m["options"].as_array().unwrap().iter().any(|o| o == "ro");
            (m["destination"].as_str().unwrap().to_owned(), !ro)
        })
        .collect()
}

/// [C91, C141(2)] The moving deadline of a run is a file in its Hub socket
/// directory, the one directory of the run that the container sees
/// read-only and that the workload cannot make or remove entries in: one
/// line with the clock and the second, put in place whole and again by
/// the next arming. Nothing of it is in the run's own directory, which the
/// run writes. For a run whose directory is gone nothing is made: the run
/// is over, and what is made for it would stay.
#[tokio::test]
async fn the_moving_deadline_of_a_run_is_a_file_beside_its_socket_which_the_run_cannot_change() {
    use std::os::unix::fs::MetadataExt;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = run_spec(&place, &["/bin/sh", "-c", "echo hi"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let id = &spec.instance_id;
    let file = place.trees.run_h.join(id.as_str()).join("deadline");
    assert!(!file.exists(), "no deadline is there before one is given");
    let grace = Duration::from_secs(120);
    let armed = backend
        .move_run_deadline(&run, Duration::from_secs(4242), grace)
        .await
        .unwrap();
    assert_eq!(armed, openseat_exec::backend::DeadlineSet::Armed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "boottime 4242\n");
    assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o7777, 0o644);
    // The next arming puts the new line in place and leaves no other file.
    backend
        .move_run_deadline(&run, Duration::from_secs(5000), grace)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "boottime 5000\n");
    let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| n == "deadline" || n == "l" || n == "deadline-read"),
        "only the log's socket and the deadline are there: {names:?}"
    );
    // A run whose container an earlier release made has no note that its
    // shim reads the file: nothing is armed, nothing is written (C153(1)).
    let note = file.parent().unwrap().join("deadline-read");
    assert!(note.exists(), "the start wrote the note");
    std::fs::remove_file(&note).unwrap();
    let older = backend
        .move_run_deadline(&run, Duration::from_secs(7000), grace)
        .await
        .unwrap();
    assert_eq!(older, openseat_exec::backend::DeadlineSet::NotGoing);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "boottime 5000\n");
    std::fs::write(&note, b"").unwrap();
    // Not in the directory the run writes.
    assert!(
        !place
            .trees
            .run_i
            .join(id.as_str())
            .join("deadline")
            .exists()
    );
    // The file is in the directory the container is given read-only.
    let body = instance_body(&place, &container_name(id));
    let sockets = format!("{RUN_ROOT}/h/{id}");
    assert!(binds(&body).contains(&(sockets.clone(), false)));
    // A run that is over and removed is given nothing, and no directory
    // is made for it.
    let _ = ended_status(&backend, &run).await;
    backend.remove_run(&run).await.unwrap();
    assert!(!place.trees.run_h.join(id.as_str()).exists());
    let answer = backend
        .move_run_deadline(&run, Duration::from_secs(6000), grace)
        .await
        .unwrap();
    assert_eq!(
        answer,
        openseat_exec::backend::DeadlineSet::NotGoing,
        "a run with no directory has nothing to read a deadline"
    );
    assert!(!place.trees.run_h.join(id.as_str()).exists());
}

/// [C112, C139(6)] A run the shim ended at its moving deadline reads as
/// ended at the deadline where the Hub cannot read the shim's exit record,
/// as on a real host (the record is the space's file, 0640): the Hub wrote
/// the deadline itself, beside the run's socket, and Podman says that the
/// container ended by `TERM` after it. The same status before the deadline
/// came is the run's own failure.
#[tokio::test]
async fn a_run_ended_at_its_moving_deadline_reads_so_without_the_shims_record() {
    use openseat_types::spec::{RunEnd, RunStatus};
    if as_root() {
        return;
    }
    let boot = || {
        let at = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        Duration::from_secs(u64::try_from(at.tv_sec).unwrap_or(0))
    };
    let grace = Duration::from_secs(120);
    let place = Place::new();
    let backend = established(&place).await;
    // The fake ends a run by `TERM` once it started, and writes no record.
    place.fake.set(|k| k.run_exits = Some(143));

    // Its deadline is still to come: the run's own end.
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let armed = backend
        .move_run_deadline(&run, boot() + Duration::from_secs(3600), grace)
        .await
        .unwrap();
    assert_eq!(armed, openseat_exec::backend::DeadlineSet::Armed);
    assert_eq!(
        ended_status(&backend, &run).await,
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(143)
        }
    );
    backend.remove_run(&run).await.unwrap();

    // Its deadline had come when the container ended: the deadline's end.
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let armed = backend
        .move_run_deadline(&run, boot().saturating_sub(Duration::from_secs(30)), grace)
        .await
        .unwrap();
    assert_eq!(armed, openseat_exec::backend::DeadlineSet::Armed);
    let exit = place
        .trees
        .run_i
        .join(spec.instance_id.as_str())
        .join("exit");
    assert!(!exit.exists(), "no record of the shim is there to read");
    assert_eq!(
        ended_status(&backend, &run).await,
        RunStatus::Ended {
            end: RunEnd::Deadline,
            exit_code: None
        }
    );
    backend.remove_run(&run).await.unwrap();
}

/// [4.3-H] A run's container: an instance's shape in every respect a
/// probe covers (its id, network, capabilities and limits), its working
/// copy and output as the space's own trees, its log through a socket in
/// its Hub socket directory, its time limit as the shim's deadline; no
/// maker label (it outlives the Hub). It ends by itself with 0: a success,
/// its log kept by the Hub, its output crossed out, checked and the Hub's;
/// the same answers asked again; removed, nothing of it is left but its
/// log.
#[tokio::test]
async fn a_run_is_made_as_planned_succeeds_and_hands_over_its_output() {
    use openseat_types::spec::{OutputTree, RunEnd, RunStatus};
    use std::os::unix::fs::MetadataExt;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let produced = place.root.path().join("produced");
    std::fs::create_dir_all(produced.join("sub")).unwrap();
    std::fs::write(produced.join("index.html"), "<p>hello</p>\n").unwrap();
    std::fs::write(produced.join("sub/a.txt"), "data\n").unwrap();
    place.fake.set(|k| k.run_output = Some(produced.clone()));
    let spec = run_spec(&place, &["/bin/sh", "-c", "echo hi > \"$OUT/x\""]);
    let run = run_ref(&spec);
    assert_eq!(backend.run_was_started(&run).await, Some(false));
    let started = backend.start_run(spec.clone()).await.unwrap();
    assert_eq!(started, run);
    let name = container_name(&spec.instance_id);
    let body = instance_body(&place, &name);
    let (id, space, run_id) = (&spec.instance_id, spec.space_id, spec.run_id);
    assert_eq!(body["labels"][ROLE_LABEL], "run");
    assert_eq!(body["labels"]["openseat.run"], run_id.to_string());
    assert_eq!(body["labels"][SPACE_LABEL], space.to_string());
    assert_eq!(body["labels"][INSTANCE_LABEL], id.to_string());
    assert!(body["labels"].get("openseat.maker").is_none());
    let (run_dir, sockets) = (format!("{RUN_ROOT}/i/{id}"), format!("{RUN_ROOT}/h/{id}"));
    let (work, output) = (
        format!("{DATA_ROOT}/data/runs/{run_id}/work"),
        format!("{DATA_ROOT}/data/runs/{run_id}/output"),
    );
    let command: Vec<&str> = body["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    // The run's trees, watched (C140(2)): the work copy by the bundle's
    // limits and the output's, the output by its own.
    let (out_limits, bundle) = (place.settings.output_limits, place.settings.bundle_limits);
    let watch_work = format!(
        "{}:{}:{work}",
        bundle.max_bytes + out_limits.size,
        bundle.max_entries + out_limits.files
    );
    let watch_output = format!("{}:{}:{output}", out_limits.size, out_limits.files);
    assert_eq!(
        command,
        [
            "exec",
            "--env",
            &format!("{run_dir}/env"),
            "--log",
            &format!("{sockets}/l"),
            "--exit",
            &format!("{run_dir}/exit"),
            "--deadline",
            "60",
            // The moving deadline's file is in the Hub socket directory,
            // which the run sees read-only (C141(2), L3).
            "--deadline-file",
            &format!("{sockets}/deadline"),
            "--watch",
            &watch_work,
            "--watch",
            &watch_output,
            "--",
            "/bin/sh",
            "-c",
            "echo hi > \"$OUT/x\"",
        ]
    );
    assert_eq!(body["work_dir"], work);
    let mounts = binds(&body);
    for (path, writable) in [
        (run_dir.clone(), true),
        (sockets.clone(), false),
        (work.clone(), true),
        (output.clone(), true),
        (format!("{DATA_ROOT}/data/spaces/{space}"), true),
    ] {
        assert!(
            mounts.contains(&(path.clone(), writable)),
            "{path} in {mounts:?}"
        );
    }
    assert!(
        !mounts
            .iter()
            .any(|(p, _)| p.starts_with(&format!("{DATA_ROOT}/logs"))),
        "no log file is mounted: {mounts:?}"
    );
    // The secret and the output's path, put right, in the environment file.
    assert!(!body.to_string().contains("secret-of-the-run-0451"));
    let env = std::fs::read_to_string(place.trees.run_i.join(id.as_str()).join("env")).unwrap();
    assert!(env.contains("RUN_SECRET"), "{env}");
    assert!(env.contains(&output), "{env}");
    // The working copy crossed in, and the Hub's copy is gone.
    assert!(
        place
            .fake
            .world
            .lock()
            .unwrap()
            .maint_started
            .iter()
            .any(|c| c.contains("unpack") && c.contains(&work)),
    );
    assert!(!place.settings.layout.run_work(run_id).exists());
    // The probes' shape: an instance of the same space is made alike.
    let mut instance = place.spec_in(space, Network::Deny);
    instance.command = vec!["/bin/true".into()];
    backend.start(instance.clone()).await.unwrap();
    let other = instance_body(&place, &container_name(&instance.instance_id));
    for key in [
        "user",
        "netns",
        "cap_add",
        "cap_drop",
        "resource_limits",
        "seccomp_profile_path",
        "no_new_privileges",
        "userns",
        "selinux_opts",
        "read_only_filesystem",
        "image",
    ] {
        assert_eq!(body[key], other[key], "{key}");
    }
    // Run's own state: ended by itself with 0.
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    let status = ended_status(&backend, &run).await;
    let success = RunStatus::Ended {
        end: RunEnd::Success,
        exit_code: Some(0),
    };
    assert_eq!(status, success);
    assert!(run_log_of(&place, &spec).contains("hello from the run"));
    let finished = backend.finish_run(&run, true).await.unwrap();
    let hub_output = place.settings.layout.run_output(run_id);
    assert_eq!(finished.status, success);
    assert_eq!(
        finished.output,
        OutputTree::Accepted {
            path: hub_output.clone(),
            size: 18,
            files: 2,
        }
    );
    for (path, mode) in [
        (hub_output.clone(), 0o700),
        (hub_output.join("sub"), 0o500),
        (hub_output.join("index.html"), 0o400),
    ] {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.uid(), me(), "{}", path.display());
        assert_eq!(meta.mode() & 0o7777, mode, "{}", path.display());
    }
    // The same answers again, from the note.
    assert_eq!(backend.finish_run(&run, true).await.unwrap(), finished);
    assert_eq!(backend.run_status(&run).await.unwrap(), success);
    // The runner moves the output to its place (`store_output`) before it
    // removes the run: the run's removal removes the run's own directory,
    // where the output was handed over.
    let published = place
        .settings
        .layout
        .outputs(spec.space_id)
        .join(run_id.to_string());
    std::fs::create_dir_all(published.parent().unwrap()).unwrap();
    std::fs::rename(&hub_output, &published).unwrap();
    // A finished run's trees are gone; its container waits for removal.
    let removes = |place: &Place| {
        place
            .fake
            .world
            .lock()
            .unwrap()
            .maint_started
            .iter()
            .filter(|c| c.contains(" remove ") && c.contains(&run_id.to_string()))
            .count()
    };
    assert!(removes(&place) >= 1);
    assert!(place.fake.id_of(&name).is_some());
    let evidence = backend.run_evidence(&run).await;
    assert!(
        evidence.contains("ExitCode Some(0)") && evidence.contains("stopped false"),
        "{evidence}"
    );
    backend.remove_run(&run).await.unwrap();
    assert!(!backend.run_tree_left(run_id).await.unwrap());
    assert!(backend.run_evidence(&run).await.contains("(status 404)"));
    assert!(place.fake.id_of(&name).is_none());
    assert!(!place.trees.run_i.join(id.as_str()).exists());
    assert!(!place.trees.run_h.join(id.as_str()).exists());
    assert!(!place.settings.layout.run_scratch(run_id).exists());
    assert!(!note_of(&place, &spec).exists());
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    assert_eq!(backend.run_was_started(&run).await, Some(false));
    backend.remove_run(&run).await.unwrap();
    assert!(run_log_of(&place, &spec).contains("hello from the run"));
    // The published output outlives the run's removal.
    assert!(published.join("index.html").is_file());
    // Retention (C139(9)): the published output, read-only as it is
    // handed over, is removed by the runner's own path for it, by the
    // Hub's user alone, after the run is gone.
    openseat_exec::runs::remove_tree(&published).expect("retention removes the output");
    assert!(std::fs::symlink_metadata(&published).is_err());
}

/// [C140(2)] A run's shim watches its working copy and its output: the
/// output by `limits.output_size` and `limits.output_files`, the working
/// copy by the bundle's limits and the output's. The shim's own status
/// for a tree past its limits (251), with no record the Hub can read (as
/// on a real host, and here: the fake's container writes none), is the
/// end `tree_limit`, with no exit status, and no output is handed over; a
/// record that says the limit did not end it is the unit test of
/// `run_end`'s (C157(3)). Mutation caught: the status read as a failure
/// of the content.
#[tokio::test]
async fn a_run_past_its_trees_limits_ends_tree_limit() {
    use openseat_types::spec::{OutputTree, RunEnd, RunStatus};
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place
        .fake
        .set(|k| k.run_exits = Some(i64::from(openseat_shim::watch::TREE_LIMIT_STATUS)));
    let spec = run_spec(&place, &["/bin/true"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let body = instance_body(&place, &container_name(&spec.instance_id)).to_string();
    let (output, bundle) = (place.settings.output_limits, place.settings.bundle_limits);
    let run_dir = format!(
        "{}/data/runs/{}",
        openseat_types::podman::DATA_ROOT,
        spec.run_id
    );
    for watched in [
        format!(
            "\"--watch\",\"{}:{}:{run_dir}/work\"",
            bundle.max_bytes + output.size,
            bundle.max_entries + output.files
        ),
        format!(
            "\"--watch\",\"{}:{}:{run_dir}/output\"",
            output.size, output.files
        ),
    ] {
        assert!(body.contains(&watched), "{watched} not in {body}");
    }
    let ended = RunStatus::Ended {
        end: RunEnd::TreeLimit,
        exit_code: None,
    };
    assert_eq!(ended_status(&backend, &run).await, ended);
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert_eq!(finished.status, ended);
    assert_eq!(finished.output, OutputTree::None);
    backend.remove_run(&run).await.unwrap();
}

/// [4.3-H] A run that fails: Podman's status, and no output is handed
/// over. One never known: lost, and stopping or removing it is fine.
#[tokio::test]
async fn a_failed_run_hands_over_nothing_and_an_unknown_one_is_lost() {
    use openseat_types::spec::{OutputTree, RunEnd, RunFinished, RunStatus};
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.run_exits = Some(3));
    let spec = run_spec(&place, &["/bin/false"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let failed = RunStatus::Ended {
        end: RunEnd::Failed,
        exit_code: Some(3),
    };
    assert_eq!(ended_status(&backend, &run).await, failed);
    assert_eq!(
        backend.finish_run(&run, true).await.unwrap(),
        RunFinished {
            status: failed,
            output: OutputTree::None
        }
    );
    assert!(!place.settings.layout.run_output(spec.run_id).exists());
    assert!(
        !place
            .fake
            .world
            .lock()
            .unwrap()
            .maint_started
            .iter()
            .any(|c| c.contains(" pack ")),
        "a failed run's output is never crossed out"
    );
    backend.remove_run(&run).await.unwrap();
    let unknown = run_ref(&run_spec(&place, &["/bin/true"]));
    assert_eq!(backend.run_status(&unknown).await.unwrap(), RunStatus::Lost);
    assert_eq!(backend.run_was_started(&unknown).await, Some(false));
    backend.stop_run(&unknown, Duration::ZERO).await.unwrap();
    backend.remove_run(&unknown).await.unwrap();
}

/// [4.3-H] A stop the Hub asks for reads as a stop (C136(3)); a run that
/// goes is not removed; stopping twice is fine.
#[tokio::test]
async fn a_stopped_run_reads_as_stopped() {
    use openseat_types::spec::{RunEnd, RunStatus};
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    assert!(backend.remove_run(&run).await.is_err());
    backend
        .stop_run(&run, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        RunStatus::Ended {
            // C139(6): as the helper answers a stop: no status.
            end: RunEnd::Stopped,
            exit_code: None
        }
    );
    backend.stop_run(&run, Duration::ZERO).await.unwrap();
    // A status of 143 the Hub did not ask for, with no claim: a failure.
    let other = run_spec(&place, &["/bin/sleep", "300"]);
    let other_run = run_ref(&other);
    backend.start_run(other.clone()).await.unwrap();
    place.fake.end(&container_name(&other.instance_id), 143);
    assert_eq!(
        backend.run_status(&other_run).await.unwrap(),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(143)
        }
    );
}

/// Runs `finish_run` of `run` on a backend of its own, in a runtime of its
/// own, until `inside` says the fake is in the maintenance operation the
/// test waits for; then the runtime is shut down with every task of it,
/// as a killed Hub's.
async fn killed_finishing(
    place: &Place,
    run: openseat_exec::backend::RunRef,
    inside: impl Fn(&[String]) -> bool + Send + 'static,
) {
    let (settings, host, records) = (
        place.settings.clone(),
        place.host.clone(),
        place.records.clone(),
    );
    let world = place.fake.world.clone();
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let backend: &'static PodmanBackend =
                Box::leak(Box::new(PodmanBackend::new(settings, host, records)));
            backend.establish().await.unwrap();
            let mut finish = Box::pin(backend.finish_run(&run, true));
            loop {
                tokio::select! {
                    ended = &mut finish => panic!(
                        "the finish ended before the kill: {ended:?} {:?}",
                        world.lock().unwrap().maint_started
                    ),
                    () = tokio::time::sleep(Duration::from_millis(10)) => {
                        if inside(&world.lock().unwrap().maint_started) {
                            break;
                        }
                    }
                }
            }
            std::mem::forget(finish);
        });
        rt.shutdown_background();
    })
    .await
    .unwrap();
}

/// [4.3-H, C139(1), H1] A good output is never lost to a crash: a Hub
/// stopped at each step of finishing a run (inside the crossing of its
/// output; inside the removal of its tree, after the record; and with
/// the record not writable) ends, when it finishes again, with the same
/// published output. Mutation caught: the run's tree removed before the
/// record is written (the next finish finds no output and hands over
/// nothing).
#[tokio::test]
async fn a_good_output_is_never_lost_to_a_stop_while_finishing() {
    use openseat_types::spec::{OutputTree, RunEnd, RunStatus};
    use std::os::unix::fs::PermissionsExt as _;
    if as_root() {
        return;
    }
    let produced_tree = |place: &Place| {
        let produced = place.root.path().join("produced");
        std::fs::create_dir_all(&produced).unwrap();
        std::fs::write(produced.join("index.html"), "<p>hello</p>\n").unwrap();
        place.fake.set(|k| k.run_output = Some(produced.clone()));
    };
    let success = RunStatus::Ended {
        end: RunEnd::Success,
        exit_code: Some(0),
    };
    let ops = |place: &Place| place.fake.world.lock().unwrap().maint_started.clone();
    for op in ["pack", "remove"] {
        let place = Place::new();
        produced_tree(&place);
        let backend = established(&place).await;
        let spec = run_spec(&place, &["/bin/true"]);
        let run = run_ref(&spec);
        backend.start_run(spec.clone()).await.unwrap();
        assert_eq!(ended_status(&backend, &run).await, success);
        drop(backend);
        let id = spec.run_id.to_string();
        let before = ops(&place).len();
        place.fake.set(|k| {
            k.maint_delay = Some((format!("{op} {id}"), 60_000));
            k.maint_delay_from = 1;
        });
        let (id2, op2) = (id.clone(), op.to_owned());
        killed_finishing(&place, run.clone(), move |s: &[String]| {
            s[before.min(s.len())..]
                .iter()
                .any(|c| c.split(' ').nth(1) == Some(op2.as_str()) && c.contains(&id2))
        })
        .await;
        place.fake.set(|k| k.maint_delay = None);
        // The next Hub finishes it: the same output.
        let backend = established(&place).await;
        let finished = backend.finish_run(&run, true).await.unwrap();
        assert_eq!(finished.status, success, "stopped inside `{op}`");
        assert_eq!(
            finished.output,
            OutputTree::Accepted {
                path: place.settings.layout.run_output(spec.run_id),
                size: 13,
                files: 1,
            },
            "stopped inside `{op}`"
        );
        assert_eq!(backend.finish_run(&run, true).await.unwrap(), finished);
        // R1: the runner moves the output to its place, and the Hub stops
        // before it records the run's end. The next Hub's finish answers
        // that there is no output left to take, so that the runner keeps
        // the one it moved; it never names the old place again. Mutation
        // caught: the stored record answered as it was.
        let moved = place.root.path().join(format!("moved-{op}"));
        std::fs::rename(place.settings.layout.run_output(spec.run_id), &moved).unwrap();
        drop(backend);
        let backend = established(&place).await;
        let again = backend.finish_run(&run, true).await.unwrap();
        assert_eq!(again.status, success, "stopped inside `{op}`");
        assert_eq!(again.output, OutputTree::None, "stopped inside `{op}`");
        assert_eq!(
            std::fs::read_to_string(moved.join("index.html")).unwrap(),
            "<p>hello</p>\n"
        );
        backend.remove_run(&run).await.unwrap();
    }

    // The record cannot be written: the finish fails, the tree stays, and
    // the next finish publishes the output.
    let place = Place::new();
    produced_tree(&place);
    let backend = established(&place).await;
    let spec = run_spec(&place, &["/bin/true"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    assert_eq!(ended_status(&backend, &run).await, success);
    let note = note_of(&place, &spec);
    std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o500)).unwrap();
    let removes = |place: &Place| {
        ops(place)
            .iter()
            .filter(|c| {
                c.split(' ').nth(1) == Some("remove") && c.contains(&spec.run_id.to_string())
            })
            .count()
    };
    let removed_before = removes(&place);
    assert!(backend.finish_run(&run, true).await.is_err());
    assert_eq!(
        removes(&place),
        removed_before,
        "the run's tree is not removed before its record is written"
    );
    std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o700)).unwrap();
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert_eq!(finished.status, success);
    assert!(
        matches!(finished.output, OutputTree::Accepted { files: 1, .. }),
        "{finished:?}"
    );
    backend.remove_run(&run).await.unwrap();
}

/// [4.3-H, C139(5), H7] A removal acts on the container the run's own note
/// names, not on the instance id it is asked with (the runner's sweep asks
/// with a made-up one for a run whose row is gone), and only when that
/// container is the run's and has ended. Mutation caught: the asked id
/// used, which found nothing and deleted the running container by the
/// note.
#[tokio::test]
async fn a_removal_acts_on_the_container_the_runs_note_names() {
    use openseat_types::id::InstanceId;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    backend.start_run(spec.clone()).await.unwrap();
    let name = container_name(&spec.instance_id);
    let swept = openseat_exec::backend::RunRef {
        run_id: spec.run_id,
        instance_id: InstanceId::new(),
    };
    let e = backend.remove_run(&swept).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::RunLost, "{e}");
    assert!(place.fake.id_of(&name).is_some(), "a running run is kept");
    assert!(note_of(&place, &spec).exists());
    backend
        .stop_run(&run_ref(&spec), Duration::ZERO)
        .await
        .unwrap();
    backend.remove_run(&swept).await.unwrap();
    assert!(place.fake.id_of(&name).is_none());
    assert!(!note_of(&place, &spec).exists());
}

/// [4.3-H, C139(5), DH1] Not seen is not gone, for runs: the runtime's 404
/// for a run's container is "lost" only when the scope noted for the run
/// is empty or gone; while it still holds processes the run is not
/// decided. A container under the note's name whose labels name another
/// run is never removed. Mutation caught: a 404 read as lost whatever the
/// scope.
#[tokio::test]
async fn a_run_the_runtime_forgot_is_lost_only_once_its_scope_is_empty() {
    use openseat_types::spec::RunStatus;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    let name = container_name(&spec.instance_id);
    let id = place.fake.id_of(&name).unwrap();
    let scope = std::fs::read_to_string(note_of(&place, &spec).join("scope")).unwrap();
    assert_eq!(scope, scope_of(&id), "the scope is noted at the start");
    let events = place
        .host
        .cgroup_root
        .join(scope.trim_start_matches('/'))
        .join("cgroup.events");
    assert!(
        std::fs::read_to_string(&events)
            .unwrap()
            .contains("populated 1")
    );
    // The runtime forgets the container; its scope still holds processes.
    place.fake.remove(&name);
    let e = backend.run_status(&run).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(e.message.contains("still holds processes"), "{e}");
    // R14: nor are its trees removed meanwhile.
    let e = backend.remove_run(&run).await.unwrap_err();
    assert!(e.message.contains("trees are not removed"), "{e}");
    assert!(note_of(&place, &spec).exists());
    // Empty: lost.
    std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    // A container of another run under the note's name: never removed.
    place.fake.plant(
        &name,
        json!({ "openseat.run": openseat_types::id::RunId::new().to_string() }),
        "exited",
    );
    let e = backend.remove_run(&run).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(place.fake.id_of(&name).is_some());

    // R5: no scope noted (a Hub stopped before it noted one, a host
    // without the manager's cgroup, a run of an earlier release): the 404
    // decides nothing, and the trees stay. Mutation caught: no scope read
    // as "it never ran".
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    std::fs::remove_file(note_of(&place, &spec).join("scope")).unwrap();
    let name = container_name(&spec.instance_id);
    place.fake.remove(&name);
    let e = backend.run_status(&run).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    assert!(e.message.contains("no scope was noted"), "{e}");
    assert!(backend.remove_run(&run).await.is_err());
    assert!(note_of(&place, &spec).exists());
    // A note that says nothing was made: lost, and removed.
    std::fs::write(note_of(&place, &spec).join("not-made"), "").unwrap();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    backend.remove_run(&run).await.unwrap();
    assert!(!note_of(&place, &spec).exists());
}

/// [4.3-H] A run still going long past its time limit and the shim's
/// grace (a shim that did not keep its deadline) is ended by the Hub,
/// and reads as ended at its limit.
#[tokio::test]
async fn a_run_long_past_its_limit_is_ended_by_the_hub() {
    use openseat_types::spec::{RunEnd, RunStatus};
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| {
        k.run_exits = None;
        k.run_started_ago = Duration::from_secs(120);
    });
    let mut spec = run_spec(&place, &["/bin/sleep", "300"]);
    spec.timeout = openseat_types::units::Duration::from_secs(2);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let body = instance_body(&place, &container_name(&spec.instance_id));
    assert!(body.to_string().contains("\"--deadline\",\"2\""), "{body}");
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    assert!(
        place
            .fake
            .timed()
            .iter()
            .any(|(_, c)| c.contains("/kill") && c.contains("signal=9")),
        "{:?}",
        place.fake.timed()
    );
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        RunStatus::Ended {
            // C139(6): an end the Hub decided carries no status, as the
            // helper's answers do.
            end: RunEnd::TimedOut,
            exit_code: None
        }
    );
    // One within its limit is never ended by the Hub.
    place
        .fake
        .set(|k| k.run_started_ago = Duration::from_secs(1));
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    let kills = place
        .fake
        .timed()
        .iter()
        .filter(|(_, c)| c.contains("/kill"))
        .count();
    backend.start_run(spec).await.unwrap();
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    assert_eq!(
        place
            .fake
            .timed()
            .iter()
            .filter(|(_, c)| c.contains("/kill"))
            .count(),
        kills
    );
}

/// [4.3-H] A run outlives the Hub (C136(2)): a new backend object finds
/// it going, listens for its log again at the same socket, and reads how
/// it ended.
#[tokio::test]
async fn a_run_outlives_the_hub_and_its_log_is_taken_up_again() {
    use openseat_types::spec::{RunEnd, RunStatus};
    use std::io::Write;
    if as_root() {
        return;
    }
    let place = Place::new();
    let first = established(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    first.start_run(spec.clone()).await.unwrap();
    assert_eq!(first.run_status(&run).await.unwrap(), RunStatus::Running);
    let socket = place.trees.run_h.join(spec.instance_id.as_str()).join("l");
    // The fake writes the run's first words after the start answered.
    for _ in 0..3000 {
        if run_log_of(&place, &spec).contains("hello from the run") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(first);
    // Until the dropped object's server is gone (R15: no fixed sleep).
    let mut gone = false;
    for _ in 0..1000 {
        if std::os::unix::net::UnixStream::connect(&socket).is_err() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(gone, "nothing listens once the backend object is gone");
    let second = established(&place).await;
    assert_eq!(second.run_status(&run).await.unwrap(), RunStatus::Running);
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    stream.write_all(b"after the restart\n").unwrap();
    drop(stream);
    let mut log = String::new();
    for _ in 0..1000 {
        log = run_log_of(&place, &spec);
        if log.contains("after the restart") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        log.contains("hello from the run") && log.contains("after the restart"),
        "{log}"
    );
    // R7: the time no Hub read the log is said, before what came after.
    let said = log
        .find("the Hub was not reading this log")
        .unwrap_or_else(|| panic!("the gap is not said: {log}"));
    assert!(said < log.find("after the restart").unwrap(), "{log}");
    place.fake.end(&container_name(&spec.instance_id), 0);
    assert_eq!(
        second.run_status(&run).await.unwrap(),
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
}

/// [4.3-H] A run's log is bounded by the Hub (C138(1)): past its cap the
/// rest is dropped, after a line that says so.
#[tokio::test]
async fn a_runs_log_is_cut_at_its_cap() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    // C139(3): the cap is the configured log limit and the margin.
    let cap = kind::runs::run_log_cap(place.settings.run_log_limit);
    assert_eq!(cap, (1 << 20) + kind::runs::RUN_LOG_MARGIN);
    place
        .fake
        .set(|k| k.run_writes = vec![b'x'; usize::try_from(cap).unwrap() + (2 << 20)]);
    let spec = run_spec(&place, &["/bin/true"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    ended_status(&backend, &run).await;
    backend.finish_run(&run, false).await.unwrap();
    let path = openseat_exec::runs::run_log(&place.settings.layout, spec.run_id);
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(size > cap && size < cap + 4096, "{size}");
    let bytes = std::fs::read(&path).unwrap();
    let tail = String::from_utf8_lossy(&bytes[bytes.len() - 200..]).into_owned();
    assert!(tail.contains("the run's log is cut here"), "{tail}");
    assert!(tail.contains(&format!("at {cap} bytes")), "{tail}");
}

/// [4.3-H, C139(3), H9] The end of a run's log is not dropped without a
/// line: what a writer sent before the Hub stopped serving the log is
/// kept, and a writer still connected [`LOG_DRAIN`] after it is cut off
/// with a line saying the end may be missing. Mutation caught: the server
/// aborted at once (the last bytes lost, no line).
#[tokio::test]
async fn the_tail_of_a_runs_log_is_kept_or_said_to_be_missing() {
    use std::io::Write;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| {
        k.run_exits = None;
        k.run_writes = Vec::new();
    });
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    let socket = place
        .trees
        .run_h
        .join(spec.instance_id.as_str())
        .join(kind::runs::RUN_LOG_SOCKET);
    // A writer that sends its last line and stays connected, as a workload
    // whose child keeps the output open.
    let mut writer = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    writer.write_all(b"the last line of the run\n").unwrap();
    place.fake.end(&container_name(&spec.instance_id), 0);
    let began = std::time::Instant::now();
    backend.finish_run(&run, false).await.unwrap();
    assert!(
        began.elapsed() >= kind::runs::LOG_DRAIN,
        "{:?}",
        began.elapsed()
    );
    let log = run_log_of(&place, &spec);
    assert!(log.contains("the last line of the run"), "{log}");
    assert!(
        log.contains("the end of the run's log may be missing"),
        "{log}"
    );
    drop(writer);
}

/// [4.3-H] An output that holds what an output may not hold is refused
/// and names the entry (maintenance's refusal, read beside the archive,
/// or the Hub's check); one over its limits is too large; nothing outside
/// the output is touched, and a refused output is removed.
#[tokio::test]
async fn a_hostile_output_is_refused_and_names_its_entry() {
    use openseat_types::spec::OutputTree;
    use std::os::unix::fs::PermissionsExt;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let victim = place.root.path().join("victim");
    std::fs::write(&victim, "keep me\n").unwrap();
    type Make = Box<dyn Fn(&Path)>;
    let cases: Vec<(&str, Make)> = vec![
        (
            "pipe",
            Box::new(|o: &Path| {
                rustix::fs::mknodat(
                    rustix::fs::CWD,
                    o.join("pipe"),
                    rustix::fs::FileType::Fifo,
                    rustix::fs::Mode::from_raw_mode(0o644),
                    0,
                )
                .unwrap()
            }),
        ),
        (
            "setuid",
            Box::new(|o: &Path| {
                std::fs::write(o.join("setuid"), "x").unwrap();
                std::fs::set_permissions(o.join("setuid"), std::fs::Permissions::from_mode(0o4755))
                    .unwrap();
            }),
        ),
        (
            "twice",
            Box::new(|o: &Path| {
                std::fs::write(o.join("once"), "x").unwrap();
                std::fs::hard_link(o.join("once"), o.join("twice")).unwrap();
            }),
        ),
        (
            "passwd.html",
            Box::new({
                let victim = victim.clone();
                move |o: &Path| std::os::unix::fs::symlink(&victim, o.join("passwd.html")).unwrap()
            }),
        ),
    ];
    for (entry, make) in cases {
        let produced = place.root.path().join(format!("produced-{entry}"));
        std::fs::create_dir(&produced).unwrap();
        std::fs::write(produced.join("index.html"), "ok\n").unwrap();
        make(&produced);
        place.fake.set(|k| k.run_output = Some(produced.clone()));
        let spec = run_spec(&place, &["/bin/true"]);
        let run = run_ref(&spec);
        backend.start_run(spec.clone()).await.unwrap();
        ended_status(&backend, &run).await;
        let finished = backend.finish_run(&run, true).await.unwrap();
        // A file of two names is refused by whichever name the walk meets
        // first, in the directory's own order: ext4 orders a directory by
        // a hash seeded per filesystem, so either name may come first.
        let names: &[&str] = if entry == "twice" {
            &["once", "twice"]
        } else {
            &[entry]
        };
        assert!(
            matches!(&finished.output, OutputTree::Refused { reason }
                if names.iter().any(|n| reason.contains(n))),
            "{entry}: {finished:?}"
        );
        assert!(
            !place.settings.layout.run_output(spec.run_id).exists(),
            "{entry}"
        );
        backend.remove_run(&run).await.unwrap();
    }
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    // Over `output_size` (1 MiB here).
    let produced = place.root.path().join("produced-large");
    std::fs::create_dir(&produced).unwrap();
    std::fs::write(produced.join("big.bin"), vec![0u8; 2 << 20]).unwrap();
    place.fake.set(|k| k.run_output = Some(produced.clone()));
    let spec = run_spec(&place, &["/bin/true"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    ended_status(&backend, &run).await;
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::TooLarge { .. }),
        "{finished:?}"
    );
}

/// [4.3-H, C139(4), H3, H5] A fault of the Hub's side is not the
/// workload's refusal: a `pack` that failed reading or writing (its own
/// status, no refusal) is an error to be tried again, and the next finish
/// publishes the output; a full disk is "no space". "Too large" and
/// "refused" are told apart by the refusal's kind: an entry whose name
/// holds a limit's words is refused, not too large. Mutation caught: a
/// failed `pack` read as the output's refusal.
#[tokio::test]
async fn a_fault_of_packing_is_the_hubs_and_never_the_outputs_refusal() {
    use openseat_types::spec::OutputTree;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let produced = place.root.path().join("produced");
    std::fs::create_dir(&produced).unwrap();
    std::fs::write(produced.join("index.html"), "ok\n").unwrap();
    place.fake.set(|k| k.run_output = Some(produced.clone()));
    let spec = run_spec(&place, &["/bin/true"]);
    let run = run_ref(&spec);
    backend.start_run(spec.clone()).await.unwrap();
    ended_status(&backend, &run).await;
    place.fake.set(|k| {
        k.maint_status
            .insert("pack".into(), i64::from(openseat_shim::archive::PACK_FAULT));
    });
    let e = backend.finish_run(&run, true).await.unwrap_err();
    assert_ne!(e.code, ErrorCode::RunLost, "{e}");
    // R3: the error names the tree kept for the next try (the runner says
    // it after its tries; `jobs.rs` shows that it tries again).
    assert!(
        e.message
            .contains(&format!("data/runs/{}/output", spec.run_id)),
        "{e}"
    );
    assert!(!note_of(&place, &spec).join("finished.json").exists());
    place.fake.set(|k| {
        k.maint_status.insert(
            "pack".into(),
            i64::from(openseat_shim::archive::PACK_NO_SPACE),
        );
    });
    let other = run_spec(&place, &["/bin/true"]);
    let other_run = run_ref(&other);
    backend.start_run(other.clone()).await.unwrap();
    ended_status(&backend, &other_run).await;
    let finished = backend.finish_run(&other_run, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::NoSpace { .. }),
        "{finished:?}"
    );
    // Tried again once the fault is gone: the output is published.
    place.fake.set(|k| {
        k.maint_status.remove("pack");
    });
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::Accepted { files: 1, .. }),
        "{finished:?}"
    );
    // A hostile name with a limit's words: refused, not too large.
    let hostile = place.root.path().join("produced-hostile");
    std::fs::create_dir(&hostile).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        hostile.join("makes the tree larger than the 10 bytes allowed"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o644),
        0,
    )
    .unwrap();
    place.fake.set(|k| k.run_output = Some(hostile.clone()));
    let third = run_spec(&place, &["/bin/true"]);
    let third_run = run_ref(&third);
    backend.start_run(third.clone()).await.unwrap();
    ended_status(&backend, &third_run).await;
    let finished = backend.finish_run(&third_run, true).await.unwrap();
    assert!(
        matches!(finished.output, OutputTree::Refused { .. }),
        "{finished:?}"
    );
}

/// [4.3-H] A space's removal takes its runs with it (C138(9)): their
/// containers by its label, and the Hub's notes and scratch of each; the
/// run is lost afterwards, and another space's run is left.
#[tokio::test]
async fn a_spaces_removal_takes_its_runs() {
    use openseat_types::spec::RunStatus;
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    place.fake.set(|k| k.run_exits = None);
    let spec = run_spec(&place, &["/bin/sleep", "300"]);
    let other = run_spec(&place, &["/bin/sleep", "300"]);
    let (run, other_run) = (run_ref(&spec), run_ref(&other));
    backend.start_run(spec.clone()).await.unwrap();
    backend.start_run(other.clone()).await.unwrap();
    backend.remove_space(spec.space_id).await.unwrap();
    assert!(
        place
            .fake
            .id_of(&container_name(&spec.instance_id))
            .is_none()
    );
    assert!(!note_of(&place, &spec).exists());
    assert!(!place.settings.layout.run_scratch(spec.run_id).exists());
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    assert!(note_of(&place, &other).exists());
    assert_eq!(
        backend.run_status(&other_run).await.unwrap(),
        RunStatus::Running
    );
}

/// The id of the fixture's image, as the fake's inspect gives it.
fn fixture_image_id() -> String {
    recorded("image-inspect")["Id"].as_str().unwrap().to_owned()
}

/// [4.3-I, §5] The keep tags follow the ids the records say are needed,
/// in the housekeeping: a needed id gets
/// `localhost/openseat/keep/<installation>:<id>` once, the tag of an id
/// no longer needed is removed, the image itself is never removed, and records that do not know the needed ids leave
/// every tag as it is. Mutation caught: the pass removing the tags when
/// the records answer `Unsupported`.
#[tokio::test]
async fn the_keep_tags_follow_the_ids_versions_need() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let old = fixture_image_id();
    let new = "e".repeat(64);
    place.fake.set(|k| k.extra_images = vec![new.clone()]);
    let backend = established(&place).await;
    let data_dir = place.settings.layout.data_dir().to_path_buf();
    let keep = |id: &str| keep_of(&data_dir, id);
    // Not known: nothing is tagged, and the pass is no error.
    backend.housekeeping().await.unwrap();
    assert!(place.fake.tags().is_empty(), "{:?}", place.fake.tags());
    // Versions on the old id.
    place.records.set_images_needed(&[&old]);
    backend.housekeeping().await.unwrap();
    assert_eq!(
        place.fake.tags(),
        BTreeMap::from([(old.clone(), BTreeSet::from([keep(&old)]))])
    );
    let tagged = |place: &Place| {
        place
            .fake
            .calls()
            .iter()
            .filter(|c| c.ends_with("/tag"))
            .count()
    };
    // Again: tagged once.
    backend.housekeeping().await.unwrap();
    assert_eq!(tagged(&place), 1);
    // The spaces rebuilt onto the new id, and the old versions gone by
    // retention: the old tag goes, the new id gets one.
    place.records.set_images_needed(&[&new]);
    backend.housekeeping().await.unwrap();
    assert_eq!(
        place.fake.tags(),
        BTreeMap::from([(new.clone(), BTreeSet::from([keep(&new)]))])
    );
    assert!(
        !place
            .fake
            .calls()
            .iter()
            .any(|c| c.starts_with("DELETE /images")),
        "the Hub never removes an image"
    );
    // Records that no longer know: the tags stay.
    let unknowing = PodmanBackend::new(
        place.settings.clone(),
        place.host.clone(),
        Arc::new(MemoryRecords::new()),
    );
    unknowing.establish().await.unwrap();
    unknowing.housekeeping().await.unwrap();
    assert_eq!(place.fake.tags().len(), 1);
}

/// [4.3-I, §5] An id versions need that the runtime no longer holds is
/// said absent to the records by the keep tags' pass (`platform_changed`
/// with `image_missing`), and present again once it is back; a start or
/// a run naming it is `backend.image_missing`, also when it is the create
/// that answers `404`, and nothing is pulled.
#[tokio::test]
async fn a_gone_image_versions_need_is_said_absent_and_image_missing() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let gone = "f".repeat(64);
    place.fake.set(|k| {
        k.extra_images = vec![gone.clone()];
        k.removed_images = vec![gone.clone()];
    });
    let backend = established(&place).await;
    place
        .records
        .set_images_needed(&[&gone, &fixture_image_id()]);
    backend.housekeeping().await.unwrap();
    assert_eq!(
        place.records.images_absent(&place.settings.name),
        std::slice::from_ref(&gone)
    );
    assert!(!place.fake.tags().contains_key(&gone));
    // A start naming it: image_missing, nothing made.
    let creates = place.fake.bodies().len();
    let mut spec = place.spec(Network::Deny);
    spec.image = Some(gone.clone());
    let e = backend.start(spec).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert_eq!(place.fake.bodies().len(), creates);
    // Back: present again at the next pass, and kept.
    place.fake.set(|k| k.removed_images.clear());
    backend.housekeeping().await.unwrap();
    assert!(place.records.images_absent(&place.settings.name).is_empty());
    assert!(place.fake.tags().contains_key(&gone));
    // C141(3): a create that answers 404 for something else than the
    // image (the image's own inspect finds it) is the runtime's refusal,
    // and the id is not said absent.
    place.fake.set(|k| k.create_404 = Some(gone.clone()));
    let mut spec = place.spec(Network::Deny);
    spec.image = Some(gone.clone());
    let e = backend.start(spec).await.unwrap_err();
    assert_ne!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert!(place.records.images_absent(&place.settings.name).is_empty());
    // A create that answers 404 because the image went between the
    // inspect and the create: the inspect after it says so, and only then
    // is it image_missing and said absent.
    place.fake.set(|k| k.create_404_removes = true);
    let mut spec = place.spec(Network::Deny);
    spec.image = Some(gone.clone());
    let e = backend.start(spec).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert_eq!(
        place.records.images_absent(&place.settings.name),
        std::slice::from_ref(&gone)
    );
    assert!(
        !place.fake.calls().iter().any(|c| c.contains("pull")),
        "nothing is pulled"
    );
}

/// [4.3-I, C141(3), IF2] A build step whose create answers `404` because
/// the image went after the build's inspect: the inspect after it says
/// so, and the build is `backend.image_missing` with the id said absent.
/// Mutation caught: the step's create error read as the runtime's.
#[tokio::test]
async fn a_build_step_whose_image_went_is_image_missing() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    let id = fixture_image_id();
    place.fake.set(|k| {
        k.create_404 = Some(id.clone());
        k.create_404_removes = true;
        k.create_404_role = Some("build");
    });
    let e = backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert_eq!(
        place.records.images_absent(&place.settings.name),
        std::slice::from_ref(&id)
    );
}

// ------------------------------------------------------------------ moves

/// What a tree holds, for comparing two: each entry's path, its kind, its
/// permission bits, a link's target and a file's content.
fn shape(root: &Path) -> BTreeMap<String, (char, u32, String)> {
    use std::os::unix::fs::MetadataExt;
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, (char, u32, String)>) {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        for entry in names {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            let mode = meta.mode() & 0o7777;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).unwrap().display().to_string();
                out.insert(rel, ('l', 0, target));
            } else if meta.is_dir() {
                out.insert(rel, ('d', mode, String::new()));
                walk(root, &path, out);
            } else if !meta.is_file() {
                // A pipe is never opened: it would wait for a writer.
                out.insert(rel, ('o', mode, String::new()));
            } else {
                let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
                out.insert(rel, ('f', mode, text));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Fills a space's tree with what a move must carry: files of two modes,
/// a directory of its own mode with a nested file, an empty directory, and
/// links (one leading out, never followed).
fn fill_for_a_move(dir: &Path) {
    std::fs::create_dir_all(dir.join("sub/deeper")).unwrap();
    std::fs::create_dir_all(dir.join("empty")).unwrap();
    std::fs::write(dir.join("private.txt"), "only mine").unwrap();
    mode(&dir.join("private.txt"), 0o600);
    std::fs::write(dir.join("run.sh"), "#!/bin/sh\n").unwrap();
    mode(&dir.join("run.sh"), 0o755);
    std::fs::write(dir.join("sub/deeper/nested.txt"), "nested").unwrap();
    mode(&dir.join("sub"), 0o750);
    std::os::unix::fs::symlink("/etc/passwd", dir.join("out-link")).unwrap();
    std::os::unix::fs::symlink("sub/deeper/nested.txt", dir.join("in-link")).unwrap();
}

/// The space's data directory on the host, under the kind's data tree.
fn space_tree(place: &Place, space: SpaceId) -> PathBuf {
    place.trees.data.join("spaces").join(space.to_string())
}

/// A space the records know, with no container-side id yet.
fn known_space(place: &Place) -> SpaceId {
    let space = SpaceId::new();
    place.records.add_space(space);
    space
}

/// A space's neutral form; its directory `moving` made as the package
/// makes it (0700), when it is not there.
fn neutral(place: &Place, space: SpaceId) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let dir = place.settings.layout.moving_dir();
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)
            .unwrap();
    }
    place.settings.layout.moving(space)
}

fn move_note(place: &Place, space: SpaceId) -> PathBuf {
    place
        .settings
        .layout
        .data_dir()
        .join("podman-moves")
        .join(space.to_string())
}

fn backend_error(e: &openseat_types::error::Error) -> Option<openseat_exec::error::Error> {
    openseat_exec::error::Error::of(e)
}

/// [C159(1)] What every refusal of a move is held to: it names no path
/// of the host, in its message or in its detail. None of the directories
/// of this place (the Hub's data directory, the kind's trees, all under
/// the place's root), and nothing that has the form of an absolute path.
/// The refusals of the tests of a move pass through it
/// ([`Pathless::pathless`]).
fn assert_no_host_path(place: &Place, e: &openseat_types::error::Error) {
    let mut texts = vec![e.message.clone()];
    if let Some(detail) = &e.detail {
        texts.push(detail.to_string());
    }
    let mut dirs = vec![
        place.root.path().to_path_buf(),
        place.settings.layout.data_dir().to_path_buf(),
        place.settings.layout.moving_dir(),
        place.settings.layout.run_dir().to_path_buf(),
        place.trees.data.clone(),
        place.trees.transfer.clone(),
        place.trees.logs.clone(),
        place.trees.run_i.clone(),
        place.trees.run_h.clone(),
        place.trees.run_b.clone(),
    ];
    dirs.push(std::fs::canonicalize(place.root.path()).unwrap());
    for text in &texts {
        for dir in &dirs {
            let dir = dir.display().to_string();
            assert!(!text.contains(&dir), "a path of the host ({dir}): {e}");
        }
        for word in text.split(|c: char| c.is_whitespace() || "\"'`()[]{}<>,;".contains(c)) {
            let mut chars = word.chars();
            let absolute =
                chars.next() == Some('/') && chars.next().is_some_and(char::is_alphanumeric);
            assert!(!absolute, "a path of the host ({word}): {e}");
        }
    }
}

/// A refusal of a move, held to [`assert_no_host_path`].
trait Pathless {
    fn pathless(self, place: &Place) -> Self;
}

impl Pathless for openseat_types::error::Error {
    fn pathless(self, place: &Place) -> Self {
        assert_no_host_path(place, &self);
        self
    }
}

/// [4.3-K] `[4.3-K]` on the fake runtime: a space with data is handed over
/// out of `podman` (maintenance packs, the Hub unpacks as its own) and
/// taken back (the Hub packs, maintenance unpacks): files, modes, links,
/// the empty directory and the nested file are unchanged; each operation
/// asked again confirms; the count and the room of K-15 answer.
#[tokio::test]
async fn a_space_with_data_is_handed_over_and_taken_with_its_modes_and_links() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    // A space this kind never held is empty, with no maintenance.
    let before = place.fake.world.lock().unwrap().maint_started.len();
    assert!(backend.space_data_empty(space).await.unwrap());
    assert_eq!(backend.space_data_size(space).await.unwrap(), Some(0));
    assert_eq!(place.fake.world.lock().unwrap().maint_started.len(), before);

    backend.prepare_space(space).await.unwrap();
    let tree = space_tree(&place, space);
    assert!(backend.space_data_empty(space).await.unwrap());
    fill_for_a_move(&tree);
    let wanted = shape(&tree);
    assert!(!backend.space_data_empty(space).await.unwrap());
    let bytes = backend.space_data_size(space).await.unwrap().unwrap();
    // Its files' bytes, and the archive's and the file system's room for
    // each of its 8 entries (C142(6)).
    assert_eq!(
        bytes,
        "only mine#!/bin/sh\nnested".len() as u64 + 8 * (1024 + 4096)
    );
    backend.room_for_move(bytes).await.unwrap();
    let no_room = backend
        .room_for_move(u64::MAX / 4)
        .await
        .unwrap_err()
        .pathless(&place);
    assert_eq!(no_room.code, ErrorCode::StorageNoSpace, "{no_room}");
    assert!(no_room.message.contains("no room"), "{no_room}");

    backend.hand_over_space(space).await.unwrap();
    assert!(!tree.exists(), "the space's tree is removed");
    assert_eq!(shape(&neutral(&place, space)), wanted);
    assert!(!move_note(&place, space).exists());
    // Asked again, it confirms.
    backend.hand_over_space(space).await.unwrap();
    assert_eq!(shape(&neutral(&place, space)), wanted);

    let taken = backend.take_space(space).await.unwrap();
    assert_eq!(
        taken,
        PathBuf::from(format!("{DATA_ROOT}/data/spaces/{space}"))
    );
    assert!(
        !neutral(&place, space).exists(),
        "the neutral form is removed"
    );
    assert_eq!(shape(&tree), wanted);
    assert!(!move_note(&place, space).exists());
    // The unpacking gave every entry to the space's container-side id.
    let uid = place.records.container_uid(space).await.unwrap().unwrap();
    let unpacked = place
        .fake
        .world
        .lock()
        .unwrap()
        .maint_started
        .iter()
        .rev()
        .find(|c| c.starts_with("maint unpack"))
        .cloned()
        .unwrap();
    assert!(unpacked.contains(&format!(" {uid} {uid} ")), "{unpacked}");
    // Asked again, it confirms.
    backend.take_space(space).await.unwrap();
    assert_eq!(shape(&tree), wanted);
    // Nothing to hand over or take is `not_found`.
    let other = known_space(&place);
    for e in [
        backend
            .hand_over_space(other)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .take_space(other)
            .await
            .map(|_| ())
            .unwrap_err()
            .pathless(&place),
    ] {
        assert!(
            matches!(
                backend_error(&e),
                Some(openseat_exec::error::Error::NotFound(_))
            ),
            "{e}"
        );
    }
}

/// [4.3-K] A hand-over cut off after the neutral form was put in place
/// (maintenance did not remove the space's tree) keeps its note: the
/// space's move is not finished (`space_data_empty` refuses), and asked
/// again, the hand-over finishes. Data here and a neutral form with no
/// note are refused, as the helper refuses them.
#[tokio::test]
async fn a_hand_over_cut_off_before_its_removal_finishes_when_asked_again() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    backend.prepare_space(space).await.unwrap();
    let tree = space_tree(&place, space);
    fill_for_a_move(&tree);
    let wanted = shape(&tree);
    place.fake.set(|k| {
        k.space_dirs_stay = true;
        k.maint_status.insert("remove".into(), 1);
    });
    let e = backend
        .hand_over_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(
        !matches!(
            backend_error(&e),
            Some(openseat_exec::error::Error::Refused(_))
        ),
        "a hand-over that renamed is never `refused`: {e}"
    );
    assert!(move_note(&place, space).exists());
    assert_eq!(shape(&neutral(&place, space)), wanted);
    let unfinished = backend
        .space_data_empty(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(unfinished.message.contains("not finished"), "{unfinished}");
    place.fake.set(|k| {
        k.space_dirs_stay = false;
        k.maint_status.clear();
    });
    backend.hand_over_space(space).await.unwrap();
    assert!(!tree.exists());
    assert!(!move_note(&place, space).exists());
    assert_eq!(shape(&neutral(&place, space)), wanted);

    // Both, with no note: a state the note cannot explain (C145(1)),
    // never `refused`, and nothing changes.
    let both = known_space(&place);
    backend.prepare_space(both).await.unwrap();
    std::fs::write(space_tree(&place, both).join("here.txt"), "here").unwrap();
    std::fs::create_dir_all(neutral(&place, both)).unwrap();
    std::fs::write(neutral(&place, both).join("there.txt"), "there").unwrap();
    let e = backend
        .hand_over_space(both)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(
        !matches!(
            backend_error(&e),
            Some(openseat_exec::error::Error::Refused(_))
        ) && e.message.contains("no note of a move"),
        "{e}"
    );
    assert!(space_tree(&place, both).join("here.txt").exists());
    assert!(neutral(&place, both).join("there.txt").exists());
}

/// [4.3-K] A take whose unpacking fails removes what it unpacked and its
/// note; the neutral form is whole, and the take asked again succeeds. A
/// hand-over asked while a take is noted gives the neutral form back: what
/// the take made goes.
#[tokio::test]
async fn a_take_that_fails_leaves_the_neutral_form_whole_and_is_done_again() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    let form = neutral(&place, space);
    fill_for_a_move(&form);
    let wanted = shape(&form);
    place.fake.set(|k| {
        k.maint_status.insert("unpack".into(), 1);
    });
    backend
        .take_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert_eq!(shape(&form), wanted, "the neutral form is whole");
    assert!(!space_tree(&place, space).exists(), "what was made goes");
    assert!(!move_note(&place, space).exists());
    place.fake.set(|k| k.maint_status.clear());

    // A take cut off with its note kept (a crash): the partial tree here,
    // the neutral form whole. A hand-over gives the neutral form back.
    // The preparation is refused while the neutral form exists (C145(1)):
    // made with the form set aside.
    let aside = form.with_extension("aside");
    std::fs::rename(&form, &aside).unwrap();
    backend.prepare_space(space).await.unwrap();
    std::fs::rename(&aside, &form).unwrap();
    std::fs::write(space_tree(&place, space).join("half.txt"), "half").unwrap();
    std::fs::create_dir_all(move_note(&place, space).parent().unwrap()).unwrap();
    std::fs::write(move_note(&place, space), "take").unwrap();
    backend.hand_over_space(space).await.unwrap();
    assert!(!space_tree(&place, space).exists());
    assert!(!move_note(&place, space).exists());
    assert_eq!(shape(&form), wanted);

    // And the take, asked again with its note, starts again from the
    // neutral form.
    std::fs::rename(&form, &aside).unwrap();
    backend.prepare_space(space).await.unwrap();
    std::fs::rename(&aside, &form).unwrap();
    std::fs::write(space_tree(&place, space).join("half.txt"), "half").unwrap();
    std::fs::write(move_note(&place, space), "take").unwrap();
    backend.take_space(space).await.unwrap();
    assert_eq!(shape(&space_tree(&place, space)), wanted);
    assert!(!form.exists());
    assert!(!move_note(&place, space).exists());
}

/// [4.3-K] What a move cannot carry is refused by name on both sides, by
/// the archive's typed refusals, and nothing changes: a pipe in the
/// space's tree (refused by the count before anything stops, and by the
/// hand-over); in a neutral form, a pipe, a second hard link, and a link
/// whose target is longer than an archive holds (refused by the take's
/// own count, or by the Hub's packing, after which what it made goes). A
/// neutral form that is not the Hub's user's directory was not handed
/// over. A data directory here that is not empty beside a neutral form
/// with no note is a state the note cannot explain (C145(1)).
#[tokio::test]
async fn what_a_move_cannot_carry_is_refused_by_name_and_nothing_changes() {
    if as_root() {
        return;
    }
    let refused = |e: &openseat_types::error::Error| {
        matches!(
            backend_error(e),
            Some(openseat_exec::error::Error::Refused(_))
        )
    };
    let fifo = |at: &Path| {
        rustix::fs::mknodat(
            rustix::fs::CWD,
            at,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o644),
            0,
        )
        .unwrap();
    };
    let place = Place::new();
    let backend = established(&place).await;

    // Out of `podman`.
    let space = known_space(&place);
    backend.prepare_space(space).await.unwrap();
    let tree = space_tree(&place, space);
    fill_for_a_move(&tree);
    fifo(&tree.join("sub/a-pipe"));
    let wanted = shape(&tree);
    let e = backend
        .space_data_size(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(refused(&e) && e.message.contains("a-pipe"), "{e}");
    let e = backend
        .hand_over_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(refused(&e) && e.message.contains("a-pipe"), "{e}");
    assert_eq!(shape(&tree), wanted);
    assert!(!neutral(&place, space).exists());
    let moving = place.settings.layout.moving_dir();
    // Refused by the count before anything was made: no partial form.
    assert!(
        !moving.exists() || std::fs::read_dir(&moving).unwrap().count() == 0,
        "no partial form left"
    );
    assert!(!move_note(&place, space).exists());

    // Into `podman`.
    for (what, make) in [
        (
            "a-pipe",
            &(|d: &Path| fifo(&d.join("a-pipe"))) as &dyn Fn(&Path),
        ),
        ("more than one hard link", &|d: &Path| {
            std::fs::hard_link(d.join("private.txt"), d.join("second-name")).unwrap();
        }),
        ("long-link", &|d: &Path| {
            std::os::unix::fs::symlink("x".repeat(150), d.join("long-link")).unwrap();
        }),
    ] {
        let space = known_space(&place);
        let form = neutral(&place, space);
        fill_for_a_move(&form);
        make(&form);
        let before = shape(&form);
        let e = backend
            .take_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        assert!(refused(&e) && e.message.contains(what), "{what}: {e}");
        assert_eq!(shape(&form), before, "{what}");
        assert!(!space_tree(&place, space).exists(), "{what}");
        assert!(!move_note(&place, space).exists(), "{what}");
    }

    // An extended attribute the archive cannot carry, in both directions
    // (C142(3)), where the file system has them.
    let tagged = |path: &Path| {
        let file = std::fs::File::open(path).unwrap();
        rustix::fs::fsetxattr(&file, "user.origin", b"x", rustix::fs::XattrFlags::empty()).is_ok()
    };
    let space = known_space(&place);
    let form = neutral(&place, space);
    fill_for_a_move(&form);
    if tagged(&form.join("private.txt")) {
        let e = backend
            .take_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        assert!(refused(&e) && e.message.contains("user.origin"), "{e}");
        assert!(!space_tree(&place, space).exists());
        let space = known_space(&place);
        backend.prepare_space(space).await.unwrap();
        fill_for_a_move(&space_tree(&place, space));
        assert!(tagged(&space_tree(&place, space).join("private.txt")));
        let e = backend
            .space_data_size(space)
            .await
            .unwrap_err()
            .pathless(&place);
        assert!(refused(&e) && e.message.contains("user.origin"), "{e}");
        let e = backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        assert!(refused(&e) && e.message.contains("user.origin"), "{e}");
        assert!(!neutral(&place, space).exists());
    }

    // A neutral form that is a link is not a handed-over directory.
    let linked = known_space(&place);
    std::os::unix::fs::symlink(&tree, neutral(&place, linked)).unwrap();
    let e = backend
        .take_space(linked)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(refused(&e) && e.message.contains("not handed over"), "{e}");

    // A data directory here that is not empty, beside the neutral form
    // with no note: a state the note cannot explain (C145(1)), never
    // `refused`, and nothing changes.
    let full = known_space(&place);
    backend.prepare_space(full).await.unwrap();
    std::fs::write(space_tree(&place, full).join("mine.txt"), "mine").unwrap();
    fill_for_a_move(&neutral(&place, full));
    let e = backend.take_space(full).await.unwrap_err().pathless(&place);
    assert!(
        !refused(&e) && e.message.contains("no note of a move"),
        "{e}"
    );
    assert!(space_tree(&place, full).join("mine.txt").exists());
    assert!(neutral(&place, full).join("private.txt").exists());
}

/// [4.3-K] C139(5), C134(1): a container of the space this Hub still has
/// (a stop deletes it) makes the data `busy`; a note of a run of the space
/// holds the move too, `busy`, naming the run.
#[tokio::test]
async fn a_container_or_a_noted_run_of_the_space_holds_its_move() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    let instance = backend.start(spec.clone()).await.unwrap();
    std::fs::write(space_tree(&place, space).join("kept.txt"), "kept").unwrap();
    for e in [
        backend
            .space_data_empty(space)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place),
    ] {
        assert!(
            matches!(
                backend_error(&e),
                Some(openseat_exec::error::Error::Busy(_))
            ),
            "{e}"
        );
        assert!(e.message.contains("containers of the space"), "{e}");
    }
    assert!(space_tree(&place, space).join("kept.txt").exists());
    assert!(!neutral(&place, space).exists());
    backend
        .stop(&instance, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(!backend.space_data_empty(space).await.unwrap());

    // A note of a run of the space.
    let run = openseat_types::id::RunId::new();
    let note = place
        .settings
        .layout
        .data_dir()
        .join("podman-runs")
        .join(run.to_string());
    std::fs::create_dir_all(&note).unwrap();
    std::fs::write(note.join("run.json"), "not json").unwrap();
    let e = backend
        .hand_over_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(
        matches!(
            backend_error(&e),
            Some(openseat_exec::error::Error::Busy(_))
        ),
        "{e}"
    );
    assert!(e.message.contains(&run.to_string()), "{e}");
    std::fs::remove_dir_all(&note).unwrap();
    backend.hand_over_space(space).await.unwrap();
    assert!(neutral(&place, space).join("kept.txt").exists());
}

/// Writes a note of a move by hand, as a crash would leave one: the
/// notes' directory 0700, the word.
fn noted(place: &Place, space: SpaceId, word: &str) {
    use std::os::unix::fs::DirBuilderExt;
    let note = move_note(place, space);
    let dir = note.parent().unwrap();
    if !dir.exists() {
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    std::fs::write(note, word).unwrap();
}

fn note_says(place: &Place, space: SpaceId) -> Option<String> {
    std::fs::read_to_string(move_note(place, space)).ok()
}

/// [4.3-K] C142(1), K1: a removal of the copy a side no longer needs, cut
/// off after any number of its entries (a stop of the Hub, or its own
/// bound), never costs the whole copy. A take cut off while it removes
/// the neutral form has noted `taken`: asked again it only finishes the
/// removal, and an undo (a hand-over) gives back the whole data. A
/// hand-over cut off while maintenance removes the space's tree has noted
/// `handed-over`: asked again it finishes, and an undo (a take) takes the
/// whole neutral form back. Mutation caught: the take's note left at
/// `take` while the neutral form is removed (the repeat then removes the
/// whole copy here and takes the half-removed form).
#[tokio::test]
async fn a_removal_cut_off_after_any_entry_keeps_the_whole_copy() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let wanted = {
        let probe = tempfile::tempdir().unwrap();
        fill_for_a_move(probe.path());
        shape(probe.path())
    };
    let entries = wanted.len() as u64;
    for cut in 0..=entries {
        for undo in [false, true] {
            // Into `podman`: the take's removal of the neutral form is cut.
            let space = known_space(&place);
            fill_for_a_move(&neutral(&place, space));
            backend.cut_hub_removals_after(Some(cut));
            let e = backend
                .take_space(space)
                .await
                .unwrap_err()
                .pathless(&place);
            backend.cut_hub_removals_after(None);
            assert!(
                !matches!(
                    backend_error(&e),
                    Some(
                        openseat_exec::error::Error::Refused(_)
                            | openseat_exec::error::Error::NotFound(_)
                    )
                ),
                "cut at {cut}: a cut removal is never \"nothing changed\": {e}"
            );
            assert_eq!(
                note_says(&place, space).as_deref(),
                Some("taken"),
                "cut at {cut}"
            );
            assert_eq!(shape(&space_tree(&place, space)), wanted, "cut at {cut}");
            if undo {
                backend.hand_over_space(space).await.unwrap();
                assert_eq!(shape(&neutral(&place, space)), wanted, "undo, cut at {cut}");
                assert!(!space_tree(&place, space).exists(), "undo, cut at {cut}");
            } else {
                backend.take_space(space).await.unwrap();
                assert_eq!(shape(&space_tree(&place, space)), wanted, "cut at {cut}");
                assert!(!neutral(&place, space).exists(), "cut at {cut}");
            }
            assert_eq!(note_says(&place, space), None, "cut at {cut}");

            // Out of `podman`: maintenance's removal of the tree is cut.
            let space = known_space(&place);
            backend.prepare_space(space).await.unwrap();
            fill_for_a_move(&space_tree(&place, space));
            place.fake.set(|k| k.space_removal_cut = Some(cut));
            backend
                .hand_over_space(space)
                .await
                .unwrap_err()
                .pathless(&place);
            place.fake.set(|k| k.space_removal_cut = None);
            assert_eq!(
                note_says(&place, space).as_deref(),
                Some("handed-over"),
                "cut at {cut}"
            );
            assert_eq!(shape(&neutral(&place, space)), wanted, "cut at {cut}");
            if undo {
                backend.take_space(space).await.unwrap();
                assert_eq!(
                    shape(&space_tree(&place, space)),
                    wanted,
                    "undo, cut at {cut}"
                );
                assert!(!neutral(&place, space).exists(), "undo, cut at {cut}");
            } else {
                backend.hand_over_space(space).await.unwrap();
                assert_eq!(shape(&neutral(&place, space)), wanted, "cut at {cut}");
                assert!(!space_tree(&place, space).exists(), "cut at {cut}");
            }
            assert_eq!(note_says(&place, space), None, "cut at {cut}");
        }
    }
}

/// [4.3-K] C142(2), K3: the take's unpacking is asked to sync what it made
/// (`--move`) before the take notes `taken`, and the hand-over's packing
/// is asked by the rules of a move.
#[tokio::test]
async fn a_move_s_crossings_are_asked_by_the_rules_of_a_move() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    fill_for_a_move(&neutral(&place, space));
    backend.take_space(space).await.unwrap();
    backend.hand_over_space(space).await.unwrap();
    let started = place.fake.world.lock().unwrap().maint_started.clone();
    let unpack = started
        .iter()
        .find(|c| c.starts_with("maint unpack"))
        .unwrap();
    assert!(unpack.contains(" --move"), "{unpack}");
    let pack = started
        .iter()
        .find(|c| c.starts_with("maint pack"))
        .unwrap();
    assert!(pack.contains(" --move"), "{pack}");
    let measured = started.iter().position(|c| c.starts_with("maint measure"));
    let packed = started.iter().position(|c| c.starts_with("maint pack"));
    assert!(
        matches!((measured, packed), (Some(m), Some(p)) if m < p),
        "a count, and it comes first: {started:?}"
    );
}

/// [4.3-K] C142(5), K4: a crossing that failed and removed what it made
/// answers a typed refusal, so that the frame gives the space back: a
/// full disk in the take's unpacking or the hand-over's packing, and a
/// fault of maintenance's own writing. Nothing is left: no note, no
/// partial copy, the whole copy as it was.
#[tokio::test]
async fn a_crossing_that_cleaned_up_after_itself_is_a_typed_refusal() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let refused = |e: &openseat_types::error::Error| {
        matches!(
            backend_error(e),
            Some(openseat_exec::error::Error::Refused(_))
        )
    };
    for (status, words) in [
        (
            openseat_shim::archive::PACK_NO_SPACE,
            "the disk or a quota is full",
        ),
        (
            openseat_shim::archive::PACK_FAULT,
            "could not be read or written",
        ),
    ] {
        let space = known_space(&place);
        let form = neutral(&place, space);
        fill_for_a_move(&form);
        let wanted = shape(&form);
        place.fake.set(|k| {
            k.maint_status.insert("unpack".into(), i64::from(status));
        });
        let e = backend
            .take_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        place.fake.set(|k| k.maint_status.clear());
        assert!(refused(&e) && e.message.contains(words), "{status}: {e}");
        assert_eq!(shape(&form), wanted);
        assert!(!space_tree(&place, space).exists());
        assert_eq!(note_says(&place, space), None);

        let space = known_space(&place);
        backend.prepare_space(space).await.unwrap();
        let tree = space_tree(&place, space);
        fill_for_a_move(&tree);
        place.fake.set(|k| {
            k.maint_status.insert("pack".into(), i64::from(status));
        });
        let e = backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        place.fake.set(|k| k.maint_status.clear());
        assert!(refused(&e) && e.message.contains(words), "{status}: {e}");
        assert_eq!(shape(&tree), wanted);
        assert!(!neutral(&place, space).exists());
        assert_eq!(note_says(&place, space), None);
    }
}

/// [4.3-K] C142(5), (7), K7, K13: a note that cannot be read is an error
/// naming its path, never a refusal read as "nothing changed", and
/// `unreadable_notes` names it; so is a notes' directory open to others.
/// A start it refuses names the space to its owner, not the path, and is
/// marked as made before anything (C148(4)); the removal of the space and
/// the look whether its data is empty, which its owner's deletion asks,
/// are refused without the path too (C149(6)). The operator's steps of a
/// move keep the path.
#[tokio::test]
async fn an_unreadable_note_is_named_and_never_read_as_nothing_changed() {
    if as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    fill_for_a_move(&neutral(&place, space));
    noted(&place, space, "half-written");
    let path = move_note(&place, space).display().to_string();
    for e in [
        backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .take_space(space)
            .await
            .map(drop)
            .unwrap_err()
            .pathless(&place),
        backend
            .space_data_size(space)
            .await
            .map(drop)
            .unwrap_err()
            .pathless(&place),
    ] {
        assert!(
            !matches!(
                backend_error(&e),
                Some(
                    openseat_exec::error::Error::Refused(_)
                        | openseat_exec::error::Error::NotFound(_)
                )
            ),
            "{e}"
        );
        // C159(1): the error of a move's operation can become the
        // deployment's failure, which the owner reads: it says that a
        // path was left out, and the Hub's log and `check` name the path.
        assert!(!e.message.contains(&path), "{e}");
        assert!(
            e.message
                .contains(openseat_exec::podman::kind::moving::HOST_PATH),
            "{e}"
        );
    }
    let named = backend.unreadable_notes().await;
    assert!(named.iter().any(|n| n.contains(&path)), "{named:?}");
    // What the owner's deletion of the space asks: refused, never read as
    // "nothing changed", and without the path (C149(6)).
    for e in [
        backend
            .space_data_empty(space)
            .await
            .map(drop)
            .unwrap_err()
            .pathless(&place),
        backend.remove_space(space).await.unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
        assert!(
            !matches!(
                backend_error(&e),
                Some(
                    openseat_exec::error::Error::Refused(_)
                        | openseat_exec::error::Error::NotFound(_)
                )
            ),
            "{e}"
        );
        assert!(!e.message.contains(&path), "{e}");
        assert!(!e.message.contains("moves"), "{e}");
        assert!(e.message.contains(&space.to_string()), "{e}");
        assert!(e.message.contains("cannot be read"), "{e}");
    }
    // A run of the space is refused before anything is made, and its
    // owner is told the space and the state, not the path (C148(4)).
    let mut run = run_spec(&place, &["true"]);
    run.space_id = space;
    let e = backend.start_run(run).await.unwrap_err();
    assert!(openseat_exec::error::refused_before_start(&e), "{e}");
    assert!(!e.message.contains(&path), "{e}");
    assert!(e.message.contains(&space.to_string()), "{e}");
    assert!(e.message.contains("cannot be read"), "{e}");
    assert!(e.message.contains("nothing was started"), "{e}");
    // A directory of notes open to others is not read.
    std::fs::write(move_note(&place, space), "take").unwrap();
    let dir = move_note(&place, space).parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = backend
        .take_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(e.message.contains("mode 0700"), "{e}");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A long note is read only to its bound, and is not a word.
    std::fs::write(move_note(&place, space), "take".repeat(100)).unwrap();
    let e = backend
        .take_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(e.message.contains("holds none of"), "{e}");
}

/// [4.3-K] C142(7), K11, K12, K16: while a note of a move of a space is
/// there, the kind itself refuses its starts, the preparation of its data
/// and its count, and its removal while the space exists, also after a
/// restart (a new backend over the same directories). A note of a space
/// that no longer exists is named, and the space's removal removes it.
#[tokio::test]
async fn while_a_move_is_noted_nothing_of_the_space_starts_or_is_removed() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    place.records.set_space(space, "pod");
    noted(&place, space, "taken");
    // A run and a build of other spaces, noted too.
    let run = run_spec(&place, &["true"]);
    let run_space = run.space_id;
    noted(&place, run_space, "take");
    let built = known_space(&place);
    let environment = planned(&place, &backend, built).await;
    noted(&place, built, "hand-over");
    // A restart: a new backend over the same directories.
    drop(backend);
    let backend = established(&place).await;
    let e = backend.start(spec.clone()).await.unwrap_err();
    assert!(e.message.contains("not settled"), "{e}");
    let e = backend.start_run(run).await.unwrap_err();
    assert!(e.message.contains("not settled"), "{e}");
    let e = backend
        .prepare(environment, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert!(e.message.contains("not settled"), "{e}");
    let e = backend.prepare_space(space).await.unwrap_err();
    assert!(e.message.contains("not settled"), "{e}");
    let e = backend
        .space_data_size(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(e.message.contains("not finished"), "{e}");
    let e = backend.remove_space(space).await.unwrap_err();
    assert!(
        matches!(
            backend_error(&e),
            Some(openseat_exec::error::Error::Busy(_))
        ),
        "{e}"
    );
    assert!(move_note(&place, space).exists());
    assert!(
        !place
            .fake
            .world
            .lock()
            .unwrap()
            .maint_started
            .iter()
            .any(|c| c.contains(&space.to_string())),
        "nothing of the space was begun"
    );

    // The space is deleted: its note is named, and its removal removes it.
    place.records.delete_space(space);
    let named = backend.unreadable_notes().await;
    let path = move_note(&place, space).display().to_string();
    assert!(
        named
            .iter()
            .any(|n| n.contains(&path) && n.contains("no longer exists")),
        "{named:?}"
    );
    backend.remove_space(space).await.unwrap();
    assert!(!move_note(&place, space).exists());
    for other in [run_space, built] {
        std::fs::remove_file(move_note(&place, other)).unwrap();
    }
    assert!(backend.unreadable_notes().await.is_empty());
}

/// [4.3-K] C144(1), KF1: the count before a move is made while the space
/// still serves, and may take long. Meanwhile its instances start as
/// before; only the move's own operations wait for the count. Mutation
/// caught: the count taking the hold of a move (a start answered `busy`).
#[tokio::test]
async fn a_count_before_a_move_lets_the_space_work_on() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = Arc::new(established(&place).await);
    let spec = place.spec(Network::Deny);
    let space = spec.space_id;
    backend.prepare_space(space).await.unwrap();
    fill_for_a_move(&space_tree(&place, space));
    place
        .fake
        .set(|k| k.maint_delay = Some(("measure".into(), 600_000)));
    let counting = {
        let backend = backend.clone();
        tokio::spawn(async move { backend.space_data_size(space).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !place
        .fake
        .world
        .lock()
        .unwrap()
        .maint_started
        .iter()
        .any(|c| c.contains(" measure "))
    {
        assert!(std::time::Instant::now() < deadline, "the count began");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = backend.start(spec.clone()).await.unwrap();
    let e = backend
        .hand_over_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(
        matches!(
            backend_error(&e),
            Some(openseat_exec::error::Error::Busy(_))
        ) && e.message.contains("counted"),
        "{e}"
    );
    place.fake.set(|k| k.maint_delay = None);
    let size = counting.await.unwrap().unwrap();
    assert!(size.is_some_and(|n| n > 0), "{size:?}");
    backend
        .stop(&started, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(space_tree(&place, space).join("private.txt").exists());
}

/// [4.3-K] C144(4), KF4: a note `hand-over` with neither the space's data
/// nor its neutral form there is a state the note cannot explain. Both
/// sides refuse, again and again, with the note and the partial copy left
/// for the operator, and never answer "not found" (which the frame reads
/// as "nothing changed"). Mutation caught: the note removed before the
/// error.
#[tokio::test]
async fn a_state_the_note_cannot_explain_keeps_its_note() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    noted(&place, space, "hand-over");
    let partial = neutral(&place, space)
        .parent()
        .unwrap()
        .join(format!(".{space}.partial"));
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("half.txt"), "half").unwrap();
    // C157(1): the error can become the deployment's failure, which the
    // owner reads; it names the space, and no path of the host.
    let data = place.settings.layout.data_dir().display().to_string();
    for _ in 0..2 {
        let e = backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        assert!(e.message.contains("nothing is decided"), "{e}");
        assert!(!e.message.contains(&data), "no path of the host: {e}");
        assert!(e.message.contains(&space.to_string()), "{e}");
        let e = backend
            .take_space(space)
            .await
            .unwrap_err()
            .pathless(&place);
        assert!(e.message.contains("nothing is decided"), "{e}");
        assert!(!e.message.contains(&data), "no path of the host: {e}");
        assert!(
            !matches!(
                backend_error(&e),
                Some(
                    openseat_exec::error::Error::Refused(_)
                        | openseat_exec::error::Error::NotFound(_)
                )
            ),
            "never `refused` or `not found`: {e}"
        );
        assert_eq!(note_says(&place, space).as_deref(), Some("hand-over"));
        assert!(partial.join("half.txt").exists());
    }
}

/// [4.3-K] C145(1), A1: while the neutral form `moving/<space>` exists the
/// space's data is not simply here, as the helper holds: a start, a run, a
/// build and the preparation of the space are refused, saying the space's
/// data is in the middle of a move, with no note at all (the hand-over
/// ended and removed its note); once it is gone they go on. Each refusal
/// is marked as made before anything was made, and names no path of the
/// host (C147(1), C147(3)). Mutation caught: `not_moving` looking at the
/// note only.
#[tokio::test]
async fn a_neutral_form_keeps_the_space_from_starting_running_and_building() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = known_space(&place);
    backend.prepare_space(space).await.unwrap();
    fill_for_a_move(&space_tree(&place, space));
    backend.hand_over_space(space).await.unwrap();
    assert!(neutral(&place, space).join("private.txt").exists());
    assert_eq!(note_says(&place, space), None);
    let spec = planned(&place, &backend, space).await;
    let mut run = run_spec(&place, &["/bin/true"]);
    run.space_id = space;
    let refused = [
        backend
            .start(place.spec_in(space, Network::Deny))
            .await
            .map(|_| ())
            .unwrap_err(),
        backend.start_run(run).await.map(|_| ()).unwrap_err(),
        backend
            .prepare(spec, openseat_exec::backend::LogSink::discard())
            .await
            .map(|_| ())
            .unwrap_err(),
        backend.prepare_space(space).await.map(|_| ()).unwrap_err(),
    ];
    // C147(1), C147(3): refused before anything was made, and said so;
    // the owner is told the state, not the Hub's path.
    let data = place.settings.layout.data_dir().display().to_string();
    for e in &refused {
        assert!(e.message.contains("in the middle of a move"), "{e}");
        assert!(!e.message.contains(&data), "no path of the host: {e}");
        assert!(openseat_exec::error::refused_before_start(e), "{e}");
        assert!(openseat_exec::error::refused_by_kind_before_start(e), "{e}");
    }
    // C147(4): `check` and `admin status` name the neutral form that no
    // move explains, on a space of this backend; a move under way, or a
    // space on another backend, explains it.
    let named = |notes: Vec<String>| {
        notes
            .iter()
            .any(|n| n.contains("neutral form") && n.contains(&space.to_string()))
    };
    assert!(
        !named(backend.unreadable_notes().await),
        "a space on no backend here"
    );
    place.records.set_space(space, &place.settings.name);
    let notes = backend.unreadable_notes().await;
    assert!(named(notes.clone()), "{notes:?}");
    assert!(
        notes.iter().any(|n| n.contains("cannot say")),
        "records that do not know of moves say so: {notes:?}"
    );
    place.records.set_move_under_way(space, true);
    assert!(!named(backend.unreadable_notes().await));
    place.records.set_move_under_way(space, false);
    let notes = backend.unreadable_notes().await;
    assert!(
        notes
            .iter()
            .any(|n| n.contains("no move of the space is under way")),
        "{notes:?}"
    );
    std::fs::remove_dir_all(neutral(&place, space)).unwrap();
    assert!(!named(backend.unreadable_notes().await));
    backend.prepare_space(space).await.unwrap();
}

/// [4.3-K] C145(1), A1: a neutral form beside a data directory that holds
/// data here, with no note, is a state the note cannot explain, reached in
/// the three ways the review names: a start that wrote here after the
/// hand-over ended, a removal of the data here that was not durable, and
/// a note an operator removed by hand. The hand-over and the take refuse
/// it, naming the neutral form, never as "nothing changed"; the emptiness
/// question is refused; both copies stay. So the frame never ends an undo
/// with "the data never left" here. Mutation caught: the hand-over's
/// `refused` "handed over already" (which ended the undo on stale data).
#[tokio::test]
async fn a_neutral_form_beside_data_with_no_note_is_kept_and_named() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    for way in [
        "a start after the hand-over",
        "a removal not durable",
        "a note removed by hand",
    ] {
        let space = known_space(&place);
        backend.prepare_space(space).await.unwrap();
        let here = space_tree(&place, space);
        fill_for_a_move(&here);
        match way {
            "a start after the hand-over" => {
                backend.hand_over_space(space).await.unwrap();
                // As a start would have made it before C145(1), which
                // refuses it now: the neutral form set aside meanwhile.
                let form = neutral(&place, space);
                let aside = form.with_extension("aside");
                std::fs::rename(&form, &aside).unwrap();
                backend.prepare_space(space).await.unwrap();
                std::fs::rename(&aside, &form).unwrap();
                std::fs::write(here.join("written-after.txt"), "new").unwrap();
            }
            "a removal not durable" => fill_for_a_move(&neutral(&place, space)),
            _ => {
                fill_for_a_move(&neutral(&place, space));
                noted(&place, space, "handed-over");
                std::fs::remove_file(move_note(&place, space)).unwrap();
            }
        }
        let files: Vec<_> = std::fs::read_dir(&here).unwrap().collect();
        for _ in 0..2 {
            let handed = backend
                .hand_over_space(space)
                .await
                .expect_err(way)
                .pathless(&place);
            let taken = backend
                .take_space(space)
                .await
                .map(|_| ())
                .expect_err(way)
                .pathless(&place);
            // C157(1): the errors, and the emptiness question the move's
            // hand-over check asks (its error becomes the deployment's
            // failure), name the space and no path of the host; the
            // Hub's log names the paths.
            let data = place.settings.layout.data_dir().display().to_string();
            for e in [&handed, &taken] {
                assert!(e.message.contains("no note of a move"), "{way}: {e}");
                assert!(e.message.contains(&space.to_string()), "{way}: {e}");
                assert!(!e.message.contains(&data), "{way}: no path: {e}");
                assert!(
                    !matches!(
                        backend_error(e),
                        Some(
                            openseat_exec::error::Error::Refused(_)
                                | openseat_exec::error::Error::NotFound(_)
                        )
                    ),
                    "{way}: never `refused` or `not found`: {e}"
                );
            }
            let asked = backend
                .space_data_empty(space)
                .await
                .unwrap_err()
                .pathless(&place);
            assert!(
                asked.message.contains("in the middle of a move"),
                "{way}: {asked}"
            );
            assert!(!asked.message.contains(&data), "{way}: no path: {asked}");
            assert!(neutral(&place, space).join("private.txt").exists(), "{way}");
            assert_eq!(
                std::fs::read_dir(&here).unwrap().count(),
                files.len(),
                "{way}: the data here stays"
            );
        }
    }
}

/// [4.3-K] KF5: an undo of a hand-over noted `hand-over` whose whole copy
/// is in place already: both copies are whole, and the data here was
/// never touched. The take removes the neutral form and keeps the data,
/// with no copy through an archive. Mutation caught: the data here removed
/// and taken back from the neutral form.
#[tokio::test]
async fn an_undo_of_a_hand_over_not_yet_said_keeps_the_data_here() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    backend.prepare_space(space).await.unwrap();
    fill_for_a_move(&space_tree(&place, space));
    let wanted = shape(&space_tree(&place, space));
    fill_for_a_move(&neutral(&place, space));
    noted(&place, space, "hand-over");
    let before = place.fake.world.lock().unwrap().maint_started.len();
    backend.take_space(space).await.unwrap();
    let started = place.fake.world.lock().unwrap().maint_started[before..].to_vec();
    assert!(
        !started
            .iter()
            .any(|c| c.contains(" pack ") || c.contains(" unpack ") || c.contains(" remove ")),
        "no copy and no removal here: {started:?}"
    );
    assert_eq!(shape(&space_tree(&place, space)), wanted);
    assert!(!neutral(&place, space).exists());
    assert_eq!(note_says(&place, space), None);
}

/// [C159(1)] No refusal of a move tells the owner a path of the host.
/// The rule is applied once, where the answer of a move's operation
/// leaves the backend, so this goes over the refusals whose words are
/// made with a path: the Hub already holds the space (a neutral form
/// that is not the Hub's directory), something else is where the space's
/// data is, runs still hold the space, a path that could not be looked
/// at, a removal that failed, a note that cannot be read, and no room.
/// Each is still what it was (busy, refused), and says in the path's
/// place that the Hub's log names it. Every other refusal of a move that
/// these tests make passes through the same check
/// ([`Pathless::pathless`]). [C160(1)] The preparation and the removal
/// of a space, which a move asks for too, are covered: seven operations.
/// Mutation caught: the answer of an operation given as the operation
/// made it.
#[tokio::test]
async fn no_refusal_of_a_move_names_a_path_of_the_host() {
    if as_root() {
        return;
    }
    use openseat_exec::error::Error as Kind;
    use openseat_exec::podman::kind::moving::HOST_PATH;
    let place = Place::new();
    let backend = established(&place).await;
    // What was a path says so, and the words around it are kept.
    let left_out = |e: &openseat_types::error::Error, words: &str| {
        assert!(e.message.contains(HOST_PATH), "no path was left out: {e}");
        assert!(e.message.contains(words), "{e}");
    };

    // The Hub already holds the space, or seems to: what is in the
    // neutral form's place is not a directory of the Hub's user.
    let space = known_space(&place);
    let form = neutral(&place, space);
    std::fs::write(&form, "not a directory").unwrap();
    let e = backend
        .take_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(matches!(backend_error(&e), Some(Kind::Refused(_))), "{e}");
    left_out(&e, "is not a directory of the Hub's user");
    std::fs::remove_file(&form).unwrap();

    // Something else is where the space's data is: maintenance says so.
    let space = known_space(&place);
    backend.prepare_space(space).await.unwrap();
    place.fake.set(|k| {
        // Maintenance's status for "something else is there".
        k.maint_status.insert("owns".into(), 4);
    });
    for e in [
        backend
            .space_data_empty(space)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .space_data_size(space)
            .await
            .unwrap_err()
            .pathless(&place),
    ] {
        assert!(matches!(backend_error(&e), Some(Kind::Refused(_))), "{e}");
        left_out(&e, "is not a directory of the space's id");
    }
    place.fake.set(|k| k.maint_status.clear());

    // Runs still hold the space: the answer that the move's hand-over
    // check writes into the deployment's log at each try.
    let space = known_space(&place);
    backend.prepare_space(space).await.unwrap();
    std::fs::write(space_tree(&place, space).join("kept.txt"), "kept").unwrap();
    let run = openseat_types::id::RunId::new();
    let note = place
        .settings
        .layout
        .data_dir()
        .join("podman-runs")
        .join(run.to_string());
    std::fs::create_dir_all(&note).unwrap();
    std::fs::write(note.join("run.json"), "not json").unwrap();
    for e in [
        backend
            .space_data_empty(space)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place),
    ] {
        assert!(matches!(backend_error(&e), Some(Kind::Busy(_))), "{e}");
        left_out(&e, "runs are still noted on this backend");
        assert!(e.message.contains(&run.to_string()), "{e}");
    }
    std::fs::remove_dir_all(&note).unwrap();

    // A removal that failed: the take's removal of the neutral form.
    let taken = known_space(&place);
    fill_for_a_move(&neutral(&place, taken));
    backend.cut_hub_removals_after(Some(1));
    let e = backend
        .take_space(taken)
        .await
        .unwrap_err()
        .pathless(&place);
    backend.cut_hub_removals_after(None);
    left_out(&e, "cannot remove");
    backend.take_space(taken).await.unwrap();

    // A note that cannot be read.
    let unread = known_space(&place);
    noted(&place, unread, "half-written");
    for e in [
        backend
            .hand_over_space(unread)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .take_space(unread)
            .await
            .map(drop)
            .unwrap_err()
            .pathless(&place),
        backend
            .space_data_size(unread)
            .await
            .map(drop)
            .unwrap_err()
            .pathless(&place),
    ] {
        left_out(&e, "");
    }
    backend
        .space_data_empty(unread)
        .await
        .map(drop)
        .unwrap_err()
        .pathless(&place);
    std::fs::remove_file(move_note(&place, unread)).unwrap();

    // No room for a move: the file system is the operator's to know.
    let e = backend
        .room_for_move(u64::MAX / 4)
        .await
        .unwrap_err()
        .pathless(&place);
    assert_eq!(e.code, ErrorCode::StorageNoSpace, "{e}");
    left_out(&e, "bytes free");

    // A path that could not be looked at: the neutral forms' directory
    // is open to others. Last, since it refuses every look.
    let look = known_space(&place);
    fill_for_a_move(&neutral(&place, look));
    mode(&place.settings.layout.moving_dir(), 0o755);
    for e in [
        backend.take_space(look).await.unwrap_err().pathless(&place),
        backend
            .hand_over_space(space)
            .await
            .unwrap_err()
            .pathless(&place),
        backend
            .space_data_empty(space)
            .await
            .unwrap_err()
            .pathless(&place),
    ] {
        left_out(&e, "mode 0700");
    }
    // [C160(1)] A move also prepares a space and removes one. The two
    // operations answer a deployment, a run or a deletion as they always
    // did, with the path; asked for by a move, their error passes the
    // same rule (`Backend::move_refusal`), and is still what it was.
    let prepared = backend.prepare_space(space).await.map(drop).unwrap_err();
    mode(&place.settings.layout.moving_dir(), 0o700);
    place.fake.set(|k| {
        // Maintenance fails the removal of the space's trees.
        k.maint_status.insert("remove".into(), 1);
    });
    let removed = backend.remove_space(space).await.unwrap_err();
    place.fake.set(|k| k.maint_status.clear());
    for (asked, e, dir, words) in [
        (
            "the preparation of the space's data",
            prepared,
            place.settings.layout.moving_dir().display().to_string(),
            "mode 0700",
        ),
        (
            "the removal of the space's data",
            removed,
            // The tree as maintenance's container names it.
            "/var/lib/openseat-podman/data".to_owned(),
            "ended with status 1",
        ),
    ] {
        assert!(
            e.message.contains(&dir),
            "{asked}: no path to leave out: {e}"
        );
        let (code, kind) = (e.code, backend_error(&e));
        let e = backend.move_refusal(asked, space, e).pathless(&place);
        left_out(&e, words);
        assert_eq!(e.code, code);
        assert_eq!(
            kind.map(|k| std::mem::discriminant(&k)),
            backend_error(&e).map(|k| std::mem::discriminant(&k)),
            "{e}"
        );
    }
    // An error without a path is given as it is.
    let plain = openseat_exec::error::busy("the space's data", "a unit is still stopping");
    assert_eq!(
        backend
            .move_refusal("the removal of the space's data", space, plain.clone())
            .message,
        plain.message
    );
}

/// [4.3-K] KF9: the neutral forms' directory `moving` open to others is
/// named, and no neutral form in it is written or read.
#[tokio::test]
async fn a_moving_directory_open_to_others_is_refused() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let space = known_space(&place);
    fill_for_a_move(&neutral(&place, space));
    let other = known_space(&place);
    backend.prepare_space(other).await.unwrap();
    fill_for_a_move(&space_tree(&place, other));
    mode(&place.settings.layout.moving_dir(), 0o755);
    let e = backend
        .take_space(space)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(e.message.contains("mode 0700"), "{e}");
    // A preparation looks at the neutral form too (C145(1)).
    let e = backend.prepare_space(other).await.unwrap_err();
    assert!(e.message.contains("mode 0700"), "{e}");
    let e = backend
        .hand_over_space(other)
        .await
        .unwrap_err()
        .pathless(&place);
    assert!(e.message.contains("mode 0700"), "{e}");
    assert!(space_tree(&place, other).join("private.txt").exists());
    assert!(neutral(&place, space).join("private.txt").exists());
    mode(&place.settings.layout.moving_dir(), 0o700);
    backend.take_space(space).await.unwrap();
}

/// This installation's keep tag of `id` (C144(2)): its repository names
/// the installation id of the Hub's data directory `data_dir`.
fn keep_of(data_dir: &Path, id: &str) -> String {
    let label = kind::installation_label(data_dir, false).unwrap();
    openseat_exec::podman::images::keep_tag(&label, id)
}

/// The ids of the keep tags of the old form this place's backend recorded
/// as its own.
fn keep_record_of(place: &Place) -> BTreeSet<String> {
    openseat_exec::podman::images::read_keep_record(
        &place
            .settings
            .layout
            .data_dir()
            .join(openseat_exec::podman::images::IMAGES_DIR),
    )
    .unwrap()
    .ids
}

/// [4.3-I, C141(1)] An id is kept from the moment it is chosen: the plan
/// of an environment tags its image before the build starts, and every
/// start of an instance and of a run tags the id it runs on, with no
/// housekeeping between, with this installation's tag. Mutation caught: the tag added only by the
/// hourly pass (an image pruned between the choice and the pass).
#[tokio::test]
async fn an_id_is_kept_from_the_moment_it_is_chosen() {
    if as_root() {
        return;
    }
    let keep = |place: &Place| keep_of(place.settings.layout.data_dir(), &fixture_image_id());
    let id = fixture_image_id();
    let kept = |place: &Place| place.fake.tags().get(&id).cloned().unwrap_or_default();

    // An environment: tagged before its first build container.
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    assert!(kept(&place).is_empty(), "planning alone tags nothing");
    let since = place.fake.calls().len();
    backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap();
    assert_eq!(kept(&place), BTreeSet::from([keep(&place)]));
    let calls = place.fake.calls().split_off(since);
    let tagged_at = calls.iter().position(|c| c.ends_with("/tag")).unwrap();
    assert!(
        !calls[..tagged_at]
            .iter()
            .any(|c| c.contains("/containers/create")),
        "the tag comes before any build container: {:?}",
        &calls[..tagged_at]
    );

    // An instance.
    let place = Place::new();
    let backend = established(&place).await;
    backend.start(place.spec(Network::Deny)).await.unwrap();
    assert_eq!(kept(&place), BTreeSet::from([keep(&place)]));

    // A run.
    let place = Place::new();
    let backend = established(&place).await;
    let since = place.fake.calls().len();
    let produced = place.root.path().join("produced");
    std::fs::create_dir_all(&produced).unwrap();
    place.fake.set(|k| k.run_output = Some(produced.clone()));
    backend
        .start_run(run_spec(&place, &["/bin/true"]))
        .await
        .unwrap();
    assert_eq!(kept(&place), BTreeSet::from([keep(&place)]));
    assert!(
        !place.fake.calls()[since..]
            .iter()
            .any(|c| c.starts_with("GET /images/json")),
        "no housekeeping pass ran"
    );
}

/// [4.3-I, C145(2)] The runtime is asked at every start: a keep tag it lost
/// (removed behind the Hub's back) is added again by the next start, and a
/// tag that cannot be added fails the start, the run and the build with a
/// typed answer the caller may repeat, before any container is made.
/// Mutation caught: a start that remembers the ids it tagged and asks
/// nothing (the lost tag stays lost); a failed tag that lets the start on.
#[tokio::test]
async fn a_keep_tag_lost_or_refused_is_seen_at_the_next_start() {
    if as_root() {
        return;
    }
    let id = fixture_image_id();
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    let kept = |place: &Place| place.fake.tags().get(&id).cloned().unwrap_or_default();
    backend.start(place.spec(Network::Deny)).await.unwrap();
    assert_eq!(kept(&place), BTreeSet::from([keep.clone()]));

    // Removed behind the Hub's back: the next start adds it again.
    place.fake.untag_behind(&id, &keep);
    assert!(kept(&place).is_empty());
    backend.start(place.spec(Network::Deny)).await.unwrap();
    assert_eq!(kept(&place), BTreeSet::from([keep.clone()]));

    // A tag that cannot be added: nothing starts, runs or builds.
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    place.fake.untag_behind(&id, &keep);
    place.fake.set(|k| k.tag_fails = true);
    let since = place.fake.calls().len();
    let started = backend.start(place.spec(Network::Deny)).await.unwrap_err();
    let ran = backend
        .start_run(run_spec(&place, &["/bin/true"]))
        .await
        .unwrap_err();
    let built = backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    for e in [&started, &ran, &built] {
        assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e:?}");
        assert!(e.message.contains("keep tag"), "{e:?}");
        // Nothing was made, and the callers read it so (C147(1)).
        assert!(
            openseat_exec::error::refused_by_kind_before_start(e),
            "{e:?}"
        );
    }
    let calls = place.fake.calls().split_off(since);
    assert!(
        !calls.iter().any(|c| c.contains("/containers/create")),
        "{calls:?}"
    );
    assert!(kept(&place).is_empty());
}

/// [C147(2)] The look at the image every start makes decides: a start
/// whose image names the installation's keep tag asks for no tag, and the
/// tag call of one image holds up no start of another image. Mutations
/// caught: a tag call at every start; one lock of the whole backend
/// across the tag call (the other image's start then waits for it).
#[tokio::test]
async fn the_keep_tag_is_asked_for_only_when_missing_and_one_image_waits_for_no_other() {
    if as_root() {
        return;
    }
    let id = fixture_image_id();
    let other = "e".repeat(64);
    let place = Place::new();
    place.fake.set(|k| {
        k.extra_images = vec![other.clone()];
        k.run_exits = None;
    });
    let backend = Arc::new(established(&place).await);
    let tags_asked = |place: &Place| {
        place
            .fake
            .calls()
            .iter()
            .filter(|c| c.ends_with("/tag"))
            .count()
    };
    // The first start of the fixture's image adds its tag; the next one
    // finds it named and asks for nothing.
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert_eq!(tags_asked(&place), 1);
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert_eq!(
        tags_asked(&place),
        1,
        "the tag is named: not asked for again"
    );

    // The fixture's tag lost, and its tag call slow: a start of the other
    // image does not wait for it (the call answers within the runtime's
    // time limit of 2 seconds).
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    place.fake.untag_behind(&id, &keep);
    place.fake.set(|k| k.tag_delay = Some((id.clone(), 1800)));
    let slow = {
        let (backend, spec) = (
            Arc::clone(&backend),
            run_spec(&place, &["/bin/sh", "-c", "sleep 600"]),
        );
        tokio::spawn(async move { backend.start_run(spec).await })
    };
    let asked = std::time::Instant::now();
    while tags_asked(&place) < 2 {
        assert!(asked.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut quick = run_spec(&place, &["/bin/sh", "-c", "sleep 600"]);
    quick.image = Some(other.clone());
    let began = std::time::Instant::now();
    backend.start_run(quick).await.unwrap();
    assert!(
        began.elapsed() < Duration::from_millis(1000),
        "the other image's start waited {:?}",
        began.elapsed()
    );
    assert!(!slow.is_finished(), "the slow tag call still runs");
    slow.await.unwrap().unwrap();
    assert!(place.fake.tags()[&id].contains(&keep));
    assert!(place.fake.tags()[&other].contains(&keep_of(place.settings.layout.data_dir(), &other)));
}

/// [C148(3)] The pass removes an image's keep tag between a start's look
/// at the image, which named the tag, and its start: the start ends with
/// the tag there, added again under the image's lock. Mutation caught: the
/// decision taken from the look alone (the start then runs on an image
/// with no tag).
#[tokio::test]
async fn a_tag_the_pass_removes_after_a_starts_look_is_there_when_it_starts() {
    if as_root() {
        return;
    }
    let id = fixture_image_id();
    let other = "e".repeat(64);
    let place = Place::new();
    place.fake.set(|k| {
        k.extra_images = vec![other.clone()];
        k.run_exits = None;
    });
    let backend = Arc::new(established(&place).await);
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(place.fake.tags()[&id].contains(&keep));
    // Nothing needs the fixture's image any more, as far as the pass
    // reads; a start's look at it is answered late.
    place.records.set_images_needed(&[&other]);
    place
        .fake
        .set(|k| k.inspect_reply_delay = Some((IMAGE_REF.to_owned(), 1500)));
    let looks = |place: &Place| {
        place
            .fake
            .calls()
            .iter()
            .filter(|c| {
                c.starts_with("GET /images/") && c.ends_with("/json") && *c != "GET /images/json"
            })
            .count()
    };
    let before = looks(&place);
    let starting = {
        let (backend, spec) = (
            Arc::clone(&backend),
            run_spec(&place, &["/bin/sh", "-c", "sleep 600"]),
        );
        tokio::spawn(async move { backend.start_run(spec).await })
    };
    let asked = std::time::Instant::now();
    while looks(&place) == before {
        assert!(asked.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The look was answered with the tag; the pass removes it now.
    backend.housekeeping().await.unwrap();
    assert!(
        place
            .fake
            .tags()
            .get(&id)
            .is_none_or(|tags| !tags.contains(&keep)),
        "the pass removed the tag"
    );
    assert!(!starting.is_finished(), "the look is not answered yet");
    starting.await.unwrap().unwrap();
    assert!(
        place
            .fake
            .tags()
            .get(&id)
            .is_some_and(|tags| tags.contains(&keep)),
        "the start ends with its image's tag there"
    );
}

/// [C149(5)] A start that looks at its image while the pass's removal of
/// the image's tag is under way, and is answered with the tag still
/// named, ends with the tag there: the removal is counted when it has
/// returned, so the start looks again under the image's lock. Mutation
/// caught: the removal counted before it was asked for (the start read
/// the count after that, trusted its look, and ran on an image with no
/// tag).
#[tokio::test]
async fn a_look_answered_while_the_pass_removes_the_tag_is_made_again() {
    if as_root() {
        return;
    }
    let id = fixture_image_id();
    let other = "e".repeat(64);
    let place = Place::new();
    place.fake.set(|k| {
        k.extra_images = vec![other.clone()];
        k.run_exits = None;
    });
    let backend = Arc::new(established(&place).await);
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(place.fake.tags()[&id].contains(&keep));
    // Nothing needs the fixture's image, as far as the pass reads, and
    // the runtime removes its tag slowly.
    place.records.set_images_needed(&[&other]);
    place.fake.set(|k| k.untag_delay = Some((id.clone(), 1200)));
    let untags = |place: &Place| {
        place
            .fake
            .calls()
            .iter()
            .filter(|c| c.ends_with("/untag"))
            .count()
    };
    let passing = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.housekeeping().await })
    };
    let asked = std::time::Instant::now();
    while untags(&place) == 0 {
        assert!(asked.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The removal is asked for and not done: a look still names the tag.
    assert!(place.fake.tags()[&id].contains(&keep));
    let tags_before = place
        .fake
        .calls()
        .iter()
        .filter(|c| c.ends_with("/tag"))
        .count();
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    passing.await.unwrap().unwrap();
    assert_eq!(untags(&place), 1);
    assert!(
        place
            .fake
            .tags()
            .get(&id)
            .is_some_and(|tags| tags.contains(&keep)),
        "the start ends with its image's tag there"
    );
    assert_eq!(
        place
            .fake
            .calls()
            .iter()
            .filter(|c| c.ends_with("/tag"))
            .count(),
        tags_before + 1,
        "the tag was added again by the start"
    );
}

/// [C148(3), C149(5)] While a start holds its image's lock, the pass
/// leaves the image's tag, also when the runtime's list did not name the
/// image at a pass in between (the lock's entry is then kept, not made
/// anew). Once the start has ended, a pass removes the tag nothing needs.
/// Mutations caught: the tag removed without the lock (a start then goes
/// on with an image that has no tag); the entry dropped while only the
/// lock was held (the next pass took a new lock and removed the tag).
#[tokio::test]
async fn the_pass_leaves_the_tag_of_an_image_while_a_start_holds_its_lock() {
    if as_root() {
        return;
    }
    let id = fixture_image_id();
    let other = "e".repeat(64);
    let place = Place::new();
    place.fake.set(|k| {
        k.extra_images = vec![other.clone()];
        k.run_exits = None;
    });
    let backend = Arc::new(established(&place).await);
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    let has_tag = |place: &Place| {
        place
            .fake
            .tags()
            .get(&id)
            .is_some_and(|tags| tags.contains(&keep))
    };
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(has_tag(&place));
    place.records.set_images_needed(&[&other]);
    // A start waits in its maintenance, after its decision on the tag.
    let unpacks = |place: &Place| {
        place
            .fake
            .world
            .lock()
            .unwrap()
            .maint_started
            .iter()
            .filter(|c| c.split(' ').nth(1) == Some("unpack"))
            .count()
    };
    let before = unpacks(&place);
    place
        .fake
        .set(|k| k.maint_delay = Some(("unpack".into(), 600_000)));
    let starting = {
        let (backend, spec) = (
            Arc::clone(&backend),
            run_spec(&place, &["/bin/sh", "-c", "sleep 600"]),
        );
        tokio::spawn(async move { backend.start_run(spec).await })
    };
    let asked = std::time::Instant::now();
    while unpacks(&place) == before {
        assert!(asked.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    backend.housekeeping().await.unwrap();
    assert!(has_tag(&place), "left while a start holds the lock");
    // A pass whose list does not name the image, then one whose list
    // names it again: the lock is still the one the start holds.
    place.fake.set(|k| k.removed_images = vec![id.clone()]);
    let _ = backend.housekeeping().await;
    place.fake.set(|k| k.removed_images = Vec::new());
    backend.housekeeping().await.unwrap();
    assert!(has_tag(&place), "left while a start holds the lock");
    assert!(!starting.is_finished());
    place.fake.set(|k| k.maint_delay = None);
    starting.await.unwrap().unwrap();
    assert!(has_tag(&place));
    // No start holds it now, and none chose it since: the pass removes
    // the tag that nothing needs.
    backend.housekeeping().await.unwrap();
    assert!(!has_tag(&place), "removed once no start holds the lock");
}

/// [C149(5), I13] The pass leaves the tag of an image that a start chose
/// after the pass began to read the ids needed, though the start has
/// ended and holds no lock when the pass comes to the tag; the next pass,
/// begun after the start, removes it. Mutation caught: the tag removed
/// whenever the lock was free. (That the order of the choices only grows
/// is pinned by the kind's own test of it, C150(7).) The pass is held at
/// a gate, not by a delay: it goes on when the test opens the gate.
#[tokio::test]
async fn the_pass_leaves_the_tag_of_an_image_chosen_after_its_read() {
    if as_root() {
        return;
    }
    let id = fixture_image_id();
    let other = "e".repeat(64);
    // The held call has 30 seconds, so the start beside it has them too.
    let place = patient();
    place.fake.set(|k| {
        k.extra_images = vec![other.clone()];
        k.run_exits = None;
    });
    let backend = Arc::new(established(&place).await);
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    let has_tag = |place: &Place| {
        place
            .fake
            .tags()
            .get(&id)
            .is_some_and(|tags| tags.contains(&keep))
    };
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(has_tag(&place));
    // The pass reads that only the other image is needed, and is held
    // where it adds that image's tag, before it comes to the tags it
    // removes.
    place.records.set_images_needed(&[&other]);
    place
        .fake
        .set(|k| k.tag_delay = Some((other.clone(), 60_000)));
    let tags_asked = |place: &Place| {
        place
            .fake
            .calls()
            .iter()
            .filter(|c| c.ends_with("/tag"))
            .count()
    };
    let before = tags_asked(&place);
    let passing = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.housekeeping().await })
    };
    let asked = std::time::Instant::now();
    while tags_asked(&place) == before {
        assert!(asked.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // A start chooses the fixture's image now, and ends.
    backend
        .start_run(run_spec(&place, &["/bin/sh", "-c", "sleep 600"]))
        .await
        .unwrap();
    assert!(!passing.is_finished(), "the pass still adds the other tag");
    place.fake.set(|k| k.tag_delay = None);
    passing.await.unwrap().unwrap();
    assert!(has_tag(&place), "chosen after the pass's read: left");
    backend.housekeeping().await.unwrap();
    assert!(!has_tag(&place), "the next pass removes it");
}

/// [4.3-I, C141(2), C144(2)] Two installations on one runtime user, with
/// the SAME image id: each keeps it with its own tag, and each pass
/// removes only its own, once its own records no longer need the id. A
/// keep tag of the old form this installation did not record stays and is
/// named by `check`; records that cannot say what is needed, or need no
/// id at all (a Hub on an empty database, IF4), remove nothing. Mutation
/// caught: a keep tag without the installation (the other installation's
/// tag removed with this one's).
#[tokio::test]
async fn only_the_keep_tags_this_hub_added_are_removed() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let shared = fixture_image_id();
    let other_id = "d".repeat(64);
    let old_form = |id: &str| format!("localhost/openseat/keep:{id}");
    place.fake.set(|k| k.extra_images = vec![other_id.clone()]);
    let a = established(&place).await;
    // The second installation: another data directory, the same runtime.
    let mut second = place.settings.clone();
    let b_data = place.root.path().join("hub-data-2");
    std::fs::create_dir(&b_data).unwrap();
    second.layout = Layout::new(&b_data, place.root.path().join("hub-run"));
    let b_records = Arc::new(MemoryRecords::new());
    let b = PodmanBackend::new(second, place.host.clone(), b_records.clone());
    b.establish().await.unwrap();
    let (keep_a, keep_b) = (
        keep_of(place.settings.layout.data_dir(), &shared),
        keep_of(&b_data, &shared),
    );
    assert_ne!(keep_a, keep_b);
    // An old-form tag nobody here recorded.
    place
        .fake
        .world
        .lock()
        .unwrap()
        .tags
        .insert(other_id.clone(), BTreeSet::from([old_form(&other_id)]));
    // Both start on the same id.
    a.start(place.spec(Network::Deny)).await.unwrap();
    let spec_b = place.spec(Network::Deny);
    b_records.add_space(spec_b.space_id);
    b.start(spec_b).await.unwrap();
    let tags = |place: &Place| place.fake.tags().get(&shared).cloned().unwrap_or_default();
    assert_eq!(
        tags(&place),
        BTreeSet::from([keep_a.clone(), keep_b.clone()])
    );
    // Records that cannot say, or that need nothing: nothing removed.
    a.housekeeping().await.unwrap();
    place.records.set_images_needed(&[]);
    a.housekeeping().await.unwrap();
    assert_eq!(
        tags(&place),
        BTreeSet::from([keep_a.clone(), keep_b.clone()])
    );
    // A's versions moved to another id; B's still need the shared one.
    place.records.set_images_needed(&[&other_id]);
    b_records.set_images_needed(&[&shared]);
    a.housekeeping().await.unwrap();
    b.housekeeping().await.unwrap();
    assert_eq!(tags(&place), BTreeSet::from([keep_b.clone()]));
    assert!(
        place.fake.tags()[&other_id].contains(&old_form(&other_id)),
        "the old-form tag nobody recorded stays: {:?}",
        place.fake.tags()
    );
    // `check` (observe) names it, in a note of the backend's images.
    let mut observing = place.settings.clone();
    observing.observe = true;
    let check = PodmanBackend::new(observing, place.host.clone(), place.records.clone());
    check.establish().await.unwrap();
    let notes: Vec<String> = check
        .images()
        .await
        .unwrap()
        .into_iter()
        .flat_map(|i| i.notes)
        .collect();
    let named: Vec<&String> = notes.iter().filter(|n| n.contains("did not add")).collect();
    assert_eq!(named.len(), 1, "{notes:?}");
    assert!(named[0].contains(&old_form(&other_id)), "{notes:?}");
    assert!(!named[0].contains(&keep_b), "{notes:?}");
}

/// [4.3-I, C144(2)] A keep tag of the old form this installation recorded
/// is replaced at the next pass: the new tag is added first, the old one
/// removed after, and the record forgets it. Where the new tag cannot be
/// added, the old one stays: the image is never without a tag. Mutation
/// caught: the old tag removed before the new one was added.
#[tokio::test]
async fn a_recorded_old_keep_tag_is_replaced_without_an_untagged_moment() {
    if as_root() {
        return;
    }
    let place = Place::new();
    let id = fixture_image_id();
    let old_form = format!("localhost/openseat/keep:{id}");
    let backend = established(&place).await;
    let images_dir = place
        .settings
        .layout
        .data_dir()
        .join(openseat_exec::podman::images::IMAGES_DIR);
    openseat_exec::podman::images::write_keep_record(
        &images_dir,
        &openseat_exec::podman::images::KeepRecord {
            ids: BTreeSet::from([id.clone()]),
        },
    )
    .unwrap();
    place
        .fake
        .world
        .lock()
        .unwrap()
        .tags
        .insert(id.clone(), BTreeSet::from([old_form.clone()]));
    place.records.set_images_needed(&[&id]);
    let since = place.fake.calls().len();
    backend.housekeeping().await.unwrap();
    let keep = keep_of(place.settings.layout.data_dir(), &id);
    assert_eq!(place.fake.tags()[&id], BTreeSet::from([keep]));
    assert!(keep_record_of(&place).is_empty());
    let calls = place.fake.calls().split_off(since);
    let tagged = calls.iter().position(|c| c.ends_with("/tag")).unwrap();
    let untagged = calls.iter().position(|c| c.ends_with("/untag")).unwrap();
    assert!(tagged < untagged, "{calls:?}");
}

/// [4.3-I, C141(3)] Missing is decided by asking about the image, on
/// builds too: an environment whose image's inspect answers `404` is
/// `backend.image_missing` and the id is said absent; a successful start
/// on an id said absent clears the mark at once, without a pass.
/// Mutation caught: the mark kept until the next hourly pass.
#[tokio::test]
async fn a_build_says_its_image_absent_and_a_start_clears_the_mark() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    let space = SpaceId::new();
    place.records.add_space(space);
    let spec = planned(&place, &backend, space).await;
    let id = spec.image.clone().unwrap();
    place.fake.set(|k| k.removed_images = vec![id.clone()]);
    let builds = started_of(&place).len();
    let e = backend
        .prepare(spec, openseat_exec::backend::LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
    assert_eq!(
        place.records.images_absent(&place.settings.name),
        std::slice::from_ref(&id)
    );
    assert_eq!(started_of(&place).len(), builds, "no build started");
    // Back, and an instance starts on it: the mark goes at once.
    place.fake.set(|k| k.removed_images.clear());
    let mut spec = place.spec(Network::Deny);
    spec.image = Some(id.clone());
    backend.start(spec).await.unwrap();
    assert!(place.records.images_absent(&place.settings.name).is_empty());
}

/// [4.3-I, C141(6)] `detect-interpreters --image` bounds its wait and its
/// answer and says which bound was met: within both it finds what ran;
/// an answer beyond its bound and a container that does not end are each
/// said by their bound, not as an image the shim does not run in, and no
/// container is left. Mutation caught: an answer cut at the bound read
/// as no answer.
#[tokio::test]
async fn detection_says_which_bound_it_met() {
    use openseat_exec::podman::images::{Bounds, detect_bounds};
    if as_root() {
        return;
    }
    let place = Place::new();
    let backend = established(&place).await;
    let name = place.settings.images[0].name.clone();
    let (_, found) = backend.detect_in_image(&name).await.unwrap();
    assert!(!found.python.is_empty(), "{found:?}");
    // What is not known of the toolchains is said, not left out.
    let unknown = |found: &openseat_exec::podman::images::Detected| {
        found.rust_unknown.clone().unwrap_or_default()
    };
    assert!(unknown(&found).contains("shim installed on this host"));
    place.fake.set(|k| k.programs_say = Some(b"{}\n".to_vec()));
    let (_, found) = backend.detect_in_image(&name).await.unwrap();
    assert!(unknown(&found).contains("not the shim's"), "{found:?}");
    let answer = programs_answer("1.97.0");
    place.fake.set(|k| k.programs_say = Some(answer));
    let (_, found) = backend.detect_in_image(&name).await.unwrap();
    assert_eq!(found.rust, [("1.97.0".to_owned(), CARGO.to_owned())]);
    assert_eq!(found.rust_unknown, None);
    let e = backend
        .detect_in_image_within(
            &name,
            Bounds {
                wait: detect_bounds().wait,
                answer_bytes: 512,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageUnusable, "{e}");
    assert!(e.message.contains("bound of 512 bytes"), "{e}");
    assert!(!e.message.contains("shim"), "{e}");
    // A container that never ends: the wait of a second is met.
    place.fake.set(|k| k.selftest_hangs = true);
    let e = backend
        .detect_in_image_within(
            &name,
            Bounds {
                wait: Duration::from_secs(1),
                answer_bytes: detect_bounds().answer_bytes,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageUnusable, "{e}");
    assert!(e.message.contains("wait of 1 s"), "{e}");
    let world = place.fake.world.lock().unwrap();
    assert!(
        !world.alive.values().any(|c| c.role() == "selftest"),
        "no self-test container is left"
    );
}

// ---------------------------------------------------------------------
// The programs of images (RS10)

const CARGO: &str = "/opt/rust/bin/cargo";

/// The place's image with a Python and the Rust toolchain at [`CARGO`].
fn with_rust_image(place: &mut Place) {
    with_python_image(place);
    place.settings.images[0].rust = vec![openseat_types::config::Interpreter {
        version: "1.97".into(),
        path: CARGO.into(),
    }];
    place
        .fake
        .set(|k| k.programs_say = Some(programs_answer("1.97.0")));
}

/// What the shim answers in an image with a good toolchain of `release`.
fn programs_answer(release: &str) -> Vec<u8> {
    let arch = std::env::consts::ARCH;
    let verbose = format!("rustc {release}\nhost: {arch}-unknown-linux-gnu\nrelease: {release}\n");
    let answer = json!({
        "arch": arch,
        "toolchains": [{
            "cargo": CARGO, "rustup": false,
            "cargo_says": {"ran": true, "status": 0, "output": format!("cargo {release}\n")},
            "rustc_says": {"ran": true, "status": 0, "output": verbose},
        }],
        "linkers": ["/usr/bin/cc"], "configs": [],
        "certificates": ["/etc/ssl/certs/ca-certificates.crt"],
        "loaders": [], "libraries_late": false,
        "libraries": ["libc.so.6"], "libraries_cut": false, "libc": null,
    });
    format!("{answer}\n").into_bytes()
}

/// How many self-tests of each kind ran: of the interpreters, and of the
/// programs.
fn tests_of(place: &Place) -> (usize, usize) {
    let all = bodies_of(place, "selftest");
    let programs = all
        .iter()
        .filter(|b| b["command"].to_string().contains("--programs"))
        .count();
    (all.len() - programs, programs)
}

fn versions(image: &openseat_exec::FoundImage) -> Vec<&str> {
    image
        .interpreters
        .rust
        .iter()
        .map(|i| i.version.as_str())
        .collect()
}

/// The strict structure of an entry in the releases before `[[images]] rust`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct OldEntry {
    name: String,
    reference: String,
    #[serde(default)]
    python: Vec<Value>,
    #[serde(default)]
    r: Vec<Value>,
    #[serde(default)]
    tools: BTreeMap<String, PathBuf>,
    r_platform: Option<String>,
}

/// The record of an image is what an older release reads, also for an entry
/// with `rust`: one that could not read it would examine the image again and
/// write its own. Mutation caught: the entry written whole.
#[tokio::test]
async fn the_record_of_an_image_has_no_rust_and_an_older_release_reads_it() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_rust_image(&mut place);
    let backend = established(&place).await;
    let found = backend.images().await.unwrap();
    assert_eq!(versions(&found[0]), ["1.97"], "{found:?}");
    assert!(found[0].problems.is_empty(), "{found:?}");
    let id = found[0].id.clone().unwrap();
    let dir = place.root.path().join("hub-data/podman-images");
    let record: Value =
        serde_json::from_slice(&std::fs::read(dir.join(format!("{id}.json"))).unwrap()).unwrap();
    serde_json::from_value::<OldEntry>(record["entry"].clone()).unwrap();
    assert!(dir.join(format!("{id}.programs.json")).is_file());
    // The container of the programs is made like the other self-test's.
    let body = bodies_of(&place, "selftest").pop().unwrap();
    assert_eq!(body["netns"]["nsmode"], "none");
    assert_ne!(body["user"], "0:0");
    assert!(body["command"].to_string().contains(CARGO));
}

/// An operator may add `rust` to an image the Hub has seen: it is examined
/// once, and its Python not again. So is a list that changes, and a file that
/// cannot be read.
#[tokio::test]
async fn rust_added_to_a_recorded_image_is_examined_and_offered() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_python_image(&mut place);
    let backend = established(&place).await;
    backend.images().await.unwrap();
    assert_eq!(tests_of(&place), (1, 0));
    drop(backend);
    with_rust_image(&mut place);
    let backend = established(&place).await;
    // A listing starts no container.
    let listed = backend.images_listed().await.unwrap();
    assert!(versions(&listed[0]).is_empty() && listed[0].problems.is_empty());
    assert!(listed[0].notes[0].contains("not used yet"), "{listed:?}");
    assert!(
        listed[0].notes[1].contains("not examined yet"),
        "{listed:?}"
    );
    assert_eq!(tests_of(&place), (1, 0));
    for _ in 0..2 {
        let found = backend.images().await.unwrap();
        assert_eq!(versions(&found[0]), ["1.97"]);
        assert_eq!(tests_of(&place), (1, 1));
    }
    assert_eq!(
        versions(&backend.images_listed().await.unwrap()[0]),
        ["1.97"]
    );
    let id = backend.images().await.unwrap()[0].id.clone().unwrap();
    // What a plan takes is what was found, by the id alone.
    let known = backend.known_programs(&id).unwrap().unwrap();
    assert_eq!(known.usable()[0].release, "1.97.0");
    assert_eq!(backend.known_programs(&"b".repeat(64)).unwrap(), None);
    let file = place
        .root
        .path()
        .join(format!("hub-data/podman-images/{id}.programs.json"));
    // Nothing is taken of a look by another release.
    let text = std::fs::read_to_string(&file).unwrap();
    let older = text.replace("programs\\\":1", "programs\\\":0");
    assert_ne!(older, text);
    std::fs::write(&file, older).unwrap();
    assert_eq!(backend.known_programs(&id).unwrap(), None);
    std::fs::write(&file, b"{").unwrap();
    backend.images().await.unwrap();
    assert_eq!(tests_of(&place), (1, 2));
    drop(backend);
    place.settings.images[0].rust[0].version = "1.97.0".into();
    let backend = established(&place).await;
    assert_eq!(versions(&backend.images().await.unwrap()[0]), ["1.97.0"]);
    assert_eq!(tests_of(&place), (1, 3));
    // `check` examines and keeps nothing.
    std::fs::remove_file(&file).unwrap();
    let mut observing = place.settings.clone();
    observing.observe = true;
    let check = PodmanBackend::new(observing, place.host.clone(), place.records.clone());
    check.establish().await.unwrap();
    assert_eq!(versions(&check.images().await.unwrap()[0]), ["1.97.0"]);
    assert_eq!(tests_of(&place), (1, 4));
    assert!(!file.exists());
}

/// A toolchain that cannot be used takes nothing from the image's Python.
#[tokio::test]
async fn a_broken_toolchain_is_a_problem_and_the_image_stays_usable() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_rust_image(&mut place);
    place
        .fake
        .set(|k| k.programs_say = Some(programs_answer("1.96.0")));
    let backend = established(&place).await;
    let found = backend.images().await.unwrap().remove(0);
    assert_eq!(
        found.state,
        openseat_types::api::images::ImageState::Usable,
        "{found:?}"
    );
    assert_eq!(found.interpreters.python.len(), 1);
    assert!(versions(&found).is_empty());
    assert!(found.problems[0].contains("reports 1.96.0"), "{found:?}");
}

/// A shim of an earlier release ends without an answer, and something in the
/// image may write another: only Rust is refused, nothing is kept, and a Hub
/// that starts again asks again.
#[tokio::test]
async fn a_shim_that_does_not_know_the_question_refuses_only_rust() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_rust_image(&mut place);
    let large = vec![b'x'; 48 << 20];
    let whole = programs_answer("1.97.0");
    let cut = whole[..whole.len() / 2].to_vec();
    for (say, status, why) in [
        (None, 0, "shim installed on this host does not know"),
        (Some(b"{}\n".to_vec()), 0, "not the shim's"),
        (Some(large), 0, "larger than its bound"),
        (Some(cut), 0, "cut short: the disk"),
        (Some(whole.clone()), 1, "could not write the answer"),
        (Some(whole.clone()), 137, "was killed"),
        (Some(whole), 139, "the signal 11"),
    ] {
        place.fake.set(|k| {
            k.programs_say = say.clone();
            k.programs_status = status;
        });
        let backend = established(&place).await;
        let found = backend.images().await.unwrap().remove(0);
        assert_eq!(
            found.state,
            openseat_types::api::images::ImageState::Usable,
            "{found:?}"
        );
        assert!(versions(&found).is_empty());
        assert!(found.problems[0].contains(why), "{found:?}");
    }
    place.fake.set(|k| {
        k.programs_say = Some(programs_answer("1.97.0"));
        k.programs_status = 0;
    });
    let backend = established(&place).await;
    assert_eq!(versions(&backend.images().await.unwrap()[0]), ["1.97"]);
}

/// A compiler that did not answer in time on a busy host says nothing of the
/// image: it is not written down. This process says it again for some
/// minutes, so that no deployment waits for another container; a Hub that
/// starts, and `check --again`, ask again.
#[tokio::test]
async fn a_toolchain_that_was_slow_once_is_not_held_against_the_image() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_rust_image(&mut place);
    let said = String::from_utf8(programs_answer("1.97.0")).unwrap();
    let mut slow: Value = serde_json::from_str(said.trim()).unwrap();
    slow["toolchains"][0]["rustc_says"] =
        json!({"ran": false, "error": "did not answer within 10 s", "undecided": true});
    let slow = format!("{slow}\n").into_bytes();
    place.fake.set(|k| k.programs_say = Some(slow.clone()));
    let backend = established(&place).await;
    for _ in 0..3 {
        let found = backend.images().await.unwrap().remove(0);
        assert!(versions(&found).is_empty());
        assert!(
            found.problems[0].contains("cannot be used now"),
            "{found:?}"
        );
        assert_eq!(tests_of(&place), (1, 1));
    }
    // A listing says it too, and a question about the image is not another
    // container.
    let listed = backend.images_listed().await.unwrap();
    assert!(listed[0].problems[0].contains("10 s"), "{listed:?}");
    let id = listed[0].id.clone().unwrap();
    backend.programs_of(&id).await.unwrap();
    assert!(backend.known_programs(&id).unwrap().is_some());
    assert_eq!(tests_of(&place), (1, 1));
    let dir = place.root.path().join("hub-data/podman-images");
    assert!(!dir.join(format!("{id}.programs.json")).exists());
    place
        .fake
        .set(|k| k.programs_say = Some(programs_answer("1.97.0")));
    assert!(versions(&backend.images().await.unwrap()[0]).is_empty());
    let mut observing = place.settings.clone();
    observing.observe = true;
    let check = PodmanBackend::new(observing, place.host.clone(), place.records.clone());
    assert!(check.establish_needed(None).await);
    check.establish().await.unwrap();
    assert_eq!(versions(&check.images().await.unwrap()[0]), ["1.97"]);
    assert_eq!(tests_of(&place), (2, 2));
    let backend = established(&place).await;
    assert_eq!(versions(&backend.images().await.unwrap()[0]), ["1.97"]);
}

/// The toolchains of an image that no entry refers to any more are in its
/// file alone. When that cannot be read, they are not known, and the image is
/// not taken for one without any.
#[tokio::test]
async fn a_file_that_cannot_be_read_is_not_an_image_without_toolchains() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_rust_image(&mut place);
    let backend = established(&place).await;
    let id = backend.images().await.unwrap()[0].id.clone().unwrap();
    drop(backend);
    place.settings.images[0].reference = "localhost/another:1".into();
    place.settings.images[0].rust.clear();
    let backend = established(&place).await;
    let kept = backend.programs_of(&id).await.unwrap();
    assert_eq!(kept.toolchains.len(), 1);
    let dir = place.root.path().join("hub-data/podman-images");
    std::fs::write(dir.join(format!("{id}.programs.json")), b"{").unwrap();
    let e = backend.programs_of(&id).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeRefused, "{e}");
    assert!(e.message.contains("cannot be read"), "{e}");
    assert_eq!(tests_of(&place), (1, 1));
}

/// An uploaded program needs no toolchain: the image that lists none is
/// examined when it is first asked about, and once. One that the runtime does
/// not hold is missing.
#[tokio::test]
async fn an_image_without_rust_is_examined_when_it_is_asked_about() {
    if as_root() {
        return;
    }
    let mut place = Place::new();
    with_rust_image(&mut place);
    place.settings.images[0].rust = Vec::new();
    let backend = established(&place).await;
    let id = backend.images().await.unwrap()[0].id.clone().unwrap();
    assert_eq!(tests_of(&place), (1, 0));
    for _ in 0..2 {
        let programs = backend.programs_of(&id).await.unwrap();
        assert!(programs.toolchains.is_empty());
        assert!(programs.libraries.contains("libc.so.6"));
        assert_eq!(tests_of(&place), (1, 1));
    }
    place.fake.set(|k| k.image_missing = true);
    let e = backend.programs_of(&id).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendImageMissing, "{e}");
}

// ---------------------------------------------------------------------
// Volumes (GX4)

/// A place whose host is ready for volumes, and their directory.
fn with_volumes_place() -> (Place, PathBuf) {
    let mut place = Place::new();
    let volumes = place.root.path().canonicalize().unwrap().join("volumes");
    place.settings.layout = place.settings.layout.clone().with_volumes_dir(&volumes);
    let root = volumes.join("podman").join(&place.settings.name);
    std::fs::create_dir_all(&root).unwrap();
    mode(&root, 0o700);
    (place, root)
}

const GROUP: u32 = 61_001;
const QUOTA: u64 = 1 << 30;

/// A volume of the group `group`, as the Hub makes and records one.
async fn volume_of(place: &Place, backend: &PodmanBackend, group: u32) -> VolumeId {
    let id = VolumeId::new();
    let made = backend.create_volume(id, QUOTA, false, Some(group)).await;
    assert_eq!(
        made.unwrap(),
        MadeVolume {
            group_id: Some(group),
            project_id: None
        }
    );
    place.records.set_volume_group(id, Some(group));
    id
}

fn mounted(volume_id: VolumeId, target: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        volume_id,
        target: target.into(),
        read_only,
    }
}

/// The containers made for instances and runs.
fn made(place: &Place) -> usize {
    bodies_of(place, "instance").len() + bodies_of(place, "run").len()
}

/// The commands of maintenance that work on volumes.
fn volume_work(place: &Place) -> Vec<String> {
    let world = place.fake.world.lock().unwrap();
    let started = world.maint_started.iter();
    started.filter(|c| c.contains("-volume")).cloned().collect()
}

fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<String> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn is_busy(e: &Error) -> bool {
    openseat_exec::error::Error::of(e)
        == Some(openseat_exec::error::Error::Busy("the volume".to_owned()))
}

/// The shared cases of every kind with volumes, with the workloads run here
/// and the volumes made and removed by the shim's own code. Not shown here:
/// what only the runtime does, that is the ids, the groups and a mount that
/// is read-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kind_passes_the_volume_cases_on_a_fake_runtime() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    stat(&place.host.proc_root, CONMON, "conmon", 7);
    let harness = Harness::new(&place.settings.layout, "/usr/bin/python3").unwrap();
    let bundle = harness.bundle().to_path_buf();
    place.fake.set(|k| {
        k.workloads = Some(bundle);
        k.run_exits = None;
    });
    let backend =
        with_image::WithImage::new(established(&place).await, place.records.clone(), IMAGE_REF);
    volumes::run_all(&backend, &harness, false).await;
    assert_eq!(names_in(&root), Vec::<String>::new());
}

/// GX-27: an instance and a run get the volumes of their spec at their
/// places, the groups, the mask, a label, and the groups as what the shim
/// compares. Without volumes there is none of it. Mutations caught: the
/// label left out; the volumes left out of a run; one group only.
#[tokio::test]
async fn an_instance_and_a_run_get_their_volumes() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let backend = established(&place).await;
    let shared = volume_of(&place, &backend, GROUP + 1).await;
    let papers = volume_of(&place, &backend, GROUP).await;
    let both = vec![
        mounted(shared, "/mnt/shared", false),
        mounted(papers, "/mnt/team/papers", true),
    ];
    let mut spec = place.spec(Network::Deny);
    spec.volumes = both.clone();
    spec.env
        .insert("OPENSEAT_VOLUME_SHARED".into(), "/mnt/shared".into());
    backend.start(spec.clone()).await.unwrap();
    let mut run = run_spec(&place, &["/bin/true"]);
    run.volumes = both;
    backend.start_run(run.clone()).await.unwrap();
    for id in [&spec.instance_id, &run.instance_id] {
        let body = instance_body(&place, &container_name(id));
        assert_eq!(body["groups"], json!(["61001", "61002"]));
        assert_eq!(body["umask"], "0007");
        assert_eq!(body["labels"][VOLUMES_LABEL], format!("{shared},{papers}"));
        let command = body["command"].to_string();
        assert!(
            command.contains(&format!(
                r#""--groups","61001,61002","--as","{}","--","#,
                body["user"].as_str().unwrap()
            )),
            "{command}"
        );
        let mounts = body["mounts"].as_array().unwrap();
        for (volume, at, rights) in [
            (shared, "/mnt/shared", "rw"),
            (papers, "/mnt/team/papers", "ro"),
        ] {
            let found = mounts.iter().find(|m| m["destination"] == at).unwrap();
            assert_eq!(found["source"], json!(root.join(volume.to_string())));
            assert_eq!(found["options"][0], rights);
        }
    }
    // The variable names the place inside, as given.
    let env = std::fs::read_to_string(place.instance_dir(&spec).join("env")).unwrap();
    assert!(env.contains("/mnt/shared"), "{env}");

    let spec = place.spec(Network::Deny);
    backend.start(spec.clone()).await.unwrap();
    let body = instance_body(&place, &container_name(&spec.instance_id));
    assert_eq!(body.get("groups"), None);
    assert_eq!(body["labels"].get(VOLUMES_LABEL), None);
    assert!(!body.to_string().contains("--groups"), "{body}");
    // Nothing but these has a volume.
    let world = place.fake.world.lock().unwrap();
    let with = world.bodies.iter().filter(|b| b.get("groups").is_some());
    assert_eq!(with.count(), 2);
}

/// A start with a volume that cannot be mounted is refused with its code
/// before anything is made for it, and marked so: it is no crash of the
/// app. Mutations caught: the check of the volumes left out; the group not
/// compared with the range; a start not marked.
#[tokio::test]
async fn a_start_without_its_volumes_makes_nothing() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let backend = established(&place).await;
    let good = volume_of(&place, &backend, GROUP).await;
    let recorded = |group| {
        let id = VolumeId::new();
        place.records.set_volume_group(id, group);
        id
    };
    let (gone, without, outside) = (recorded(Some(GROUP)), recorded(None), recorded(Some(1000)));
    let half = recorded(Some(GROUP));
    std::fs::create_dir(root.join(half.to_string())).unwrap();
    mode(&root.join(half.to_string()), 0o700);
    let other_group = volume_of(&place, &backend, GROUP).await;
    place.records.set_volume_group(other_group, Some(GROUP + 1));
    let unknown = VolumeId::new();
    let at = |id| mounted(id, "/mnt/shared", false);
    let cases = [
        (
            vec![at(unknown)],
            ErrorCode::VolumeNotFound,
            unknown.to_string(),
        ),
        (vec![at(gone)], ErrorCode::VolumeNotFound, gone.to_string()),
        (vec![at(half)], ErrorCode::VolumeNotFound, half.to_string()),
        (
            vec![mounted(good, "/mnt/good", false), at(other_group)],
            ErrorCode::VolumeNotFound,
            other_group.to_string(),
        ),
        (
            vec![at(without)],
            ErrorCode::VolumeUnsupported,
            "group".into(),
        ),
        (
            vec![at(outside)],
            ErrorCode::VolumeUnsupported,
            "volume_gids".into(),
        ),
        (
            vec![mounted(good, "/etc", false)],
            ErrorCode::VolumePathInvalid,
            "/etc".into(),
        ),
        (
            vec![at(good), at(good)],
            ErrorCode::VolumePathInvalid,
            "twice".into(),
        ),
        (
            vec![at(good); 9],
            ErrorCode::VolumeTooMany,
            "at most 8".into(),
        ),
    ];
    let refused = async |volumes: Vec<VolumeMount>, code: ErrorCode, words: &str| {
        let mut spec = place.spec(Network::Deny);
        spec.volumes = volumes.clone();
        let mut run = run_spec(&place, &["/bin/true"]);
        run.volumes = volumes;
        for (name, e) in [
            ("start", backend.start(spec.clone()).await.unwrap_err()),
            (
                "start_run",
                backend.start_run(run.clone()).await.unwrap_err(),
            ),
        ] {
            assert_eq!(e.code, code, "{name}: {e}");
            assert!(e.message.contains(words), "{name}: {words}: {e}");
            assert!(
                openseat_exec::error::refused_before_start(&e),
                "{name}: {e}"
            );
        }
        assert_eq!(made(&place), 0);
        assert!(!place.instance_dir(&spec).exists());
        assert!(!note_of(&place, &run).exists());
    };
    for (volumes, code, words) in cases {
        refused(volumes, code, &words).await;
    }
    // Maintenance that fails starts nothing either; nor a set-up without
    // volumes, nor a directory that is not there, as when its disk is not
    // mounted: and it is not made.
    place.fake.set(|k| {
        k.maint_status.insert("check-volumes".into(), 1);
    });
    refused(vec![at(good)], ErrorCode::BackendRuntimeRefused, "volumes").await;
    place.fake.set(|k| k.maint_status.clear());
    let setup = place.root.path().join("etc/podman-setup");
    std::fs::write(&setup, "1\n").unwrap();
    refused(
        vec![at(good)],
        ErrorCode::VolumeUnsupported,
        "administrator",
    )
    .await;
    let why = backend.volume_support().await.reason.unwrap();
    assert!(why.contains(PRINT_SETUP), "{why}");
    std::fs::write(&setup, "2\n").unwrap();
    let away = root.with_file_name("away");
    std::fs::rename(&root, &away).unwrap();
    let before = volume_work(&place).len();
    refused(vec![at(good)], ErrorCode::VolumeUnsupported, "volumes").await;
    let e = backend.create_volume(VolumeId::new(), QUOTA, false, Some(GROUP));
    assert_eq!(e.await.unwrap_err().code, ErrorCode::VolumeUnsupported);
    let e = backend.remove_volume(good).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{e}");
    assert_eq!(volume_work(&place).len(), before, "no container for it");
    assert!(!root.exists());
    // Once it is back, the volume is.
    std::fs::rename(&away, &root).unwrap();
    let mut spec = place.spec(Network::Deny);
    spec.volumes = vec![at(good)];
    backend.start(spec).await.unwrap();
}

/// What makes, measures and removes is refused with its code, and the
/// group is one of the entry's.
#[tokio::test]
async fn a_volume_is_made_only_with_a_group_of_the_entry() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let backend = established(&place).await;
    for group in [None, Some(0), Some(60_999), Some(62_000)] {
        let e = backend.create_volume(VolumeId::new(), QUOTA, false, group);
        let e = e.await.unwrap_err();
        assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{group:?}: {e}");
    }
    assert_eq!(names_in(&root), Vec::<String>::new());
    // A making that fails is an error, and its volume is none.
    place.fake.set(|k| {
        k.maint_status.insert("make-volume".into(), 1);
    });
    let id = VolumeId::new();
    let e = backend.create_volume(id, QUOTA, false, Some(GROUP)).await;
    assert_eq!(e.unwrap_err().code, ErrorCode::BackendRuntimeRefused);
    place.records.set_volume_group(id, Some(GROUP));
    let e = backend.measure_volume(id).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeNotFound, "{e}");
    // So is a removal, which may be asked again.
    place.fake.set(|k| k.maint_status.clear());
    let id = volume_of(&place, &backend, GROUP).await;
    place.fake.set(|k| {
        k.maint_status.insert("remove-volume".into(), 1);
    });
    assert!(backend.remove_volume(id).await.is_err());
    place.fake.set(|k| k.maint_status.clear());
    assert!(backend.remove_volume(id).await.unwrap());
}

/// A volume is not removed under what uses it: an instance or a run that
/// runs, also one of a Hub before this one, and a start under way. Mutations
/// caught: the look at the containers left out; a start that holds nothing;
/// a hold that is not given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_in_use_is_not_removed() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let backend = Arc::new(established(&place).await);
    let (id, other) = (
        volume_of(&place, &backend, GROUP).await,
        volume_of(&place, &backend, GROUP + 1).await,
    );
    let start = |b: &Arc<PodmanBackend>| {
        let mut spec = place.spec(Network::Deny);
        spec.volumes = vec![mounted(id, "/mnt/shared", true)];
        let (b, instance) = (b.clone(), InstanceRef::new(spec.instance_id.clone()));
        (instance, tokio::spawn(async move { b.start(spec).await }))
    };
    let (instance, started) = start(&backend);
    started.await.unwrap().unwrap();
    // The next Hub sees it by the container's label.
    let next = Arc::new(established(&place).await);
    for hub in [&backend, &next] {
        let e = hub.remove_volume(id).await.unwrap_err();
        assert!(is_busy(&e) && e.message.contains(&id.to_string()), "{e:?}");
    }
    backend.measure_volume(id).await.unwrap();
    assert!(backend.remove_volume(other).await.unwrap(), "another one");
    let name = container_name(&instance.instance_id);
    // Ended, and not deleted yet: nothing of it runs.
    place.fake.end(&name, 0);
    assert_eq!(names_in(&root), [id.to_string()]);

    // A start under way holds it before there is a container.
    place
        .fake
        .set(|k| k.maint_delay = Some(("check-volumes".into(), 60_000)));
    let (_, started) = start(&backend);
    until("the look at the volumes", || {
        let work = volume_work(&place);
        work.iter().filter(|c| c.contains("check-volumes")).count() == 2
    })
    .await;
    assert!(is_busy(&backend.remove_volume(id).await.unwrap_err()));
    place.fake.set(|k| k.maint_delay = None);
    let started = started.await.unwrap().unwrap();
    let grace = Duration::from_secs(1);
    backend.stop(&started, grace).await.unwrap();
    assert!(backend.remove_volume(id).await.unwrap());
    assert!(!backend.remove_volume(id).await.unwrap());
    assert_eq!(names_in(&root), Vec::<String>::new());
}

/// The helper's side of a hard quota: what it answers to each request, and
/// what it was asked.
struct Quotas {
    asked: Arc<Mutex<Vec<(String, u64)>>>,
    socket: PathBuf,
}

impl Quotas {
    fn client(&self) -> HelperClient {
        HelperClient::new(&self.socket)
    }
}

/// A helper of the protocol version `newest` whose answer to a quota is
/// `answer`, which gets the volume's directory.
fn quotas(
    place: &Place,
    newest: u32,
    answer: impl Fn(&Path) -> Outcome + Send + Sync + 'static,
) -> Quotas {
    use openseat_types::helper_protocol::{
        Operation, Reply, Request, Response, decode_body, decode_len, encode_frame,
    };
    let sockets = std::fs::read_dir(place.root.path()).unwrap().count();
    let socket = place.root.path().join(format!("h{sockets}"));
    let listener = UnixListener::bind(&socket).unwrap();
    let asked: Arc<Mutex<Vec<(String, u64)>>> = Arc::default();
    let (seen, volumes) = (asked.clone(), place.settings.layout.volumes_dir());
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let mut prefix = [0u8; 4];
            conn.read_exact(&mut prefix).await.unwrap();
            let mut body = vec![0u8; decode_len(prefix).unwrap()];
            conn.read_exact(&mut body).await.unwrap();
            let request: Request = decode_body(&body).unwrap();
            let outcome = match &request.operation {
                _ if request.version > newest => refusal(HelperErrorCode::UnsupportedVersion),
                Operation::List => Outcome::Ok {
                    reply: Reply::Units { units: Vec::new() },
                },
                Operation::VolumeQuota {
                    backend,
                    volume_id,
                    quota_bytes,
                } => {
                    let named = format!("{backend}/{volume_id}");
                    let dir = volumes.join("podman").join(&named);
                    seen.lock().unwrap().push((named, *quota_bytes));
                    // An answer may wait for the test, which must not wait
                    // for its turn on this thread.
                    use tokio::runtime::{Handle, RuntimeFlavor};
                    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
                        tokio::task::block_in_place(|| answer(&dir))
                    } else {
                        answer(&dir)
                    }
                }
                other => panic!("{other:?}"),
            };
            let response = Response {
                version: request.version.min(newest),
                id: request.id,
                outcome,
            };
            let _ = conn.write_all(&encode_frame(&response).unwrap()).await;
        }
    });
    Quotas { asked, socket }
}

fn refusal(code: HelperErrorCode) -> Outcome {
    Outcome::Error {
        code,
        message: "the helper's words".into(),
    }
}

fn done() -> Outcome {
    Outcome::Ok {
        reply: openseat_types::helper_protocol::Reply::Done,
    }
}

/// GX-29, DL-17: a hard quota is set by the helper on the finished, empty
/// directory before anything can mount it, or there is no volume at all.
/// Mutations caught: the mark left out; what was made left there; the
/// confirmation left out; a measured quota sent to the helper.
#[tokio::test]
async fn a_hard_quota_is_set_before_the_volume_counts_or_there_is_none() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let good = quotas(&place, 9, |dir| {
        let found = std::fs::metadata(dir).unwrap();
        let as_made = found.permissions().mode() & 0o7777 == 0o2770;
        let waits = dir.with_file_name(format!(
            "{}.unconfirmed",
            dir.file_name().unwrap().to_str().unwrap()
        ));
        if as_made && waits.exists() && names_in(dir).is_empty() {
            done()
        } else {
            refusal(HelperErrorCode::Failed)
        }
    });
    let backend = established(&place)
        .await
        .with_volume_quotas(good.client(), true);
    let id = VolumeId::new();
    let made = backend.create_volume(id, QUOTA, true, Some(GROUP)).await;
    assert_eq!(made.unwrap().group_id, Some(GROUP));
    assert_eq!(names_in(&root), [id.to_string()], "confirmed");
    assert_eq!(*good.asked.lock().unwrap(), [(format!("pod/{id}"), QUOTA)]);
    place.records.set_volume_group(id, Some(GROUP));
    let measured = volume_of(&place, &backend, GROUP + 1).await;
    backend.resize_volume(measured, 7, false).await.unwrap();
    assert_eq!(
        good.asked.lock().unwrap().len(),
        1,
        "not for a measured one"
    );

    // A helper that works on something else is asked again.
    let once = std::sync::atomic::AtomicBool::new(true);
    let busy = quotas(&place, 9, move |_| {
        if once.swap(false, std::sync::atomic::Ordering::SeqCst) {
            refusal(HelperErrorCode::Busy)
        } else {
            done()
        }
    });
    let with_busy = established(&place)
        .await
        .with_volume_quotas(busy.client(), true);
    let made = with_busy.create_volume(VolumeId::new(), QUOTA, true, Some(GROUP + 2));
    made.await.unwrap();
    assert_eq!(busy.asked.lock().unwrap().len(), 2);

    // The helper cannot, is too old, does not answer, or there is none.
    let left = names_in(&root);
    let unable = quotas(&place, 9, |_| {
        refusal(HelperErrorCode::VolumeQuotaUnavailable)
    });
    let old = quotas(&place, 8, |_| panic!("asked"));
    let none = HelperClient::new(place.root.path().join("nobody"));
    let hard = async |backend: &PodmanBackend, words: &str| {
        let e = backend
            .create_volume(VolumeId::new(), QUOTA, true, Some(GROUP))
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::VolumeQuotaUnavailable, "{words}: {e}");
        assert!(e.message.contains("administrator"), "{words}: {e}");
        for hidden in [words, "the helper's words", "/"] {
            assert!(!e.message.contains(hidden), "{hidden}: {e}");
        }
        assert_eq!(names_in(&root), left, "{words}");
    };
    for (helper, words) in [
        (unable.client(), "refused"),
        (old.client(), "Upgrade openseat-helper"),
        (none, "does not answer"),
    ] {
        let backend = established(&place).await.with_volume_quotas(helper, true);
        hard(&backend, words).await;
        let support = backend.volume_support().await;
        assert!(support.volumes && !support.hard_quota, "{support:?}");
        assert!(support.reason.is_some());
    }
    hard(&established(&place).await, "the Hub has none").await;

    // Any other failure leaves nothing either, that of the last step too.
    let failing = quotas(&place, 9, |_| refusal(HelperErrorCode::Failed));
    let with_failing = established(&place)
        .await
        .with_volume_quotas(failing.client(), true);
    let e = with_failing
        .create_volume(VolumeId::new(), QUOTA, true, Some(GROUP))
        .await
        .unwrap_err();
    assert!(!e.message.contains("the helper's words"), "{e}");
    assert_eq!(names_in(&root), left);
}

/// A Hub that ends between the directory and its quota leaves a volume that
/// nothing mounts; another quota call confirms it, or it is removed.
/// Mutation caught: a changed quota that confirms nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_whose_quota_was_cut_off_is_never_mounted() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let silent = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let hangs = silent.clone();
    let helper = quotas(&place, 9, move |_| {
        while hangs.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    });
    let backend = Arc::new(
        established(&place)
            .await
            .with_volume_quotas(helper.client(), true),
    );
    for n in 1..=2 {
        silent.store(true, std::sync::atomic::Ordering::SeqCst);
        let id = VolumeId::new();
        let cut = tokio::spawn({
            let backend = backend.clone();
            async move { backend.create_volume(id, QUOTA, true, Some(GROUP)).await }
        });
        until("the quota is asked", || {
            helper.asked.lock().unwrap().len() == n
        })
        .await;
        cut.abort();
        assert!(cut.await.unwrap_err().is_cancelled());
        silent.store(false, std::sync::atomic::Ordering::SeqCst);
        place.records.set_volume_group(id, Some(GROUP));
        assert_eq!(
            names_in(&root),
            [id.to_string(), format!("{id}.unconfirmed")]
        );

        // A Hub started since.
        let next = place.backend().with_volume_quotas(helper.client(), true);
        next.establish().await.unwrap();
        next.housekeeping().await.unwrap();
        let mut spec = place.spec(Network::Deny);
        spec.volumes = vec![mounted(id, "/mnt/shared", false)];
        let e = next.start(spec.clone()).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::VolumeQuotaUnavailable, "{e}");
        assert!(e.message.contains("never confirmed"), "{e}");
        assert!(openseat_exec::error::refused_before_start(&e));
        if n == 1 {
            next.resize_volume(id, QUOTA, true).await.unwrap();
            assert_eq!(helper.asked.lock().unwrap().len(), 2);
            next.start(spec.clone()).await.unwrap();
            let instance = InstanceRef::new(spec.instance_id);
            next.stop(&instance, Duration::from_secs(1)).await.unwrap();
            helper.asked.lock().unwrap().pop();
        }
        assert!(next.remove_volume(id).await.unwrap());
        assert_eq!(names_in(&root), Vec::<String>::new());
    }
}

/// What the helper answers to a quota is told as what it is, without its
/// words, which can name a device of the host, and a volume that it never confirmed stays one that nothing
/// mounts. A volume that is being made is never "not found": then the
/// helper and the Hub do not see the same.
#[tokio::test]
async fn what_the_helper_says_of_a_quota_is_told() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    // Never confirmed: made for a quota, and nothing said since.
    let unconfirmed = volume_of(&place, &established(&place).await, GROUP).await;
    std::fs::write(root.join(format!("{unconfirmed}.unconfirmed")), "").unwrap();
    let left = names_in(&root);
    for (code, made, changed) in [
        // A mount beneath `storage.volumes_dir`, a limit that was changed
        // outside, another entry that cannot be read.
        (
            HelperErrorCode::VolumeQuotaUnavailable,
            ErrorCode::VolumeQuotaUnavailable,
            ErrorCode::VolumeQuotaUnavailable,
        ),
        // No such volume or entry; the volume is a mount.
        (
            HelperErrorCode::VolumeUnknown,
            ErrorCode::VolumeQuotaUnavailable,
            ErrorCode::VolumeNotFound,
        ),
        // It holds files and has no project, or has another's.
        (
            HelperErrorCode::Refused,
            ErrorCode::VolumeQuotaUnavailable,
            ErrorCode::VolumeQuotaUnavailable,
        ),
    ] {
        let helper = quotas(&place, 9, move |_| refusal(code));
        let backend = established(&place)
            .await
            .with_volume_quotas(helper.client(), true);
        let e = backend
            .create_volume(VolumeId::new(), QUOTA, true, Some(GROUP + 1))
            .await
            .unwrap_err();
        assert_eq!(e.code, made, "{code:?}: {e}");
        assert!(!e.message.contains("the helper's words"), "{code:?}: {e}");
        let e = backend.resize_volume(unconfirmed, QUOTA, true).await;
        let e = e.unwrap_err();
        assert_eq!(e.code, changed, "{code:?}: {e}");
        assert!(!e.message.contains("the helper's words"), "{code:?}: {e}");
        assert_eq!(names_in(&root), left, "{code:?}");
        let mut spec = place.spec(Network::Deny);
        spec.volumes = vec![mounted(unconfirmed, "/mnt/shared", false)];
        let e = backend.start(spec).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::VolumeQuotaUnavailable, "{code:?}: {e}");
        assert!(e.message.contains("never confirmed"), "{code:?}: {e}");
    }
}

/// A file system of the volumes that stands still, for as long as the
/// answer is `true`.
fn stands_still(place: &Place) -> Arc<std::sync::atomic::AtomicBool> {
    let still = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let now = still.clone();
    place.host.looks.threads().set_before(move || {
        while now.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    still
}

/// A directory of volumes on a file system that does not answer stops
/// nothing but volumes: the backend comes up, what has no volume starts, and
/// all that needs one is refused, at once when both threads wait. Mutations
/// caught: the looks in the threads of the data directory; no time limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_of_volumes_that_stands_still_stops_nothing_else() {
    if as_root() {
        return;
    }
    let (place, _root) = with_volumes_place();
    let still = stands_still(&place);
    let backend = place.backend();
    let soon = tokio::time::timeout(Duration::from_secs(20), backend.establish());
    let caps = soon.await.expect("it has a limit").unwrap();
    let note = caps.note.unwrap_or_default();
    assert!(
        note.contains("has no volumes for galaxies") && note.contains("did not answer in time"),
        "{note}"
    );
    backend.start(place.spec(Network::Deny)).await.unwrap();
    let support = backend.volume_support().await;
    assert!(!support.volumes, "{support:?}");
    // Both threads wait now.
    let began = std::time::Instant::now();
    let id = VolumeId::new();
    place.records.set_volume_group(id, Some(GROUP));
    let mut spec = place.spec(Network::Deny);
    spec.volumes = vec![mounted(id, "/mnt/shared", false)];
    let e = backend.start(spec.clone()).await.unwrap_err();
    assert!(openseat_exec::error::refused_before_start(&e), "{e}");
    for e in [
        e,
        backend
            .create_volume(id, QUOTA, false, Some(GROUP))
            .await
            .unwrap_err(),
        backend.measure_volume(id).await.unwrap_err(),
        backend.remove_volume(id).await.unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{e}");
    }
    assert!(
        began.elapsed() < Duration::from_millis(390),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(volume_work(&place), Vec::<String>::new());

    still.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut again = 0;
    while !backend.volume_support().await.volumes {
        again += 1;
        assert!(again < 100, "it answers again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    backend
        .create_volume(id, QUOTA, false, Some(GROUP))
        .await
        .unwrap();
    backend.start(spec).await.unwrap();
}

/// One walk through a volume at a time: measures cannot take the places of
/// all other maintenance. The others wait for their turn, a measure shortly,
/// and hold nothing meanwhile: what they wait to walk through can be mounted.
/// Mutations caught: a measure, or a removal, that does not ask; no limit;
/// the volume held while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_volume_is_walked_at_a_time() {
    if as_root() {
        return;
    }
    let (place, _root) = with_volumes_place();
    let backend = Arc::new(established(&place).await);
    let a = volume_of(&place, &backend, GROUP).await;
    let b = volume_of(&place, &backend, GROUP + 1).await;
    let c = volume_of(&place, &backend, GROUP + 2).await;
    for op in ["measure-volume", "remove-volume"] {
        place
            .fake
            .set(|k| k.maint_delay = Some((op.into(), 60_000)));
        let walk = tokio::spawn({
            let backend = backend.clone();
            async move {
                match op {
                    "measure-volume" => backend.measure_volume(a).await.map(drop),
                    _ => backend.remove_volume(a).await.map(drop),
                }
            }
        });
        until("the walk", || {
            volume_work(&place).last().is_some_and(|c| c.contains(op))
        })
        .await;
        let waits = tokio::spawn({
            let (backend, id) = (backend.clone(), if op == "measure-volume" { b } else { c });
            async move { backend.remove_volume(id).await }
        });
        let before = volume_work(&place).len();
        let e = backend.measure_volume(c).await.unwrap_err();
        assert!(is_busy(&e), "{op}: {e}");
        assert!(e.message.contains("one volume at a time"), "{op}: {e}");
        assert!(!waits.is_finished(), "{op}: the removal waits");
        assert_eq!(volume_work(&place).len(), before, "{op}");
        if op == "measure-volume" {
            // The removal that waits keeps no app from its volume.
            let mut spec = place.spec(Network::Deny);
            spec.volumes = vec![mounted(b, "/mnt/shared", false)];
            backend.start(spec.clone()).await.unwrap();
            place.fake.set(|k| k.maint_delay = None);
            let e = waits.await.unwrap().unwrap_err();
            assert!(e.message.contains("still runs"), "{e}");
            let instance = InstanceRef::new(spec.instance_id);
            backend
                .stop(&instance, Duration::from_secs(1))
                .await
                .unwrap();
        } else {
            place.fake.set(|k| k.maint_delay = None);
            assert!(waits.await.unwrap().unwrap());
        }
        walk.await.unwrap().unwrap();
    }
    assert!(backend.remove_volume(b).await.unwrap());
}

/// Measures that somebody repeats without a pause keep no removal from its
/// turn. Mutation caught: a removal that asks once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_has_its_turn_while_measures_repeat() {
    if as_root() {
        return;
    }
    let (place, _root) = with_volumes_place();
    let backend = Arc::new(established(&place).await);
    let a = volume_of(&place, &backend, GROUP).await;
    let b = volume_of(&place, &backend, GROUP + 1).await;
    place
        .fake
        .set(|k| k.maint_delay = Some(("measure-volume".into(), 100)));
    let repeat: Vec<_> = (0..3)
        .map(|_| {
            let backend = backend.clone();
            tokio::spawn(async move {
                loop {
                    let _ = backend.measure_volume(a).await;
                }
            })
        })
        .collect();
    until("a measure", || !volume_work(&place).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let removed = backend.remove_volume(b).await;
    for one in &repeat {
        one.abort();
    }
    assert!(removed.unwrap());
}

/// A server that is lost after the look at the start's beginning: Podman is
/// not asked for a container that would hang on it, and what was made goes.
/// Mutations caught: no second look for an instance; none for a run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_lost_before_the_container_is_made_stops_the_start() {
    if as_root() {
        return;
    }
    let (place, _root) = with_volumes_place();
    let still = stands_still(&place);
    still.store(false, std::sync::atomic::Ordering::SeqCst);
    let backend = Arc::new(established(&place).await);
    let id = volume_of(&place, &backend, GROUP).await;
    let mut spec = place.spec(Network::Deny);
    spec.volumes = vec![mounted(id, "/mnt/shared", false)];
    let mut run = run_spec(&place, &["/bin/true"]);
    run.volumes = spec.volumes.clone();
    for what in ["instance", "run"] {
        let looks = || {
            let work = volume_work(&place);
            work.iter().filter(|c| c.contains("check-volumes")).count()
        };
        let before = looks();
        place
            .fake
            .set(|k| k.maint_delay = Some(("check-volumes".into(), 60_000)));
        let started = tokio::spawn({
            let (backend, spec, run) = (backend.clone(), spec.clone(), run.clone());
            async move {
                match what {
                    "instance" => backend.start(spec).await.map(drop),
                    _ => backend.start_run(run).await.map(drop),
                }
            }
        });
        until("the look at the volumes", || looks() > before).await;
        still.store(true, std::sync::atomic::Ordering::SeqCst);
        place.fake.set(|k| k.maint_delay = None);
        let e = started.await.unwrap().unwrap_err();
        assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{what}: {e}");
        assert!(
            openseat_exec::error::refused_before_start(&e),
            "{what}: {e}"
        );
        assert_eq!(made(&place), 0, "{what}");
        still.store(false, std::sync::atomic::Ordering::SeqCst);
        until("it answers again", || {
            place.host.looks.threads().stuck_threads() == 0
        })
        .await;
    }
    assert!(!place.instance_dir(&spec).exists());
    assert!(!note_of(&place, &run).exists());
    backend.start(spec).await.unwrap();
}

/// A volume whose used-up quota stops its removal: the limit is lifted
/// through the helper, and the removal tried once more. Without a hard
/// quota, or when the helper refuses, the removal fails with its own reason.
/// Mutations caught: no second try; a second try without the helper's yes.
#[tokio::test]
async fn a_full_quota_does_not_keep_a_volume_from_going() {
    use std::sync::atomic::{AtomicBool, Ordering};
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let full = Arc::new(AtomicBool::new(false));
    place.fake.set(|k| k.volume_full = full.clone());
    let lifts = full.clone();
    let helper = quotas(&place, 9, move |_| {
        lifts.store(false, Ordering::SeqCst);
        done()
    });
    let refuses = quotas(&place, 9, |_| refusal(HelperErrorCode::Refused));
    let tries = || {
        let work = volume_work(&place);
        work.iter().filter(|c| c.contains("remove-volume")).count()
    };
    let id = volume_of(&place, &established(&place).await, GROUP).await;
    full.store(true, Ordering::SeqCst);
    for (backend, asked) in [
        (established(&place).await, 0),
        (
            established(&place)
                .await
                .with_volume_quotas(refuses.client(), false),
            0,
        ),
        (
            established(&place)
                .await
                .with_volume_quotas(refuses.client(), true),
            1,
        ),
    ] {
        let before = tries();
        let e = backend.remove_volume(id).await.unwrap_err();
        assert!(e.message.contains("remove-volume"), "{e}");
        assert_eq!(tries(), before + 1);
        assert_eq!(refuses.asked.lock().unwrap().len(), asked);
    }
    let backend = established(&place)
        .await
        .with_volume_quotas(helper.client(), true);
    let before = tries();
    assert!(backend.remove_volume(id).await.unwrap());
    assert_eq!(tries(), before + 2);
    let most = openseat_types::helper_protocol::MAX_VOLUME_QUOTA;
    assert_eq!(*helper.asked.lock().unwrap(), [(format!("pod/{id}"), most)]);
    assert_eq!(names_in(&root), Vec::<String>::new());
}

/// Whoever uses a volume is told what is wrong and whom to ask, without the
/// host's paths; an administrator gets these. Mutations caught: each of the
/// three ways to them.
#[tokio::test]
async fn an_owner_sees_no_path_of_the_host() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let backend = established(&place).await;
    let id = volume_of(&place, &backend, GROUP).await;
    let mut spec = place.spec(Network::Deny);
    spec.volumes = vec![mounted(id, "/mnt/shared", false)];
    let host = place.settings.layout.volumes_dir();
    let hides = |e: &Error| {
        assert!(!e.message.contains(host.to_str().unwrap()), "{e}");
    };
    // A look that ended with no answer that it can have.
    for op in ["check-volumes", "remove-volume", "make-volume"] {
        place
            .fake
            .set(|k| k.maint_status = [(op.to_owned(), 9)].into());
        let e = match op {
            "check-volumes" => backend.start(spec.clone()).await.unwrap_err(),
            "remove-volume" => backend.remove_volume(id).await.unwrap_err(),
            _ => backend
                .create_volume(VolumeId::new(), QUOTA, false, Some(GROUP))
                .await
                .unwrap_err(),
        };
        hides(&e);
        assert!(e.message.contains(op), "{e}");
    }
    place
        .fake
        .set(|k| k.maint_status = [("check-volumes".to_owned(), 9)].into());
    // Podman names the source that is not there.
    let _ = std::fs::remove_dir(root.join(id.to_string()));
    let e = backend.measure_volume(id).await.unwrap_err();
    assert!(e.message.contains("no such file"), "{e}");
    hides(&e);
    // The directory is not as the set-up made it.
    mode(&root, 0o755);
    let e = backend.start(spec).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeUnsupported);
    hides(&e);
    assert!(e.message.contains("administrator"), "{e}");
    let why = backend.volume_support().await.reason.unwrap();
    assert!(why.contains(root.to_str().unwrap()), "{why}");
}

/// A making or a removal whose container could not be deleted: nothing is
/// mounted, and once the container is gone a removal leaves nothing.
/// Mutation caught: what a cut-off making left kept without a word.
#[tokio::test]
async fn a_volume_whose_container_stayed_is_removed_later() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let backend = established(&place).await;
    let keeps = |on: bool| {
        place
            .fake
            .set(|k| k.delete_fails = on.then(|| "openseat-maint-".to_owned()));
    };
    let id = VolumeId::new();
    keeps(true);
    let e = backend.create_volume(id, QUOTA, false, Some(GROUP)).await;
    assert_eq!(e.unwrap_err().code, ErrorCode::BackendRuntimeUnavailable);
    keeps(false);
    backend.housekeeping().await.unwrap();
    backend.remove_volume(id).await.unwrap();
    assert_eq!(names_in(&root), Vec::<String>::new());

    let id = volume_of(&place, &backend, GROUP).await;
    keeps(true);
    let e = backend.remove_volume(id).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
    let mut spec = place.spec(Network::Deny);
    spec.volumes = vec![mounted(id, "/mnt/shared", false)];
    assert!(backend.start(spec).await.is_err());
    keeps(false);
    backend.housekeeping().await.unwrap();
    backend.remove_volume(id).await.unwrap();
    assert_eq!(names_in(&root), Vec::<String>::new());
    // Its id's place is free again.
    volume_of(&place, &backend, GROUP).await;
}

/// The last step of a hard quota fails when the helper has set it: there is
/// no volume, also when nothing answers any more. Mutations caught: the
/// failure of the last step kept without the removal; the removal begun
/// without a new look at the directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_that_was_set_and_not_confirmed_leaves_no_volume() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let still = stands_still(&place);
    still.store(false, std::sync::atomic::Ordering::SeqCst);
    let dies = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (then, now) = (dies.clone(), still.clone());
    let helper = quotas(&place, 9, move |_| {
        now.store(
            then.load(std::sync::atomic::Ordering::SeqCst),
            std::sync::atomic::Ordering::SeqCst,
        );
        done()
    });
    let backend = established(&place)
        .await
        .with_volume_quotas(helper.client(), true);
    place
        .fake
        .set(|k| k.maint_status = [("confirm-volume".to_owned(), 1)].into());
    let make = async || {
        let made = backend.create_volume(VolumeId::new(), QUOTA, true, Some(GROUP));
        let e = made.await.unwrap_err();
        assert!(e.message.contains("was not confirmed"), "{e}");
        e
    };
    make().await;
    assert_eq!(helper.asked.lock().unwrap().len(), 1, "it was set");
    assert_eq!(names_in(&root), Vec::<String>::new());

    // The file system stands still from the quota on: no container is made
    // for a removal that would hang.
    dies.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = make().await;
    assert!(e.message.contains("not removed yet"), "{e}");
    let last = volume_work(&place).pop().unwrap();
    assert!(last.contains("confirm-volume"), "{last}");
    still.store(false, std::sync::atomic::Ordering::SeqCst);
    let id: VolumeId = names_in(&root)[0].parse().unwrap();
    until("it answers again", || {
        place.host.looks.threads().stuck_threads() == 0
    })
    .await;
    assert!(backend.remove_volume(id).await.unwrap());
    assert_eq!(names_in(&root), Vec::<String>::new());
}

/// Two Hubs' processes, as while one takes over from the other: each sees
/// the other's container, and of a start and a removal at once what is left
/// can always be removed. (That they do not both succeed is the store's to
/// see to: it removes no volume that a space mounts.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hubs_start_and_remove_at_once() {
    if as_root() {
        return;
    }
    let (place, root) = with_volumes_place();
    let (one, two) = (established(&place).await, established(&place).await);
    for n in 0..8 {
        let id = volume_of(&place, &one, GROUP).await;
        let mut spec = place.spec(Network::Deny);
        spec.volumes = vec![mounted(id, "/mnt/shared", false)];
        let instance = InstanceRef::new(spec.instance_id.clone());
        let begin = async |after: u64| tokio::time::sleep(Duration::from_millis(after)).await;
        let (started, removed) = tokio::join!(
            async {
                begin(if n % 2 == 0 { 0 } else { n * 4 }).await;
                one.start(spec).await
            },
            async {
                begin(if n % 2 == 0 { n * 4 } else { 0 }).await;
                two.remove_volume(id).await
            }
        );
        match (&started, &removed) {
            (Ok(_), Err(e)) => {
                assert!(is_busy(e), "{e}");
                assert_eq!(names_in(&root), [id.to_string()]);
            }
            (_, Ok(gone)) => assert!(gone),
            (Err(s), Err(r)) => assert!(is_busy(r), "{s} {r}"),
        }
        if started.is_ok() {
            one.stop(&instance, Duration::from_secs(1)).await.unwrap();
        }
        two.remove_volume(id).await.unwrap();
        assert_eq!(names_in(&root), Vec::<String>::new());
    }
}
